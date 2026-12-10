//! Durable file-system and POSIX host primitives shared across the workspace: power-cut-safe directory creation,
//! atomic file replacement, advisory `flock` file locks, and POSIX process-group cleanup ([`procgroup`]).
//!
//! Syncing a file keeps its data, not its name: the name is an entry in its directory, kept only once
//! the directory is synced too. The same goes for a directory made just now, whose name is an entry in
//! its parent. Every rename and removal is therefore followed by a sync of the directory it changed,
//! and every directory made by [`create_dir_all`] by a sync of its parent.

pub mod lock;
pub mod procgroup;

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub use lock::{FileLock, open_lock_file};

#[cfg(any(test, feature = "test-hooks"))]
mod hooks {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    thread_local! {
        /// The directories synced on this thread, in order: a power cut keeps what was synced and may lose the rest.
        static SYNCED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(dir: &Path) {
        SYNCED.with(|s| s.borrow_mut().push(dir.to_owned()));
    }

    /// Returns and clears the directories synced via [`crate::sync_dir`] on the current thread.
    pub fn take_synced_dirs() -> Vec<PathBuf> {
        SYNCED.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub use hooks::take_synced_dirs;

/// RAII guard for a short `0700` temporary directory under `/tmp` created by [`short_temp_dir`].
/// Automatically removes the directory and its contents on [`Drop`], even when a test panics.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, PartialEq, Eq)]
pub struct ShortTempDir(std::path::PathBuf);

#[cfg(any(test, feature = "test-hooks"))]
impl ShortTempDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl std::ops::Deref for ShortTempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl AsRef<Path> for ShortTempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl Drop for ShortTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Creates and returns an RAII-guarded short `0700` temporary directory under `/tmp` so Unix domain socket paths
/// inside it (e.g. `dir.join("s.sock")`) stay well below macOS's 104-byte `SUN_LEN` limit even when
/// `std::env::temp_dir()` resolves to a long `/var/folders/.../T/` path. Keep `tag` short (a few ASCII chars).
#[cfg(any(test, feature = "test-hooks"))]
pub fn short_temp_dir(tag: &str) -> ShortTempDir {
    use std::os::unix::fs::DirBuilderExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let salt = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) & 0xffff;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    for _ in 0..1024 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new("/tmp").join(format!("ictl-{tag}-{pid:x}-{salt:04x}-{seq:x}"));
        match builder.create(&dir) {
            Ok(()) => return ShortTempDir(dir),
            // Never adopt an existing directory: a pre-created entry in /tmp could be owned by
            // another local user and hijack sockets created inside it.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("failed to create short temp dir {}: {e}", dir.display()),
        }
    }
    panic!("failed to allocate unique short temp dir under /tmp for tag {tag:?}");
}

/// `dir` synced: the entries made, renamed or removed in it are on disk when it returns.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "test-hooks"))]
    hooks::record(dir);
    File::open(dir)?.sync_all()
}

/// `dir` and the directories above it that are missing, each made and its parent synced, so none of them is lost
/// with a power cut. The parent of `dir` itself is synced even when `dir` was there already: whoever made it may have
/// stopped before syncing.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut p = dir;
    loop {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is not a directory", p.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(p);
                match p.parent() {
                    Some(q) if !q.as_os_str().is_empty() => p = q,
                    _ => break,
                }
            }
            Err(e) => return Err(e),
        }
    }
    for d in missing.iter().rev() {
        match std::fs::create_dir(d) {
            Ok(()) => {}
            // Made meanwhile by another process: synced below all the same.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        sync_dir(parent(d))?;
    }
    if missing.is_empty() {
        sync_dir(parent(dir))?;
    }
    Ok(())
}

