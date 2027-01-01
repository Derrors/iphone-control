//! Durable file-system and POSIX host primitives shared across the workspace: power-cut-safe directory creation,
//! atomic file replacement, advisory `flock` file locks, and POSIX process-group cleanup ([`procgroup`]).
//!
//! Syncing a file keeps its data, not its name: the name is an entry in its directory, kept only once
//! the directory is synced too. The same goes for a directory made just now, whose name is an entry in
//! its parent. Every rename and removal is therefore followed by a sync of the directory it changed,
//! and every directory made by [`create_dir_all`] by a sync of its parent.

pub mod lock;
pub mod path;
#[cfg_attr(windows, path = "procgroup_win.rs")]
pub mod procgroup;
pub mod unixfs;
#[cfg(windows)]
pub mod win_acl;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(unix, test))]
use unixfs::PermissionsExt;
use unixfs::{MetadataExt, OpenOptionsExt};

pub use lock::{FileLock, open_lock_file};
pub use path::{normalize_path, path_key, same_path, strip_windows_verbatim};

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

/// `/tmp`, short enough for a Unix socket's path; on Windows, which has none and no such limit, the user's own
#[cfg(any(test, feature = "test-hooks"))]
pub fn tmp_root() -> PathBuf {
    if cfg!(windows) { std::env::temp_dir() } else { "/tmp".into() }
}

/// Creates and returns an RAII-guarded short `0700` temporary directory under `/tmp` so Unix domain socket paths
/// inside it (e.g. `dir.join("s.sock")`) stay well below macOS's 104-byte `SUN_LEN` limit even when
/// `std::env::temp_dir()` resolves to a long `/var/folders/.../T/` path. Keep `tag` short (a few ASCII chars).
#[cfg(any(test, feature = "test-hooks"))]
pub fn short_temp_dir(tag: &str) -> ShortTempDir {
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let salt = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) & 0xffff;
    for _ in 0..1024 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = tmp_root().join(format!("ictl-{tag}-{pid:x}-{salt:04x}-{seq:x}"));
        match create_dir_private_raw(&dir) {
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
    // a directory can't be opened as a file on Windows, where NTFS journals the entry itself
    if cfg!(windows) {
        return Ok(());
    }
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

fn create_dir_private_raw(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(windows)]
    {
        win_acl::create_private_dir(dir)
    }
}

/// Creates a brand-new, private directory at `dir` and syncs its parent directory via [`sync_dir`].
///
/// - Unix: creates `dir` with mode `0o700`.
/// - Windows: atomically creates `dir` via `CreateDirectoryW` with `win_acl::PrivateDescriptor` (protected private
///   DACL, inheriting nothing from the parent).
/// - Never creates missing parent directories and never adopts an existing entry: if anything (a directory, file, or
///   symlink/junction) already exists at `dir`, fails with [`io::ErrorKind::AlreadyExists`] without modifying it.
pub fn create_new_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty private directory path"));
    }
    let target: PathBuf = dir.components().collect();
    create_dir_private_raw(&target)?;
    sync_dir(parent(&target))
}

/// Ensures `dir` exists as a real, private directory owned by the current user (`0o700` on Unix; protected DACL
/// restricted to this user, SYSTEM, and Administrators on Windows).
///
/// - Missing directories: recursively creates missing parents via [`create_dir_all`], creates `dir` via
///   [`create_new_private_dir`] (`0o700` on Unix, protected private DACL on Windows), and syncs its parent directory
///   via [`sync_dir`].
/// - Existing real directory owned by `geteuid()` (or current user / SYSTEM / Administrators on Windows):
///   - Unix: if group or other permissions are set (`mode & 0o077 != 0`, e.g. `0o775` left by an older version or
///     permissive umask), opens the directory with `O_DIRECTORY | O_NOFOLLOW`, re-checks ownership on the open
///     descriptor, tightens permissions via `fchmod` to `0o700`, syncs the parent directory, and logs an `info`
///     message. Already-private directories (`mode & 0o077 == 0`, including read-only `0o500`) are accepted without
///     loosening permissions or performing redundant parent syncs.
///   - Windows: inspects ownership and DACL on an `O_NOFOLLOW` handle via `win_acl::make_private`; if open to other
///     users, sets a protected private DACL and logs an `info` message.
/// - Symlinks/junctions (including paths with trailing `/` or `/.`), non-directories, or directories owned by another
///   user are refused without altering the target's permissions.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    ensure_private_dir_for_uid(dir, unixfs::geteuid())
}

