//! Multi-instance registry scanner with explicit fresh vs. cached scan types.
//!
//! Callers choose at the type level between:
//! - [`Registry::fresh_scan`] ([`FreshScan`]): always reads disk via [`crate::instance::scan`], required for
//!   ownership/commit checks (`switch::may_take`) and diagnostics (`doctor::instance_lines`).
//! - [`Registry::cached_scan`] ([`CachedScan`]): stat-validated cache keyed by `(dir, dev, ino, mtime, ctime)` with a
//!   Git-style racy-mtime guard (`RACY_WINDOW`) and bounded TTL (`MAX_CACHE_AGE`), for hot read paths
//!   (`Request::Daemon`, supervision `tick`).
//!
//! Because [`crate::config::Config::registry_dir`] resolves the host anchor dynamically at runtime (an `instance add`
//! run after daemon start can switch the registry directory), callers pass `dir: &Path` on every call rather than
//! fixing a path at construction.

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::instance::Scan;

const RACY_WINDOW: Duration = Duration::from_millis(50);
const MAX_CACHE_AGE: Duration = Duration::from_secs(30);

/// Result of an uncached [`Registry::fresh_scan`] read directly from disk.
#[derive(Debug, Clone)]
pub(crate) struct FreshScan(Scan);

impl Deref for FreshScan {
    type Target = Scan;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Result of a stat-validated [`Registry::cached_scan`] for hot read paths.
#[derive(Debug, Clone)]
pub(crate) struct CachedScan(Scan);

impl Deref for CachedScan {
    type Target = Scan;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Default)]