/// [`create_dir_all`] for `dir` inside `base`, and every directory from `base` down to `dir` kept in its parent, made
/// now or not: one made earlier by something that didn't sync its parent (a plain `create_dir_all`, an older
/// version) would otherwise still be lost with a power cut, taking whatever is written inside it along.
pub fn create_dir_all_from(base: &Path, dir: &Path) -> io::Result<()> {
    let rest = dir.strip_prefix(base).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not inside {}", dir.display(), base.display()))
    })?;
    create_dir_all(dir)?;
    let mut p = base.to_path_buf();
    sync_dir(parent(&p))?;
    for c in rest.components() {
        sync_dir(&p)?;
        p.push(c);
    }
    Ok(())
}

/// `base` with every directory above it that is missing, then each of `subdirs` inside it, every one of them kept in
/// its parent ([`create_dir_all`], [`create_dir_all_from`]). For the start of a data directory: run before anything
/// makes directories in it the plain way, which wouldn't keep a missing directory above it.
pub fn create_tree(base: &Path, subdirs: &[&str]) -> io::Result<()> {
    create_dir_all(base)?;
    for d in subdirs {
        create_dir_all_from(base, &base.join(d))?;
    }
    Ok(())
}

/// `name` in `dir` replaced whole by `data` with permissions `mode`, on disk (data and name) when it returns.
///
/// The temporary file is created with `O_CREAT | O_EXCL` (`create_new`), set to exactly `mode` on its descriptor
/// before anything is written (so a restrictive or permissive umask does not alter it), synced, renamed over `name`,
/// and followed by syncing `dir`. Its name follows `.<name>.tmp-<pid>-<n>` so a leftover from a crash is found by
/// [`remove_temps`].
pub fn write_atomic(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<()> {
    write_atomic_with(dir, name, mode, |mut f| f.write_all(data))
}

/// Atomically creates `name` in `dir` with `data` and permissions `mode` only if `name` does not already exist.
///
/// Returns `Ok(true)` when the file was newly created and durably synced (both file data and directory entry), or
/// `Ok(false)` when `name` already existed (left completely untouched).
///
/// Writes and fsyncs a unique temporary file first, then publishes it via `hard_link` (which atomically fails with
/// `AlreadyExists` instead of clobbering an existing entry) and removes the temporary name before syncing `dir`.
/// `hard_link` is required to close the TOCTOU race where another process creates `name` after the `try_exists`
/// pre-check and before publication — it must NOT be replaced with `rename`, which would silently overwrite that file.
/// On filesystems that do not support hard links (`EPERM`/`EOPNOTSUPP`/`ENOSYS`/`EXDEV`), falls back to
/// `OpenOptions::create_new(true)` followed by `write_all`, `sync_all`, and `sync_dir`.
pub fn write_atomic_create_new(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<bool> {
    create_dir_all(dir)?;
    let dst = dir.join(name);
    if dst.try_exists()? {
        return Ok(false);
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{}{}-{n}", temp_prefix(name), std::process::id()));
    let write_tmp = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(data)?;
        f.sync_all()
    })();
    if let Err(e) = write_tmp {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    match std::fs::hard_link(&tmp, &dst) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            sync_dir(dir)?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            Ok(false)
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV)) => {
            let _ = std::fs::remove_file(&tmp);
            let mut f = match OpenOptions::new().write(true).create_new(true).mode(mode).open(&dst) {
                Ok(f) => f,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                Err(err) => return Err(err),
            };
            let res = (|| -> io::Result<()> {
                f.set_permissions(std::fs::Permissions::from_mode(mode))?;
                f.write_all(data)?;
                f.sync_all()?;
                sync_dir(dir)
            })();
            if let Err(err) = res {
                let _ = std::fs::remove_file(&dst);
                return Err(err);
            }
            Ok(true)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Like [`write_atomic`], requiring `dir` to already exist (useful when callers create and verify the directory
/// with strict ownership and permissions before writing).
pub fn write_atomic_in_existing(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<()> {
    write_atomic_with_existing(dir, name, mode, |mut f| f.write_all(data))
}

/// Like [`write_atomic`], splitting `path` into its parent directory and file name.
pub fn write_atomic_path(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("invalid atomic target path: {}", path.display()))
    })?;
    write_atomic(parent(path), name, data, mode)
}

/// Like [`write_atomic_path`], requiring the parent directory to already exist.
pub fn write_atomic_path_existing(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("no parent directory: {}", path.display()))
    })?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("invalid atomic target path: {}", path.display()))
    })?;
    write_atomic_in_existing(dir, name, data, mode)
}