fn ensure_private_dir_for_uid(dir: &Path, expected_uid: u32) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty private directory path"));
    }
    // Strip trailing `/` and `/.` so `lstat` (`symlink_metadata`) inspects the final entry itself rather than
    // following a trailing symlink per POSIX path resolution rules.
    let target: PathBuf = dir.components().collect();
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(p) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
                create_dir_all(p)?;
            }
            match create_new_private_dir(&target) {
                Ok(()) => {}
                // Another process created the entry concurrently; fall through to verify ownership/type/mode.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            std::fs::symlink_metadata(&target)?
        }
        Err(e) => return Err(e),
    };

    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink private directory: {}", target.display()),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is not a directory", target.display())));
    }
    #[cfg(windows)]
    if win_acl::make_private(&target)? {
        tracing::info!("private directory {} was open to other users: closed to them", target.display());
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "unsafe private directory {}: owned by uid {}, expected {}",
                target.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        tighten_dir_mode_no_follow(&target, expected_uid)?;
        sync_dir(parent(&target))?;
        tracing::info!("tightened private directory {} permissions from {:04o} to 0700", target.display(), mode);
    }
    Ok(())
}

fn tighten_dir_mode_no_follow(dir: &Path, expected_uid: u32) -> io::Result<()> {
    let f = unixfs::open_no_follow(OpenOptions::new().read(true), unixfs::O_DIRECTORY, dir)?;
    let meta = f.metadata()?;
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "unsafe private directory {}: owned by uid {}, expected {}",
                dir.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    set_mode(&f, 0o700)?;
    let _ = f.sync_all();
    Ok(())
}

/// Leaves an existing directory to this user alone (`0700`), a link to it followed
pub fn restrict_dir(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return win_acl::make_private(&std::fs::canonicalize(dir)?).map(drop);
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// `name` in Windows' own directory
#[cfg(windows)]
pub fn system32(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    Path::new(&root).join("System32").join(name)
}

/// `fchmod`; nothing on Windows, where the directory's ACL is what counts
fn set_mode(f: &File, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    #[cfg(windows)]
    let _ = (f, mode);
    Ok(())
}

/// Whether `hard_link` failed because the file system has no hard links, or none between these two places
pub fn no_hard_link(e: &io::Error) -> bool {
    #[cfg(unix)]
    return matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV));
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED};
        e.raw_os_error()
            .is_some_and(|c| [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_NOT_SAME_DEVICE].contains(&(c as u32)))
    }
}

/// Opens `path` read-only with `O_NOFOLLOW`, refusing symlinks rather than following them.
pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    unixfs::open_no_follow(OpenOptions::new().read(true), 0, path)
}

