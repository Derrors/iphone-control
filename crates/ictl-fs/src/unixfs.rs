//! Cross-platform subset of `std::os::unix::fs` used by the workspace.
//!
//! On Windows, modes and owners on files are ignored because a file there is private to its user via its directory's
//! protected ACL (`ensure_private_dir`, `create_new_private_dir`, and `restrict_dir`, backed by `win_acl`).
//!
//! `DirBuilderExt` is intentionally **not** exposed here: a silent Windows no-op `DirBuilder::mode(0o700)` creates a
//! false sense of security when a directory is created outside `%USERPROFILE%`. Always use
//! [`crate::ensure_private_dir`] or [`crate::create_new_private_dir`] instead.
//!
//! ```compile_fail,E0432
//! use ictl_fs::unixfs::DirBuilderExt;
//! ```

#[cfg(unix)]
pub use libc::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
#[cfg(unix)]
pub use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};

/// `options.open(path)` with `O_NOFOLLOW` and `flags`: an error when `path` is a link
#[cfg(unix)]
pub fn open_no_follow(
    options: &mut std::fs::OpenOptions,
    flags: i32,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    options.custom_flags(O_NOFOLLOW | flags).open(path)
}

/// Device and inode of the entry itself (a link not followed)
#[cfg(unix)]
pub fn file_id(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    let m = std::fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}

/// [`file_id`] of an open file
#[cfg(unix)]
pub fn open_file_id(f: &std::fs::File) -> std::io::Result<(u64, u64)> {
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}

/// The effective uid, the owner [`MetadataExt::uid`] gives a file of this user's (on Windows a fixed non-root
/// `WIN_UID`, as `uid()` there)
#[cfg(unix)]
pub fn geteuid() -> u32 {
    // SAFETY: `geteuid()` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
pub fn getuid() -> u32 {
    // SAFETY: `getuid()` has no preconditions and never fails.
    unsafe { libc::getuid() }
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use std::fs::{Metadata, OpenOptions, Permissions};
    use std::io;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};

    /// What opening a directory takes
    pub const O_DIRECTORY: i32 = FILE_FLAG_BACKUP_SEMANTICS as i32;
    pub const O_NONBLOCK: i32 = 0;

    pub use crate::win_acl::{file_id, open_file_id};

    /// The flag opens the link itself instead of refusing it, so it is refused here
    pub fn open_no_follow(options: &mut OpenOptions, flags: i32, path: &Path) -> io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        let f = options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | flags as u32).open(path)?;
        if f.metadata()?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} is a link", path.display())));
        }
        Ok(f)
    }

    /// Not 0: code that treats uid 0 as a system-wide (root) install must see a user's own one
    pub const WIN_UID: u32 = 1000;

    pub fn geteuid() -> u32 {
        WIN_UID
    }

    pub fn getuid() -> u32 {
        WIN_UID
    }

    pub trait OpenOptionsExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
    }
    impl OpenOptionsExt for OpenOptions {
        fn mode(&mut self, _: u32) -> &mut Self {
            self
        }
    }

    pub trait PermissionsExt {
        fn mode(&self) -> u32;
        fn set_mode(&mut self, mode: u32);
        fn from_mode(mode: u32) -> Self;
    }
    impl PermissionsExt for Permissions {
        fn mode(&self) -> u32 {
            if self.readonly() { 0o400 } else { 0o600 }
        }
        fn set_mode(&mut self, _: u32) {}
        // always writable (a read-only file can't be renamed over on Windows)
        fn from_mode(_: u32) -> Self {
            static WRITABLE: std::sync::OnceLock<Permissions> = std::sync::OnceLock::new();
            WRITABLE
                .get_or_init(|| {
                    // std gives a `Permissions` only with a file, and it carries that file's attributes: a directory's
                    // have FILE_ATTRIBUTE_DIRECTORY, which a file refuses (os error 87). This program's own file may
                    // have been moved aside by an update, so it comes second
                    let mut p = std::fs::metadata(crate::system32("ntdll.dll"))
                        .or_else(|_| std::fs::metadata(std::env::current_exe()?))
                        .expect("a file to take permissions from")
                        .permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    p.set_readonly(false);
                    p
                })
                .clone()
        }
    }

    /// Owner [`WIN_UID`] (= [`geteuid`]) and a private mode, so ownership and mode checks made for Unix pass
    pub trait MetadataExt {
        fn uid(&self) -> u32;
        fn gid(&self) -> u32;
        fn mode(&self) -> u32;
        fn ino(&self) -> u64;
        fn dev(&self) -> u64;
        fn size(&self) -> u64;
        fn mtime(&self) -> i64;
        fn ctime(&self) -> i64;
        fn ctime_nsec(&self) -> i64;
        fn mtime_nsec(&self) -> i64;
    }
    fn secs(t: io::Result<std::time::SystemTime>) -> i64 {
        t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
    }
    impl MetadataExt for Metadata {
        fn uid(&self) -> u32 {
            WIN_UID
        }
        fn gid(&self) -> u32 {
            WIN_UID
        }
        fn mode(&self) -> u32 {
            if self.is_dir() { 0o040700 } else { 0o100600 }
        }
        // no inode in std's metadata: "the same file" is [`file_id`]'s to say; these only go into change stamps
        fn ino(&self) -> u64 {
            0
        }
        fn dev(&self) -> u64 {
            0
        }
        fn size(&self) -> u64 {
            self.len()
        }
        fn mtime(&self) -> i64 {
            secs(self.modified())
        }
        fn ctime(&self) -> i64 {
            secs(self.created())
        }
        fn ctime_nsec(&self) -> i64 {
            0
        }
        fn mtime_nsec(&self) -> i64 {
            self.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.subsec_nanos().into())
        }
    }

    /// Positional I/O as on Unix (Windows' `seek_*` also moves the cursor, which these callers don't use)
    pub trait FileExt {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
        fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    }
    impl FileExt for std::fs::File {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            std::os::windows::fs::FileExt::seek_read(self, buf, offset)
        }
        fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
            while !buf.is_empty() {
                let n = std::os::windows::fs::FileExt::seek_write(self, buf, offset)?;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                buf = &buf[n..];
                offset += n as u64;
            }
            Ok(())
        }
    }

    pub fn symlink(original: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
        if original.as_ref().is_dir() {
            std::os::windows::fs::symlink_dir(original, link)
        } else {
            std::os::windows::fs::symlink_file(original, link)
        }
    }
}
