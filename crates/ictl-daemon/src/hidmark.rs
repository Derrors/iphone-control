//! The phone's "viewed remotely" state left behind by a daemon that ended with a HID session open.
//!
//! The HID session holds the phone's screen media stream; closing it stops the stream, and the phone drops the
//! Dynamic Island's "viewed" icon and may auto-lock again. A daemon that ends without closing it (the watchdog's exit
//! while a request is stuck holding the device lock, a crash, SIGKILL) leaves the phone thinking it is still viewed:
//! the icon stays and the phone doesn't auto-lock, for minutes at least (iPhone16,2, iOS 27.2.1: still so 5 minutes
//! after a SIGKILL). Opening a session and closing it properly clears it.
//!
//! The watchdog can't close the session itself (the stuck request holds the lock it is behind), so the next daemon
//! does: a marker file per phone (`hid-open/<udid>` in the data directory) is written when a session opens and
//! removed when it closes properly. Markers found at start are cleared by opening and closing a session once the
//! phone is ready again ([`crate::Daemon`]'s supervision round).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Tries at clearing a phone's state before giving up on it
pub(crate) const TRIES: u32 = 3;

/// The marker for `udid` in `dir`, written atomically (`0o600`) inside a verified private (`0o700`) directory.
/// `None` if it couldn't be (nothing else depends on it)
pub(crate) fn mark(dir: &Path, udid: &str) -> Option<PathBuf> {
    let name = sanitize(udid)?;
    ictl_fs::ensure_private_dir(dir).ok()?;
    ictl_fs::write_atomic_in_existing(dir, &name, b"", 0o600).ok()?;
    Some(dir.join(name))
}

fn is_real_dir(dir: &Path) -> bool {
    let target: PathBuf = dir.components().collect();
    std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_dir())
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// The phones whose marker an earlier daemon left behind, each with no tries yet
pub(crate) fn left_over(dir: &Path) -> HashMap<String, u32> {
    if !is_real_dir(dir) {
        return HashMap::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return HashMap::new() };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().to_str().and_then(sanitize))
        .map(|u| (u, 0))
        .collect()
}

/// Whether an earlier daemon (of this instance or another) left `udid`'s marker: read again whenever this instance
/// takes the device's lease, since another may have had it meanwhile (docs/dev/multi-instance-plan.md 4.6)
pub(crate) fn is_left(dir: &Path, udid: &str) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    let Some(name) = sanitize(udid) else { return false };
    // Check canonical uppercase name first; fall back to exact spelling for markers written by older versions on
    // case-sensitive filesystems.
    is_regular_file(&dir.join(&name)) || (name != udid && is_regular_file(&dir.join(udid)))
}

/// Removes a marker file created by [`mark`] and syncs its parent directory.
pub(crate) fn remove_path(path: &Path) {
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        let _ = ictl_fs::remove(dir, name);
    }
}

pub(crate) fn remove_matching(dir: &Path, udid: &str) {
    let Some(key) = sanitize(udid) else { return };
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if sanitize(&name).as_deref() == Some(&key) {
            remove_path(&entry.path());
        }
    }
}

/// The marker for `udid` in `dir`, if any, removed
#[cfg(test)]
pub(crate) fn clear(dir: &Path, udid: &str) {
    if let Some(name) = sanitize(udid) {
        let _ = ictl_fs::remove(dir, &name);
        if name != udid {
            let _ = ictl_fs::remove(dir, udid);
        }
    }
}

/// A UDID as a canonical uppercase file name: letters, digits and dashes only (matches `lease.rs`).
pub(crate) fn sanitize(udid: &str) -> Option<String> {
    (!udid.is_empty() && udid.len() <= 64 && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| udid.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_outlive_the_process_until_cleared() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("hidmark");
        assert!(left_over(&dir).is_empty(), "no directory yet");
        let p = mark(&dir, "00008130-00aa00aa00aa00aa").unwrap();
        assert!(p.is_file());
        assert_eq!(p.file_name().and_then(|n| n.to_str()), Some("00008130-00AA00AA00AA00AA"));
        assert!(mark(&dir, "../escape").is_none(), "not a UDID");
        assert!(is_left(&dir, "00008130-00aa00aa00aa00aa"));
        assert!(is_left(&dir, "00008130-00AA00AA00AA00AA"));
        // the next daemon finds it normalized to uppercase
        assert_eq!(left_over(&dir), HashMap::from([("00008130-00AA00AA00AA00AA".to_owned(), 0)]));
        clear(&dir, "00008130-00aa00aa00aa00aa");
        assert!(left_over(&dir).is_empty());
        // legacy lowercase marker left by an older daemon is still recognized and normalized
        std::fs::write(dir.join("00008130-00aa00aa00aa00aa"), b"").unwrap();
        assert!(is_left(&dir, "00008130-00aa00aa00aa00aa"));
        assert_eq!(left_over(&dir), HashMap::from([("00008130-00AA00AA00AA00AA".to_owned(), 0)]));
    }

    #[cfg(unix)]
    #[test]
    fn hidmark_tightens_permissive_dir_uses_atomic_0600_and_rejects_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let _tmp = tempfile::tempdir().unwrap();
        let root = _tmp.path().to_path_buf();

        // 1. Owned 0o775 directory is tightened to 0o700, parent and dir are synced, marker file is 0o600.
        let wide = root.join("hid-open");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o775)).unwrap();
        ictl_fs::take_synced_dirs();
        let p = mark(&wide, "00008130-00aa00aa00aa00aa").unwrap();
        assert_eq!(std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(&p).unwrap().mode() & 0o777, 0o600);
        let synced = ictl_fs::take_synced_dirs();
        assert!(synced.contains(&root), "tightening must sync parent: {synced:?}");
        assert!(synced.contains(&wide), "atomic write must sync hid-open dir: {synced:?}");

        // 2. remove_path removes the marker and syncs the directory.
        ictl_fs::take_synced_dirs();
        remove_path(&p);
        assert!(!is_left(&wide, "00008130-00aa00aa00aa00aa"));
        assert!(ictl_fs::take_synced_dirs().contains(&wide));

        // 3. Symlink directory (including with trailing slash) is rejected by mark/is_left/left_over.
        let link_dir = root.join("hid-link");
        symlink(&wide, &link_dir).unwrap();
        assert!(mark(&link_dir, "PHONE-A").is_none());
        let slash_link = PathBuf::from(format!("{}/", link_dir.display()));
        assert!(mark(&slash_link, "PHONE-A").is_none());
        let _real = mark(&wide, "PHONE-A").unwrap();
        assert!(!is_left(&link_dir, "PHONE-A"));
        assert!(!is_left(&slash_link, "PHONE-A"));
        assert!(left_over(&link_dir).is_empty());
        assert!(left_over(&slash_link).is_empty());

        // 4. Symlink marker and subdirectory named like a UDID are ignored by is_left and left_over.
        let outside = root.join("outside-file");
        std::fs::write(&outside, b"").unwrap();
        symlink(&outside, wide.join("PHONE-SYM")).unwrap();
        std::fs::create_dir(wide.join("PHONE-SUBDIR")).unwrap();
        assert!(!is_left(&wide, "PHONE-SYM"));
        assert!(!is_left(&wide, "PHONE-SUBDIR"));
        assert_eq!(left_over(&wide), HashMap::from([("PHONE-A".to_owned(), 0)]));
    }
}
