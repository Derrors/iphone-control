//! A shared lease covers every host client and device operation. The updater alone takes the
//! exclusive lease, across daemon restarts. The kernel cancels either lease on process death.
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// The host's own directory for what isn't any one installation's: the maintenance lock, the instance registry's
/// anchor ([`crate::instance`]). Doesn't depend on `XDG_*`
pub fn host_dir() -> io::Result<PathBuf> {
    directory()
}

fn directory_with(root: bool, get: &dyn Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    // Independent of the socket, XDG runtime directory and executable: a second Viewer, even
    // one talking to a different socket, or a direct WDA client must still count as active.
    if root {
        return Ok(crate::SYSTEM_DATA_DIR.into());
    }
    Ok(PathBuf::from(get("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?)
        .join(".local/share/iphone-control"))
}

fn directory() -> io::Result<PathBuf> {
    directory_with(crate::running_as_root(), &|k| std::env::var_os(k))
}

fn lock(dir: &Path, operation: libc::c_int) -> io::Result<File> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let owner = dir.metadata()?;
    if owner.uid() != unsafe { libc::geteuid() } || owner.mode() & 0o022 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unsafe host maintenance directory"));
    }
    let path = dir.join("maintenance.lock");
    // Separate open file descriptions, including within the same process, conflict.
    let res = if operation == libc::LOCK_EX {
        ictl_fs::FileLock::try_lock_exclusive(&path)
    } else {
        ictl_fs::FileLock::try_lock_shared(&path)
    };
    match res {
        Ok(lock) => Ok(lock.into_file()),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Busy: host update or device client is active; retry when idle",
        )),
        Err(e) => Err(e),
    }
}

/// Busy is not always a client: the daemon itself holds the shared lease while it works on the phone (every
/// status tick, starting WDA, re-signing, the Apple ID check), from milliseconds to a couple of minutes
pub fn exclusive() -> io::Result<File> {
    lock(&directory()?, libc::LOCK_EX).map_err(|e| {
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
    let data = match std::fs::read(dir.join("maintenance.pending")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let path = PathBuf::from(OsString::from_vec(data));
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid maintenance journal path"));
    }
    Ok(path.try_exists()?.then_some(path))
}

/// Called under the exclusive lease, before the durable transaction journal is created.
/// Removing the journal at commit makes this pointer inert, even if the updater then dies.
pub fn mark_pending(journal: &Path) -> io::Result<()> {
    remember(&directory()?, journal)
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
    ictl_fs::write_atomic_in_existing(dir, "maintenance.pending", journal.as_os_str().as_bytes(), 0o600)
}

/// Takes a shared maintenance lease inside `dir` (checking `maintenance.pending`). Production callers use
/// [`shared`] so every installation shares one host-wide directory; tests may pass a temporary directory via
/// `shared_in` to avoid touching the developer's `HOME` or contending with a live host update.
pub fn shared_in(dir: &Path) -> io::Result<File> {
    let lease = lock(dir, libc::LOCK_SH)?;
    if let Some(journal) = pending(dir)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("Host update recovery pending ({}); run iphone-control update recover", journal.display()),
        ));
    }
    Ok(lease)
}

pub fn shared() -> io::Result<File> {
    shared_in(&directory()?)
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
        let dir = std::env::temp_dir().join(format!("ictl-pending-{}", std::process::id()));
        let install = dir.join("prefix").join("journal.json");
        let other = dir.join("another-prefix").join("journal.json");
        let lease = lock(&dir, libc::LOCK_EX).unwrap();
        remember(&dir, &install).unwrap();
        std::fs::create_dir_all(install.parent().unwrap()).unwrap();
        std::fs::write(&install, "prepared").unwrap();
        drop(lease);
        // refused for the journal left behind, not because the lock is still held
        assert!(is_pending(&shared_once_free(&dir).unwrap_err()));
        assert_eq!(remember(&dir, &other).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        std::fs::remove_file(install).unwrap();
        shared_once_free(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The refusal for a pending transaction ([`shared_in`]), not for a lock held by someone
    fn is_pending(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::WouldBlock && e.to_string().contains("recovery pending")
    }

    /// [`shared_in`] once the lock is free again (see [`once_free`]): a refusal for a pending transaction is returned
    /// at once
    fn shared_once_free(dir: &Path) -> io::Result<File> {
        for _ in 0..100 {
            match shared_in(dir) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && !is_pending(&e) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                r => return r,
            }
        }
        shared_in(dir)
    }
    /// A lock that is free again: another test spawning a process meanwhile (procs.rs) briefly holds a copy of the
    /// dropped descriptor in the child until it execs, and the lock with it
    fn once_free(dir: &Path, operation: libc::c_int) -> File {
        for _ in 0..100 {
            match lock(dir, operation) {
                Ok(f) => return f,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                Err(e) => panic!("{e}"),
            }
        }
        panic!("still locked after 2 s");
    }

    #[test]
    fn readers_exclude_maintenance_and_resume_after_it() {
        let dir = std::env::temp_dir().join(format!("ictl-lease-{}", std::process::id()));
        let client = lock(&dir, libc::LOCK_SH).unwrap();
        let signing = lock(&dir, libc::LOCK_SH).unwrap();
        assert_eq!(lock(&dir, libc::LOCK_EX).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(client);
        assert!(lock(&dir, libc::LOCK_EX).is_err());
        drop(signing);
        let update = once_free(&dir, libc::LOCK_EX);
        assert!(lock(&dir, libc::LOCK_SH).is_err());
        drop(update);
        once_free(&dir, libc::LOCK_SH);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_dir_pins_existing_resolution_and_ignores_all_xdg_vars() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().rev().find(|(key, _)| *key == k).map(|(_, v)| OsString::from(v))
        };

        // Non-root with HOME set
        assert_eq!(
            directory_with(false, &lookup(&[("HOME", "/home/u")])).unwrap(),
            PathBuf::from("/home/u/.local/share/iphone-control")
        );
        // Setting ANY XDG_* or ICTL_* variable must never change host_dir
        let polluted = lookup(&[
            ("HOME", "/home/u"),
            ("XDG_DATA_HOME", "/other/data"),
            ("XDG_CONFIG_HOME", "/other/config"),
            ("XDG_CACHE_HOME", "/other/cache"),
            ("XDG_RUNTIME_DIR", "/other/run"),
            (crate::env::DATA_DIR, "/other/ictl"),
            (crate::env::SOCKET, "/other/ctl.sock"),
        ]);
        assert_eq!(directory_with(false, &polluted).unwrap(), PathBuf::from("/home/u/.local/share/iphone-control"));
        assert_eq!(directory_with(true, &polluted).unwrap(), PathBuf::from(crate::SYSTEM_DATA_DIR));

        // Relative HOME preserved as-is
        assert_eq!(
            directory_with(false, &lookup(&[("HOME", "rel/home")])).unwrap(),
            PathBuf::from("rel/home/.local/share/iphone-control")
        );
        // Missing HOME returns error
        let err = directory_with(false, &lookup(&[("XDG_DATA_HOME", "/other/data")])).unwrap_err();
        assert!(err.to_string().contains("HOME is not set"), "{err}");
        // Pre-fix behavior (updated in E1-b implementation commit): empty HOME yields relative `.local/share/iphone-control`
        assert_eq!(
            directory_with(false, &lookup(&[("HOME", "")])).unwrap(),
            PathBuf::from(".local/share/iphone-control")
        );
        // Root returns SYSTEM_DATA_DIR even with no HOME
        assert_eq!(directory_with(true, &lookup(&[])).unwrap(), PathBuf::from(crate::SYSTEM_DATA_DIR));
    }
}
