//! A shared lease covers every host client and device operation. The updater alone takes the
//! exclusive lease, across daemon restarts. The kernel cancels either lease on process death.
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// The host's own directory for what isn't any one installation's: the maintenance lock, the instance registry's
/// anchor ([`crate::instance`]). Doesn't depend on `XDG_*`
pub fn host_dir() -> io::Result<PathBuf> {
    // Independent of the socket, XDG runtime directory and executable: a second Viewer, even
    // one talking to a different socket, or a direct WDA client must still count as active.
    crate::PathEnv::process().host_dir()
}

/// Resolves `dir` for [`lock`]: if the final component itself is a symlink (e.g. a user moving
/// `$HOME/.local/share/iphone-control` onto another volume), follow it via [`std::fs::canonicalize`] so ownership
/// verification and permission tightening in [`ictl_fs::ensure_private_dir`] apply to the real directory. A dangling
/// symlink still fails (`NotFound`), while a missing path is returned as-is for creation.
fn resolve_lock_dir(dir: &Path) -> io::Result<PathBuf> {
    let target: PathBuf = dir.components().collect();
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(&target),
        Ok(_) => Ok(target),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(target),
        Err(e) => Err(e),
    }
}

fn lock(dir: &Path, exclusive: bool) -> io::Result<ictl_fs::FileLock> {
    let resolved = resolve_lock_dir(dir)?;
    ictl_fs::ensure_private_dir(&resolved)?;
    let path = resolved.join("maintenance.lock");
    // Separate open file descriptions, including within the same process, conflict.
    let res = if exclusive {
        ictl_fs::FileLock::try_lock_exclusive(&path)
    } else {
        ictl_fs::FileLock::try_lock_shared(&path)
    };
    match res {
        Ok(lock) => Ok(lock),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Busy: host update or device client is active; retry when idle",
        )),
        Err(e) => Err(e),
    }
}

/// Busy is not always a client: the daemon itself holds the shared lease while it works on the phone (every
/// status tick, starting WDA, re-signing, the Apple ID check), from milliseconds to a couple of minutes
pub fn exclusive() -> io::Result<ictl_fs::FileLock> {
    lock(&host_dir()?, true).map_err(|e| {
        if e.kind() == io::ErrorKind::WouldBlock {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "the phone is in use by a client (control page, MCP) or by the daemon's own work \
                 (status check, starting WDA, re-signing)",
            )
        } else {
            e
        }
    })
}

fn pending(dir: &Path) -> io::Result<Option<PathBuf>> {
    let data = match ictl_fs::read_no_follow(&dir.join("maintenance.pending")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let path = PathBuf::from(os_from_bytes(data));
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid maintenance journal path"));
    }
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Called under the exclusive lease, before the durable transaction journal is created.
/// Removing the journal at commit makes this pointer inert, even if the updater then dies.
pub fn mark_pending(journal: &Path) -> io::Result<()> {
    remember(&host_dir()?, journal)
}

#[cfg(unix)]
fn os_from_bytes(b: Vec<u8>) -> OsString {
    std::os::unix::ffi::OsStringExt::from_vec(b)
}
#[cfg(unix)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    std::os::unix::ffi::OsStrExt::as_bytes(s).to_vec()
}
// Windows paths are UTF-16: kept as UTF-8, lossy only for unpaired surrogates
#[cfg(windows)]
fn os_from_bytes(b: Vec<u8>) -> OsString {
    String::from_utf8_lossy(&b).into_owned().into()
}
#[cfg(windows)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

fn remember(dir: &Path, journal: &Path) -> io::Result<()> {
    if let Some(path) = pending(dir)? {
        if path == journal {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("recover the pending transaction at {}", path.display()),
        ));
    }
    ictl_fs::write_atomic_in_existing(dir, "maintenance.pending", &os_bytes(journal.as_os_str()), 0o600)
}