/// Reads the entire contents of `path` without following a trailing symlink (`O_NOFOLLOW`).
pub fn read_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = open_read_no_follow(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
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
/// `hard_link` is required to close the TOCTOU race where another process creates `name` after the `symlink_metadata`
/// pre-check and before publication — it must NOT be replaced with `rename`, which would silently overwrite that file.
/// On filesystems that do not support hard links (`EPERM`/`EOPNOTSUPP`/`ENOSYS`/`EXDEV`), falls back to
/// `OpenOptions::create_new(true)` followed by `write_all`, `sync_all`, and `sync_dir`.
pub fn write_atomic_create_new(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<bool> {
    create_dir_all(dir)?;
    write_atomic_create_new_in_existing(dir, name, data, mode)
}

/// Like [`write_atomic_create_new`], requiring `dir` to already exist (useful when callers create and verify the
/// directory via [`ensure_private_dir`] before writing).
pub fn write_atomic_create_new_in_existing(dir: &Path, name: &str, data: &[u8], mode: u32) -> io::Result<bool> {
    let dst = dir.join(name);
    match std::fs::symlink_metadata(&dst) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let (tmp, mut f) = create_temp(dir, name, mode)?;
    let write_tmp = (|| -> io::Result<()> {
        set_mode(&f, mode)?;
        f.write_all(data)?;
        f.sync_all()
    })();
    if let Err(e) = write_tmp {
        drop(f);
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
        Err(e) if no_hard_link(&e) => {
            let _ = std::fs::remove_file(&tmp);
            let mut f = match OpenOptions::new().write(true).create_new(true).mode(mode).open(&dst) {
                Ok(f) => f,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                Err(err) => return Err(err),
            };
            let res = (|| -> io::Result<()> {
                set_mode(&f, mode)?;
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
    let (tmp, f) = create_temp(dir, name, mode)?;
    let r = (|| {
        set_mode(&f, mode)?;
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

/// Sequence number for the temporary names the atomic writers use, so two writers in the same directory (another
/// process may share it with the same pid) pick different names
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Creates a fresh temporary for `name` in `dir` with `create_new`, which makes this caller its only owner: a name
/// something else already holds is tried again with the next sequence number instead of being taken over and later
/// unlinked by a writer that did not create it.
fn create_temp(dir: &Path, name: &str, mode: u32) -> io::Result<(PathBuf, File)> {
    let mut taken = 0;
    loop {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("{}{}-{n}", temp_prefix(name), std::process::id()));
        match OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && taken < 64 => taken += 1,
            Err(e) => return Err(e),
        }
    }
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
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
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
    }

    /// Directories made earlier without syncing (a plain `create_dir_all`) are kept too, from the base down.
    #[test]
    fn directories_made_earlier_are_kept_from_the_base_down() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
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
    }

    /// Every directory made is followed by a sync of its parent, top down, before anything is written inside it.
    #[test]
    fn a_new_directory_is_kept_by_syncing_its_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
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
    }

    #[test]
    fn write_atomic_with_cleans_up_temp_on_closure_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_atomic(root, "target.bin", b"old", 0o600).unwrap();

        let err = write_atomic_with(root, "target.bin", 0o600, |mut f| {
            f.write_all(b"partial")?;
            Err(io::Error::other("boom"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(std::fs::read(root.join("target.bin")).unwrap(), b"old");
        let left: Vec<_> = std::fs::read_dir(root).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "failed write must remove temp file");
    }

    #[cfg(unix)]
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
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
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
    }

    /// A temporary name another writer already holds (a process sharing the directory under the same pid, or a file
    /// someone left there) is not ours: a writer must not fail on it nor unlink it, and must still remove its own.
    #[test]
    fn a_foreign_temporary_is_left_alone_by_failed_and_created_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let start = TEMP_SEQ.load(Ordering::Relaxed);
        let foreign: Vec<PathBuf> = (start..start + 32)
            .map(|n| dir.join(format!("{}{}-{n}", temp_prefix("target"), std::process::id())))
            .collect();
        for f in &foreign {
            std::fs::write(f, b"someone else's").unwrap();
        }

        let err = write_atomic_with_existing(dir, "target", 0o600, |_| Err(io::Error::other("boom"))).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert!(!dir.join("target").exists(), "a failed write must publish nothing");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), foreign.len(), "only its own temporary is removed");

        assert!(write_atomic_create_new_in_existing(dir, "target", b"ours", 0o600).unwrap());
        assert_eq!(std::fs::read(dir.join("target")).unwrap(), b"ours");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), foreign.len() + 1);
        for f in &foreign {
            assert_eq!(std::fs::read(f).unwrap(), b"someone else's", "{}", f.display());
        }
    }

    /// Lightweight `tracing::Subscriber` counting `INFO`-level events without pulling `tracing-subscriber` into `ictl-fs`.
    #[cfg(unix)]
    struct CountInfo(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[cfg(unix)]
    impl tracing::Subscriber for CountInfo {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::INFO
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::INFO {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_creates_tightens_permissive_and_rejects_symlink_or_wrong_owner() {
        use std::os::unix::fs::symlink;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();

        // 1. Missing nested directory is created 0o700 and its parent is synced (no spurious info log).
        let nested = root.join("sub/private");
        let info_count = Arc::new(AtomicUsize::new(0));
        take_synced_dirs();
        tracing::subscriber::with_default(CountInfo(info_count.clone()), || {
            ensure_private_dir(&nested).unwrap();
        });
        assert_eq!(std::fs::symlink_metadata(&nested).unwrap().mode() & 0o777, 0o700);
        let synced = take_synced_dirs();
        assert!(synced.contains(&root.join("sub")), "new private dir parent must be synced: {synced:?}");
        assert_eq!(info_count.load(Ordering::SeqCst), 0, "creating a fresh 0o700 dir must not log tightening info");

        // 2. Already-private 0o700 directory hot path: no redundant parent sync, no info log, mode preserved.
        take_synced_dirs();
        tracing::subscriber::with_default(CountInfo(info_count.clone()), || {
            ensure_private_dir(&nested).unwrap();
        });
        assert!(take_synced_dirs().is_empty(), "already-0o700 dir must not redundantly fsync parent");
        assert_eq!(info_count.load(Ordering::SeqCst), 0);

        // 3. Existing owned directories with any group/other bits (0o775, 0o755, 0o750) are tightened to 0o700,
        //    parent synced, and one info log emitted each (covering both 0o022 write bits and 0o055 read/exec bits).
        for (idx, (name, wide_mode)) in
            [("wide-775", 0o775), ("wide-755", 0o755), ("wide-750", 0o750)].into_iter().enumerate()
        {
            let wide = root.join(name);
            std::fs::create_dir(&wide).unwrap();
            std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(wide_mode)).unwrap();
            assert_eq!(std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777, wide_mode);

            take_synced_dirs();
            tracing::subscriber::with_default(CountInfo(info_count.clone()), || {
                ensure_private_dir(&wide).unwrap();
            });
            assert_eq!(
                std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777,
                0o700,
                "{name} ({wide_mode:04o}) must be tightened to 0o700"
            );
            let synced = take_synced_dirs();
            assert!(synced.contains(&root), "tightening {name} must sync parent: {synced:?}");
            assert_eq!(
                info_count.load(Ordering::SeqCst),
                idx + 1,
                "tightening {name} ({wide_mode:04o}) -> 0o700 must emit one info log"
            );
        }

        // 4. Existing owned read-only 0o500 directory has no group/other bits: accepted as-is without loosening.
        let ro = root.join("readonly-500");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        ensure_private_dir(&ro).unwrap();
        assert_eq!(std::fs::symlink_metadata(&ro).unwrap().mode() & 0o777, 0o500);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 5. Symlink to a real directory (including trailing `/` and `/.`) and dangling symlink are refused
        //    without altering the target directory's permissions.
        let target = root.join("real-target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o775)).unwrap();
        let link = root.join("link-to-dir");
        symlink(&target, &link).unwrap();
        for variant in [link.clone(), PathBuf::from(format!("{}/", link.display())), link.join(".")] {
            let err = ensure_private_dir(&variant).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "symlink {variant:?} must be refused");
        }
        assert_eq!(
            std::fs::symlink_metadata(&target).unwrap().mode() & 0o777,
            0o775,
            "refusing symlink must never chmod its target"
        );

        let dangling = root.join("dangling-link");
        symlink(root.join("does-not-exist"), &dangling).unwrap();
        assert_eq!(ensure_private_dir(&dangling).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // 6. Wrong owner (injected expected_uid != actual uid) is refused without modifying permissive mode.
        let other_owned = root.join("other-owner");
        std::fs::create_dir(&other_owned).unwrap();
        std::fs::set_permissions(&other_owned, std::fs::Permissions::from_mode(0o775)).unwrap();
        let wrong_uid = std::fs::symlink_metadata(&other_owned).unwrap().uid().wrapping_add(1);
        let err = ensure_private_dir_for_uid(&other_owned, wrong_uid).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::symlink_metadata(&other_owned).unwrap().mode() & 0o777,
            0o775,
            "wrong-owner directory must not be chmodded"
        );

        // 7. Regular file at path is refused with AlreadyExists.
        let file = root.join("plain-file");
        std::fs::write(&file, b"not a dir").unwrap();
        assert_eq!(ensure_private_dir(&file).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    }

    #[cfg(unix)]
    #[test]
    fn no_follow_read_and_create_new_in_existing_refuse_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("nofollow");
        ensure_private_dir(&root).unwrap();

        let real = root.join("real.txt");
        std::fs::write(&real, b"secret").unwrap();
        assert_eq!(read_no_follow(&real).unwrap(), b"secret");

        let link = root.join("link.txt");
        symlink(&real, &link).unwrap();
        assert!(read_no_follow(&link).is_err(), "read_no_follow must refuse symlinks");
        assert!(open_read_no_follow(&link).is_err(), "open_read_no_follow must refuse symlinks");

        // Dangling symlink at destination must be treated as already present and never clobbered or followed.
        let dangling_target = root.join("outside.txt");
        let dangling = root.join("dangling.json");
        symlink(&dangling_target, &dangling).unwrap();
        assert!(
            !write_atomic_create_new_in_existing(&root, "dangling.json", b"payload", 0o600).unwrap(),
            "dangling symlink must not be clobbered or followed"
        );
        assert!(!dangling_target.exists(), "dangling symlink target must not be created");
    }

    #[cfg(unix)]
    #[test]
    fn create_new_private_dir_creates_0700_syncs_parent_and_refuses_existing_entries() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();

        assert_eq!(create_new_private_dir(Path::new("")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            create_new_private_dir(&root.join("missing/child")).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "create_new_private_dir must not create missing parents"
        );

        let fresh = root.join("fresh");
        take_synced_dirs();
        create_new_private_dir(&fresh).unwrap();
        assert_eq!(std::fs::symlink_metadata(&fresh).unwrap().mode() & 0o777, 0o700);
        assert!(take_synced_dirs().contains(&root), "creating fresh private dir must sync parent");

        // Existing permissive directory must fail with AlreadyExists without altering its mode.
        let existing = root.join("existing-775");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(create_new_private_dir(&existing).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::symlink_metadata(&existing).unwrap().mode() & 0o777, 0o775);

        // Existing file and symlinks (live & dangling) must fail with AlreadyExists without following.
        let file = root.join("plain-file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(create_new_private_dir(&file).unwrap_err().kind(), io::ErrorKind::AlreadyExists);

        let link = root.join("link-to-existing");
        symlink(&existing, &link).unwrap();
        assert_eq!(create_new_private_dir(&link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::symlink_metadata(&existing).unwrap().mode() & 0o777, 0o775);

        let dangling = root.join("dangling");
        symlink(root.join("no-such-dir"), &dangling).unwrap();
        assert_eq!(create_new_private_dir(&dangling).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    }

    #[cfg(windows)]
    #[test]
    fn create_new_private_dir_and_ensure_private_dir_close_permissive_parent_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert!(
            std::process::Command::new("icacls")
                .arg(base)
                .args(["/grant", "*S-1-1-0:(OI)(CI)M"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let assert_private = |dir: &Path| {
            let f = unixfs::open_no_follow(OpenOptions::new().read(true), unixfs::O_DIRECTORY, dir).unwrap();
            assert!(win_acl::only_mine_to_write(&f).unwrap(), "{}", dir.display());
            drop(f);
            assert!(!win_acl::make_private(dir).unwrap(), "{}", dir.display());
        };

        let fresh = base.join("fresh");
        create_new_private_dir(&fresh).unwrap();
        assert_private(&fresh);
        assert_eq!(create_new_private_dir(&fresh).unwrap_err().kind(), io::ErrorKind::AlreadyExists);

        let nested = base.join("nested/priv");
        ensure_private_dir(&nested).unwrap();
        assert_private(&nested);

        let link = base.join("junction");
        let made =
            std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).args([&link, &fresh]).output().unwrap();
        assert!(made.status.success());
        assert_eq!(create_new_private_dir(&link).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(ensure_private_dir(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // Long paths (> 260 chars, >= CreateDirectoryW's 248-code-unit limit) must succeed atomically with protected ACLs.
        let mut long_parent = base
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .filter(|s| !s.starts_with("UNC"))
            .map_or_else(|| base.to_path_buf(), PathBuf::from);
        while long_parent.as_os_str().len() < 260 {
            long_parent.push("long-private-dir-segment-0123456789abcdef");
        }
        let long_ensured = long_parent.join("ensured-leaf");
        assert!(long_ensured.as_os_str().len() > 260);
        ensure_private_dir(&long_ensured).unwrap();
        assert_private(&long_ensured);

        let long_created = long_parent.join("created-leaf");
        assert!(long_created.as_os_str().len() > 260);
        create_new_private_dir(&long_created).unwrap();
        assert_private(&long_created);
    }
}
