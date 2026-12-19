//! Advisory `flock` file locks with `O_NOFOLLOW`, `0o600` creation mode, `EINTR` retry, and RAII release.

use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;

use crate::unixfs::OpenOptionsExt;

/// Holds an open file descriptor carrying a kernel `flock(2)` lock; dropping it explicitly calls `flock(LOCK_UN)`
/// before closing the descriptor (and process death also releases the lock).
///
/// Explicit `LOCK_UN` on drop avoids the multithreaded `fork()..execve()` window: even with `O_CLOEXEC`, a child
/// forked by another thread briefly holds a duplicated descriptor referencing the same open file description until
/// `execve()`, so closing the parent's descriptor alone would leave the lock held and fail non-blocking `try_lock`
/// attempts with `WouldBlock`.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Opens `path` (`0o600`, `O_NOFOLLOW`, creating it if missing) and blocks until an exclusive lock is acquired.
    pub fn lock_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path, 0o600)?;
        Self::lock_exclusive_file(file)
    }

    /// Opens `path` (`0o600`, `O_NOFOLLOW`, creating it if missing) and acquires an exclusive lock without blocking.
    /// Returns [`io::ErrorKind::WouldBlock`] if another open file description holds a conflicting lock.
    pub fn try_lock_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path, 0o600)?;
        Self::try_lock_exclusive_file(file).map_err(|(_, e)| e)
    }

    /// Opens `path` (`0o600`, `O_NOFOLLOW`, creating it if missing) and acquires a shared lock without blocking.
    pub fn try_lock_shared(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path, 0o600)?;
        Self::try_lock_shared_file(file)
    }

    /// Blocks until an exclusive lock is acquired on an already-opened [`File`].
    pub fn lock_exclusive_file(file: File) -> io::Result<Self> {
        sys::lock(&file, true, true)?;
        Ok(Self(file))
    }

    /// Acquires an exclusive lock on an already-opened [`File`] without blocking.
    ///
    /// On failure, returns the original unlocked [`File`] alongside the error so retry loops can reuse the
    /// descriptor while ensuring locked descriptors always remain wrapped in [`FileLock`].
    pub fn try_lock_exclusive_file(file: File) -> Result<Self, (File, io::Error)> {
        match try_flock_nonblocking(&file, true) {
            Ok(()) => Ok(Self(file)),
            Err(err) => Err((file, err)),
        }
    }

    /// Acquires a shared lock on an already-opened [`File`] without blocking.
    pub fn try_lock_shared_file(file: File) -> io::Result<Self> {
        try_flock_nonblocking(&file, false)?;
        Ok(Self(file))
    }

    /// Borrows the underlying [`File`] while keeping the RAII lock guard intact.
    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = sys::unlock(&self.0);
    }
}

#[cfg(unix)]
impl AsRawFd for FileLock {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Opens a lock file with `O_NOFOLLOW`, `create(true)`, `truncate(false)`, and `mode`.
pub fn open_lock_file(path: &Path, mode: u32) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false).mode(mode);
    crate::unixfs::open_no_follow(&mut o, 0, path)
}

/// A single non-blocking lock attempt; a conflicting lock is [`io::ErrorKind::WouldBlock`].
fn try_flock_nonblocking(file: &File, exclusive: bool) -> io::Result<()> {
    sys::lock(file, exclusive, false)
}

#[cfg(unix)]
mod sys {
    use super::*;

    /// `flock(2)`, retried only on `EINTR`
    pub fn lock(file: &File, exclusive: bool, wait: bool) -> io::Result<()> {
        let op = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
        flock_loop(file.as_raw_fd(), if wait { op } else { op | libc::LOCK_NB })
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        flock_loop(file.as_raw_fd(), libc::LOCK_UN)
    }

