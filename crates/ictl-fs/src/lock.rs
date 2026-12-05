//! Advisory `flock` file locks with `O_NOFOLLOW`, `0o600` creation mode, `EINTR` retry, and RAII release.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Holds an open file descriptor carrying a kernel `flock(2)` lock; dropping it closes the descriptor and
/// releases the lock (as does process death).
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
        Self::try_lock_exclusive_file(file)
    }

    /// Opens `path` (`0o600`, `O_NOFOLLOW`, creating it if missing) and blocks until a shared lock is acquired.
    pub fn lock_shared(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path, 0o600)?;
        Self::lock_shared_file(file)
    }

    /// Opens `path` (`0o600`, `O_NOFOLLOW`, creating it if missing) and acquires a shared lock without blocking.
    pub fn try_lock_shared(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path, 0o600)?;
        Self::try_lock_shared_file(file)
    }

    /// Blocks until an exclusive lock is acquired on an already-opened [`File`].
    pub fn lock_exclusive_file(file: File) -> io::Result<Self> {
        flock_loop(file.as_raw_fd(), libc::LOCK_EX)?;
        Ok(Self(file))
    }

    /// Acquires an exclusive lock on an already-opened [`File`] without blocking.
    pub fn try_lock_exclusive_file(file: File) -> io::Result<Self> {
        try_flock_nonblocking(&file, true)?;
        Ok(Self(file))
    }

    /// Blocks until a shared lock is acquired on an already-opened [`File`].
    pub fn lock_shared_file(file: File) -> io::Result<Self> {
        flock_loop(file.as_raw_fd(), libc::LOCK_SH)?;
        Ok(Self(file))
    }

    /// Acquires a shared lock on an already-opened [`File`] without blocking.
    pub fn try_lock_shared_file(file: File) -> io::Result<Self> {
        try_flock_nonblocking(&file, false)?;
        Ok(Self(file))
    }

    /// Borrows the underlying [`File`].
    pub fn file(&self) -> &File {
        &self.0
    }

    /// Unwraps the underlying [`File`] while keeping the kernel lock held for as long as that [`File`] lives.
    pub fn into_file(self) -> File {
        self.0
    }
}

impl AsRawFd for FileLock {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Opens a lock file with `O_NOFOLLOW`, `create(true)`, `truncate(false)`, and `mode`.
pub fn open_lock_file(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(path)
}

/// Performs a single non-blocking `flock(2)` attempt (`LOCK_EX | LOCK_NB` when `exclusive`, else `LOCK_SH | LOCK_NB`),
/// retrying only on `EINTR`.
pub fn try_flock_nonblocking(file: &File, exclusive: bool) -> io::Result<()> {
    let op = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH } | libc::LOCK_NB;
    flock_loop(file.as_raw_fd(), op)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lock_exclusive_blocks_second_opener_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!("ictl-flock-ex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.lock");

        let guard = FileLock::try_lock_exclusive(&path).unwrap();
        let err = FileLock::try_lock_exclusive(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let sh_err = FileLock::try_lock_shared(&path).unwrap_err();
        assert_eq!(sh_err.kind(), io::ErrorKind::WouldBlock);

        drop(guard);
        let second = FileLock::try_lock_exclusive(&path).unwrap();
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_lock_shared_allows_concurrent_readers_and_blocks_writer() {
        let dir = std::env::temp_dir().join(format!("ictl-flock-sh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.lock");

        let r1 = FileLock::try_lock_shared(&path).unwrap();
        let r2 = FileLock::try_lock_shared(&path).unwrap();
        let ex_err = FileLock::try_lock_exclusive(&path).unwrap_err();
        assert_eq!(ex_err.kind(), io::ErrorKind::WouldBlock);

        drop(r1);
        assert_eq!(FileLock::try_lock_exclusive(&path).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(r2);
        let _w = FileLock::try_lock_exclusive(&path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