/// Takes a shared maintenance lease inside `dir` (checking `maintenance.pending`). Production callers use
/// [`shared`] so every installation shares one host-wide directory; tests may pass a temporary directory via
/// `shared_in` to avoid touching the developer's `HOME` or contending with a live host update.
pub fn shared_in(dir: &Path) -> io::Result<ictl_fs::FileLock> {
    let lease = lock(dir, false)?;
    if let Some(journal) = pending(dir)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("Host update recovery pending ({}); run iphone-control update recover", journal.display()),
        ));
    }
    Ok(lease)
}

pub fn shared() -> io::Result<ictl_fs::FileLock> {
    shared_in(&host_dir()?)
}

pub fn active() -> Option<bool> {
    match shared() {
        Ok(_) => Some(false),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Some(true),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_journal_blocks_other_installs_after_lock_owner_dies() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let install = dir.join("prefix").join("journal.json");
        let other = dir.join("another-prefix").join("journal.json");
        let lease = lock(dir, true).unwrap();
        remember(dir, &install).unwrap();
        std::fs::create_dir_all(install.parent().unwrap()).unwrap();
        std::fs::write(&install, "prepared").unwrap();
        drop(lease);
        // refused for the journal left behind, not because the lock is still held
        assert!(is_pending(&shared_in(dir).unwrap_err()));
        assert_eq!(remember(dir, &other).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        std::fs::remove_file(install).unwrap();
        shared_in(dir).unwrap();
    }

    /// The refusal for a pending transaction ([`shared_in`]), not for a lock held by someone
    fn is_pending(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::WouldBlock && e.to_string().contains("recovery pending")
    }

    #[test]
    fn readers_exclude_maintenance_and_resume_after_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let client = lock(dir, false).unwrap();
        let signing = lock(dir, false).unwrap();
        assert_eq!(lock(dir, true).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(client);
        assert!(lock(dir, true).is_err());
        drop(signing);
        let update = lock(dir, true).unwrap();
        assert!(lock(dir, false).is_err());
        drop(update);
        lock(dir, false).unwrap();
    }

    #[test]
    fn host_dir_pins_existing_resolution_and_ignores_all_xdg_vars() {
        let env = |root: bool, pairs: &'static [(&'static str, &'static str)]| {
            crate::PathEnv::new(root, move |k: &str| {
                pairs.iter().rev().find(|(key, _)| *key == k).map(|(_, v)| OsString::from(v))
            })
        };

        // Non-root with HOME set
        assert_eq!(
            env(false, &[("HOME", "/home/u")]).host_dir().unwrap(),
            PathBuf::from("/home/u/.local/share/iphone-control")
        );
        // Setting ANY XDG_* or ICTL_* variable must never change host_dir
        let polluted: &[(&str, &str)] = &[
            ("HOME", "/home/u"),
            ("XDG_DATA_HOME", "/other/data"),
            ("XDG_CONFIG_HOME", "/other/config"),
            ("XDG_CACHE_HOME", "/other/cache"),
            ("XDG_RUNTIME_DIR", "/other/run"),
            (crate::env::DATA_DIR, "/other/ictl"),
            (crate::env::SOCKET, "/other/ctl.sock"),
        ];
        assert_eq!(env(false, polluted).host_dir().unwrap(), PathBuf::from("/home/u/.local/share/iphone-control"));
        assert_eq!(env(true, polluted).host_dir().unwrap(), PathBuf::from(crate::SYSTEM_DATA_DIR));

        // Relative HOME preserved as-is
        assert_eq!(
            env(false, &[("HOME", "rel/home")]).host_dir().unwrap(),
            PathBuf::from("rel/home/.local/share/iphone-control")
        );
        // Missing or empty HOME returns error so the host-wide maintenance lock can never land in a cwd-relative path
        let err = env(false, &[("XDG_DATA_HOME", "/other/data")]).host_dir().unwrap_err();
        assert!(err.to_string().contains("HOME is not set"), "{err}");
        let err = env(false, &[("HOME", "")]).host_dir().unwrap_err();
        assert!(err.to_string().contains("HOME is not set"), "{err}");
        // Root returns SYSTEM_DATA_DIR even with missing or empty HOME
        assert_eq!(env(true, &[]).host_dir().unwrap(), PathBuf::from(crate::SYSTEM_DATA_DIR));
        assert_eq!(env(true, &[("HOME", "")]).host_dir().unwrap(), PathBuf::from(crate::SYSTEM_DATA_DIR));
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_lock_tightens_permissive_dir_and_handles_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let canon_root = std::fs::canonicalize(&root).unwrap();

        // 1. Owned directory with 0o775 permissions is tightened to 0o700, parent synced, and lock succeeds.
        let wide = root.join("wide");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o775)).unwrap();
        ictl_fs::take_synced_dirs();
        let lease = shared_in(&wide).unwrap();
        drop(lease);
        assert_eq!(std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777, 0o700);
        assert!(ictl_fs::take_synced_dirs().contains(&root));

        // 2a. Symlink maintenance directory pointing to an owned 0o700 directory succeeds and places the lock file
        //     inside the real target directory (supporting relocated `$HOME/.local/share/iphone-control`).
        let target_700 = root.join("real-700");
        std::fs::create_dir(&target_700).unwrap();
        std::fs::set_permissions(&target_700, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link_700 = root.join("link-700");
        symlink(&target_700, &link_700).unwrap();
        let lease = shared_in(&link_700).unwrap();
        assert!(target_700.join("maintenance.lock").is_file(), "lock file must land in the symlink target directory");
        assert_eq!(
            lock(&target_700, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "lock via symlink must contend with direct lock on target directory"
        );
        drop(lease);
        // Trailing slash variant resolves to the same target and acquires exclusive lock cleanly.
        let slash_link = PathBuf::from(format!("{}/", link_700.display()));
        let excl = lock(&slash_link, true).unwrap();
        assert_eq!(shared_in(&target_700).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(excl);

        // 2b. Symlink maintenance directory pointing to an owned 0o775 directory tightens the real target to 0o700
        //     and syncs its parent before taking the lock.
        let target_775 = root.join("real-775");
        std::fs::create_dir(&target_775).unwrap();
        std::fs::set_permissions(&target_775, std::fs::Permissions::from_mode(0o775)).unwrap();
        let link_775 = root.join("link-775");
        symlink(&target_775, &link_775).unwrap();
        ictl_fs::take_synced_dirs();
        let lease = shared_in(&link_775).unwrap();
        drop(lease);
        assert_eq!(
            std::fs::symlink_metadata(&target_775).unwrap().mode() & 0o777,
            0o700,
            "symlink target directory must be tightened to 0o700"
        );
        assert!(std::fs::symlink_metadata(&link_775).unwrap().file_type().is_symlink());
        assert!(target_775.join("maintenance.lock").is_file());
        assert!(ictl_fs::take_synced_dirs().contains(&canon_root));

        // 2c. Dangling symlink maintenance directory still fails with NotFound.
        let dangling = root.join("dangling");
        symlink(root.join("missing"), &dangling).unwrap();
        assert_eq!(shared_in(&dangling).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(lock(&dangling, true).unwrap_err().kind(), io::ErrorKind::NotFound);

        // 3. Symlink `maintenance.pending` inside a valid (or symlinked) directory is still refused.
        let fake_journal = root.join("outside-journal");
        std::fs::write(&fake_journal, b"/tmp/some-journal").unwrap();
        symlink(&fake_journal, wide.join("maintenance.pending")).unwrap();
        assert!(shared_in(&wide).is_err(), "symlink maintenance.pending must be refused");
        symlink(&fake_journal, target_700.join("maintenance.pending")).unwrap();
        assert!(shared_in(&link_700).is_err(), "symlink maintenance.pending inside symlinked host dir must be refused");
    }
}