    fn flock_loop(fd: RawFd, op: libc::c_int) -> io::Result<()> {
        loop {
            // SAFETY: `fd` is owned by an open `File` borrowed for the duration of this call.
            if unsafe { libc::flock(fd, op) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// `LockFileEx` on one byte far past the end: a lock there is mandatory, and one over the contents (what std's
/// `File::lock` takes) would keep everyone else from reading who holds the lease
#[cfg(windows)]
mod sys {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    fn byte() -> OVERLAPPED {
        // SAFETY: plain data, for which all zeroes is valid
        let mut o: OVERLAPPED = unsafe { std::mem::zeroed() };
        o.Anonymous.Anonymous.OffsetHigh = 0x7fff_ffff;
        o
    }

    pub fn lock(file: &File, exclusive: bool, wait: bool) -> io::Result<()> {
        let flags =
            if exclusive { LOCKFILE_EXCLUSIVE_LOCK } else { 0 } | if wait { 0 } else { LOCKFILE_FAIL_IMMEDIATELY };
        // SAFETY: a live handle opened for synchronous use: the call is over when it returns
        if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut byte()) } != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        Err(if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) { io::ErrorKind::WouldBlock.into() } else { e })
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        // SAFETY: as above
        if unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut byte()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lock_exclusive_blocks_second_opener_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");

        let guard = FileLock::try_lock_exclusive(&path).unwrap();
        let err = FileLock::try_lock_exclusive(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let sh_err = FileLock::try_lock_shared(&path).unwrap_err();
        assert_eq!(sh_err.kind(), io::ErrorKind::WouldBlock);

        drop(guard);
        let second = FileLock::try_lock_exclusive(&path).unwrap();
        drop(second);
    }

    #[test]
    fn file_lock_shared_allows_concurrent_readers_and_blocks_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");

        let r1 = FileLock::try_lock_shared(&path).unwrap();
        let r2 = FileLock::try_lock_shared(&path).unwrap();
        let ex_err = FileLock::try_lock_exclusive(&path).unwrap_err();
        assert_eq!(ex_err.kind(), io::ErrorKind::WouldBlock);

        drop(r1);
        assert_eq!(FileLock::try_lock_exclusive(&path).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(r2);
        let _w = FileLock::try_lock_exclusive(&path).unwrap();
    }

    /// Simulates another thread's `fork()..execve()` transiently holding a duplicated fd to the same open file
    /// description: dropping `FileLock` must call `LOCK_UN` so non-blocking `try_lock` succeeds immediately while
    /// the duplicate fd is still open.
    #[cfg(unix)]
    #[test]
    fn file_lock_drop_unlocks_immediately_even_with_duplicated_fd() {
        use std::os::fd::{FromRawFd, OwnedFd};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");

        // Exclusive lock with a live dup() fd
        let guard = FileLock::try_lock_exclusive(&path).unwrap();
        let dup_raw = unsafe { libc::dup(guard.as_raw_fd()) };
        assert!(dup_raw >= 0, "dup failed: {}", io::Error::last_os_error());
        let _dup = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        assert_eq!(FileLock::try_lock_exclusive(&path).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        drop(guard);
        let reacquired = FileLock::try_lock_exclusive(&path).expect("LOCK_UN must release despite live dup fd");
        drop(reacquired);
        drop(_dup);

        // Shared lock with a live dup() fd
        let shared = FileLock::try_lock_shared(&path).unwrap();
        let dup_raw = unsafe { libc::dup(shared.as_raw_fd()) };
        assert!(dup_raw >= 0, "dup failed: {}", io::Error::last_os_error());
        let _dup_shared = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        assert_eq!(FileLock::try_lock_exclusive(&path).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        drop(shared);
        let exclusive = FileLock::try_lock_exclusive(&path).expect("LOCK_UN on shared lock must release immediately");
        drop(exclusive);
        drop(_dup_shared);
    }

    /// Sharing a `FileLock` through `Arc<FileLock>` (as device lease `Hold` handles do) must keep the lock held
    /// until the last `Arc` drops, and then unlock immediately even with a duplicated fd still open.
    #[cfg(unix)]
    #[test]
    fn arc_file_lock_keeps_lock_until_last_handle_drops() {
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");

        let owner = Arc::new(FileLock::try_lock_exclusive(&path).unwrap());
        let hold = Arc::clone(&owner);
        let dup_raw = unsafe { libc::dup(owner.as_raw_fd()) };
        assert!(dup_raw >= 0, "dup failed: {}", io::Error::last_os_error());
        let _dup = unsafe { OwnedFd::from_raw_fd(dup_raw) };

        drop(owner);
        assert_eq!(
            FileLock::try_lock_exclusive(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "lock must stay held while a cloned Arc<FileLock> handle is alive"
        );

        drop(hold);
        let next = FileLock::try_lock_exclusive(&path).expect("dropping last Arc<FileLock> must unlock immediately");
        drop(next);
        drop(_dup);
    }
}