/// Like [`write_atomic`], letting `write` stream directly into the freshly created temporary [`File`] before
/// syncing and renaming it into place.
pub fn write_atomic_with(
    dir: &Path,
    name: &str,
    mode: u32,
    write: impl FnOnce(File) -> io::Result<()>,
) -> io::Result<()> {
    create_dir_all(dir)?;
    write_atomic_with_existing(dir, name, mode, write)
}

/// Like [`write_atomic_with`], requiring `dir` to already exist.
pub fn write_atomic_with_existing(
    dir: &Path,
    name: &str,
    mode: u32,
    write: impl FnOnce(File) -> io::Result<()>,
) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{}{}-{n}", temp_prefix(name), std::process::id()));
    let r = (|| {
        let f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        let sync = f.try_clone()?;
        write(f)?;
        sync.sync_all()?;
        std::fs::rename(&tmp, dir.join(name))?;
        sync_dir(dir)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The temporaries [`write_atomic`] left for `name` in `dir` (a crash between writing one and renaming it) removed,
/// on disk when it returns. The caller makes sure no write of `name` is under way.
pub fn remove_temps(dir: &Path, name: &str) -> io::Result<()> {
    let prefix = temp_prefix(name);
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut removed = false;
    for e in entries {
        let e = e?;
        if e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
            match std::fs::remove_file(e.path()) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    if removed { sync_dir(dir) } else { Ok(()) }
}

fn temp_prefix(name: &str) -> String {
    format!(".{name}.tmp-")
}

/// `name` in `dir` removed, on disk when it returns; not being there is fine.
pub fn remove(dir: &Path, name: &str) -> io::Result<()> {
    match std::fs::remove_file(dir.join(name)) {
        Ok(()) => sync_dir(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn parent(p: &Path) -> &Path {
    match p.parent() {
        Some(q) if !q.as_os_str().is_empty() => q,
        _ => Path::new("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data directory whose parent and grandparent are missing too: each directory made is kept in its parent, top
    /// down, before the subdirectories in it.
    #[test]
    fn a_new_tree_is_kept_from_the_first_missing_directory_down() {
        let root = std::env::temp_dir().join(format!("ictl-durable-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let data = root.join("new/share/iphone-control");
        take_synced_dirs();
        create_tree(&data, &["secrets", "logs"]).unwrap();
        let got = take_synced_dirs();
        let at =
            |p: &Path| got.iter().position(|q| q == p).unwrap_or_else(|| panic!("{} not synced: {got:?}", p.display()));
        // new/ in the root, share/ in new/, iphone-control/ in share/, secrets/ and logs/ in iphone-control/
        let order = [root.clone(), root.join("new"), root.join("new/share"), data.clone()];
        for w in order.windows(2) {
            assert!(at(&w[0]) < at(&w[1]), "{} before {}: {got:?}", w[0].display(), w[1].display());
        }
        assert!(data.join("secrets").is_dir() && data.join("logs").is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Directories made earlier without syncing (a plain `create_dir_all`) are kept too, from the base down.
    #[test]
    fn directories_made_earlier_are_kept_from_the_base_down() {
        let root = std::env::temp_dir().join(format!("ictl-durable-from-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("data/secrets")).unwrap();
        take_synced_dirs();
        create_dir_all_from(&root.join("data"), &root.join("data/secrets/passcodes")).unwrap();
        let got = take_synced_dirs();
        let at = |p: &Path| {
            got.iter().rposition(|q| q == p).unwrap_or_else(|| panic!("{} not synced: {got:?}", p.display()))
        };
        assert!(at(&root) < at(&root.join("data")), "data/ in its parent, then secrets/ in data/");
        assert!(at(&root.join("data")) < at(&root.join("data/secrets")), "then passcodes/ in secrets/");
        assert!(create_dir_all_from(&root.join("data"), &root.join("elsewhere")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Every directory made is followed by a sync of its parent, top down, before anything is written inside it.
    #[test]
    fn a_new_directory_is_kept_by_syncing_its_parent() {
        let root = std::env::temp_dir().join(format!("ictl-durable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        take_synced_dirs();
        write_atomic(&root.join("secrets/unlock-disabled"), "A", b"x", 0o600).unwrap();
        assert_eq!(
            take_synced_dirs(),
            [root.clone(), root.join("secrets"), root.join("secrets/unlock-disabled")],
            "secrets/ in the root, unlock-disabled/ in secrets/, then the file's name"
        );
        // There already: its parent once more (its maker may have stopped before syncing), then the file.
        write_atomic(&root.join("secrets/unlock-disabled"), "B", b"y", 0o600).unwrap();
        assert_eq!(take_synced_dirs(), [root.join("secrets"), root.join("secrets/unlock-disabled")]);
        let mode = std::fs::metadata(root.join("secrets/unlock-disabled/A")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let left: Vec<_> = std::fs::read_dir(root.join("secrets/unlock-disabled")).unwrap().flatten().collect();
        assert_eq!(left.len(), 2, "no temporary file left");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn write_atomic_with_cleans_up_temp_on_closure_error() {
        let root = std::env::temp_dir().join(format!("ictl-atomic-err-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        write_atomic(&root, "target.bin", b"old", 0o600).unwrap();

        let err = write_atomic_with(&root, "target.bin", 0o600, |mut f| {
            f.write_all(b"partial")?;
            Err(io::Error::other("boom"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(std::fs::read(root.join("target.bin")).unwrap(), b"old");
        let left: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "failed write must remove temp file");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn short_temp_dir_is_unique_private_and_under_sun_len() {
        let d1 = short_temp_dir("ut");
        let d2 = short_temp_dir("ut");
        assert_ne!(d1.path(), d2.path());
        let p1 = d1.path().to_path_buf();
        let p2 = d2.path().to_path_buf();
        for d in [&d1, &d2] {
            assert!(d.starts_with("/tmp"), "must live under /tmp: {}", d.display());
            let meta = std::fs::metadata(d.path()).unwrap();
            assert!(meta.is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
            let sock = d.join("s.sock");
            assert!(
                sock.as_os_str().len() < 104,
                "socket path {} ({} bytes) must fit macOS SUN_LEN (104)",
                sock.display(),
                sock.as_os_str().len()
            );
        }
        drop(d1);
        drop(d2);
        assert!(!p1.exists(), "ShortTempDir must remove directory on drop");
        assert!(!p2.exists(), "ShortTempDir must remove directory on drop");
    }

    #[test]
    fn write_atomic_create_new_creates_durably_and_never_clobbers_existing() {
        let root = std::env::temp_dir().join(format!("ictl-create-new-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.join("wda-adopt");

        take_synced_dirs();
        assert!(write_atomic_create_new(&dir, "AA.json", b"first", 0o600).unwrap());
        let synced = take_synced_dirs();
        assert!(synced.contains(&dir), "must sync target directory after creation: {synced:?}");
        assert_eq!(std::fs::read(dir.join("AA.json")).unwrap(), b"first");
        let mode = std::fs::metadata(dir.join("AA.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // Second call must skip without clobbering existing contents or leaving temp files.
        assert!(!write_atomic_create_new(&dir, "AA.json", b"second", 0o600).unwrap());
        assert_eq!(std::fs::read(dir.join("AA.json")).unwrap(), b"first");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "no temporary file left behind");
        std::fs::remove_dir_all(root).unwrap();
    }
}