struct RegistryCache {
    dir: PathBuf,
    stamp: Option<DirStamp>,
    observed_wall: Option<SystemTime>,
    observed_at: Option<Instant>,
    scan: Scan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl DirStamp {
    fn from_meta(m: &std::fs::Metadata) -> Self {
        use ictl_fs::unixfs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mtime_sec: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime_sec: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

/// Coordinates fresh and stat-cached scans of the multi-instance registry directory.
#[derive(Default)]
pub(crate) struct Registry {
    cache: Mutex<RegistryCache>,
}

impl Registry {
    /// Uncached disk scan of `dir`. Never serves cached data.
    pub(crate) fn fresh_scan(&self, dir: &Path) -> std::io::Result<FreshScan> {
        crate::instance::scan(dir).map(FreshScan)
    }

    /// Cached scan of `dir`, validated against directory `(dev, ino, mtime, ctime)` with a racy-mtime guard
    /// (`RACY_WINDOW`) and a bounded fallback TTL (`MAX_CACHE_AGE`) so in-place `.env` overwrites cannot stay stale
    /// indefinitely.
    pub(crate) fn cached_scan(&self, dir: &Path) -> std::io::Result<CachedScan> {
        let meta = match std::fs::metadata(dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Single-instance fast path: 1 stat syscall, no read_dir.
                let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                cache.stamp = None;
                cache.observed_at = None;
                return Ok(CachedScan(Scan::default()));
            }
            Err(e) => return Err(e),
        };
        if !meta.is_dir() {
            // Preserve exact ENOTDIR behavior of `instance::scan`.
            return crate::instance::scan(dir).map(CachedScan);
        }
        #[cfg_attr(unix, allow(unused_mut))]
        let mut stamp = DirStamp::from_meta(&meta);
        #[cfg(windows)]
        if let Ok((dev, ino)) = ictl_fs::unixfs::file_id(dir) {
            (stamp.dev, stamp.ino) = (dev, ino);
        }
        let mtime = meta.modified().ok();
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let settled = match (cache.observed_wall, mtime) {
                (Some(obs), Some(mt)) => obs.duration_since(mt).is_ok_and(|age| age >= RACY_WINDOW),
                _ => false,
            };
            let fresh = cache.observed_at.is_some_and(|at| at.elapsed() < MAX_CACHE_AGE);
            if cache.dir == dir && cache.stamp == Some(stamp) && settled && fresh {
                return Ok(CachedScan(cache.scan.clone()));
            }
        }
        let scan = crate::instance::scan(dir)?;
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.dir = dir.to_path_buf();
        cache.stamp = Some(stamp);
        cache.observed_wall = Some(SystemTime::now());
        cache.observed_at = Some(Instant::now());
        cache.scan = scan.clone();
        Ok(CachedScan(scan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_pending_in_place(path: &Path, udid: &str) {
        let p = crate::instance::Pending { name: "ipad".into(), udid: udid.into(), port: 8203, started: 1 };
        let bytes = serde_json::to_vec(&p).unwrap();
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(path).unwrap();
        f.write_all(&bytes).unwrap();
        f.flush().unwrap();
    }

    /// Within `RACY_WINDOW`, an in-place edit (which leaves the parent directory's `DirStamp` untouched) still forces a
    /// rescan; once aged past `RACY_WINDOW`, `cached_scan` serves the settled cache while `fresh_scan` always reads
    /// the live disk contents.
    #[test]
    fn fresh_scan_observes_in_place_file_edit_while_cached_scan_hits_settled_cache() {
        const A: &str = "00008130-00000000000000AA";
        const B: &str = "00008130-00000000000000BB";
        const C: &str = "00008130-00000000000000CC";

        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let reg = Registry::default();
        let pending = dir.join("ipad.pending");

        // 1. Create file and immediately populate cache while directory mtime is within RACY_WINDOW (unsettled).
        write_pending_in_place(&pending, A);
        assert_eq!(reg.cached_scan(&dir).unwrap().reserved_by(A), Some("ipad"));

        // 2. Overwrite in place without altering directory entries/mtime: unsettled cache must re-read disk.
        write_pending_in_place(&pending, B);
        let after_racy_edit = reg.cached_scan(&dir).unwrap();
        assert_eq!(
            after_racy_edit.reserved_by(B),
            Some("ipad"),
            "in-place edit within RACY_WINDOW must not return stale cached entry"
        );

        // 3. Age past RACY_WINDOW and warm once so `observed_wall - dir_mtime >= RACY_WINDOW` (settled).
        std::thread::sleep(RACY_WINDOW + Duration::from_millis(20));
        assert_eq!(reg.cached_scan(&dir).unwrap().reserved_by(B), Some("ipad"));

        // 4. Overwrite in place again (directory DirStamp unchanged): cached_scan hits settled cache (B),
        //    while fresh_scan bypasses the cache and immediately observes C.
        write_pending_in_place(&pending, C);
        assert_eq!(reg.cached_scan(&dir).unwrap().reserved_by(B), Some("ipad"), "settled cached_scan reuses cache");
        assert_eq!(
            reg.fresh_scan(&dir).unwrap().reserved_by(C),
            Some("ipad"),
            "fresh_scan must always bypass cache and see live disk state"
        );
    }

    /// Switching the dynamic registry path invalidates cached results (even across a symlink sharing the exact same
    /// `DirStamp`), and a non-directory path (such as unreadable-anchor `/dev/null`) returns an error on both paths.
    #[cfg(unix)]
    #[test]
    fn cached_scan_invalidates_when_anchor_dir_switches_and_preserves_enotdir() {
        const A: &str = "00008130-00000000000000AA";
        const B: &str = "00008130-00000000000000BB";

        let _tmp = tempfile::tempdir().unwrap();
        let root = _tmp.path().to_path_buf();
        let dir1 = root.join("instances-1");
        let dir2 = root.join("instances-2");
        let link_to_dir1 = root.join("instances-link");
        let not_a_dir = root.join("not-a-dir");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();
        std::os::unix::fs::symlink(&dir1, &link_to_dir1).unwrap();
        std::fs::write(&not_a_dir, b"anchor error sentinel").unwrap();

        let reg = Registry::default();
        let pending = dir1.join("ipad.pending");
        write_pending_in_place(&pending, A);

        // Settle cache on `dir1`.
        std::thread::sleep(RACY_WINDOW + Duration::from_millis(20));
        assert_eq!(reg.cached_scan(&dir1).unwrap().reserved_by(A), Some("ipad"));

        // Edit in place (same DirStamp) and query via a different path pointing at the same inode (`link_to_dir1`):
        // `cache.dir == dir` must miss and read the fresh value B instead of reusing `dir1`'s settled cache.
        write_pending_in_place(&pending, B);
        assert_eq!(
            reg.cached_scan(&link_to_dir1).unwrap().reserved_by(B),
            Some("ipad"),
            "switching dir path must invalidate cache even when DirStamp matches"
        );

        // Switching to a distinct empty directory sees empty immediately.
        assert!(!reg.cached_scan(&dir2).unwrap().any());

        // Non-directory path preserves ENOTDIR error on both cached_scan and fresh_scan.
        assert!(reg.cached_scan(&not_a_dir).is_err(), "cached_scan must fail on non-directory path");
        assert!(reg.fresh_scan(&not_a_dir).is_err(), "fresh_scan must fail on non-directory path");
    }
}
