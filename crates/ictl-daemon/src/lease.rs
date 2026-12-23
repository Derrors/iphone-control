//! Device leases (docs/dev/multi-instance-plan.md 4.1): one process at a time works with a device.
//!
//! A lease is `flock(LOCK_EX)` on `<data root>/devices/<UDID in upper case>.lock`. The file is only ever created,
//! never removed or replaced, so every process locks the same inode; the kernel lets go of the lock when the holder
//! ends, however it ends. Who holds a lease is what `flock` says, nothing else.
//!
//! The holder writes a short description of itself into the file ([`Holder`]): which instance (or a `probe:`, a
//! short lease to read a device's details for display), its process, and the device's name, model and iOS version.
//! It is a hint for others to show (`devices` lists a device another instance controls by it, without reading the
//! device): it may be half written or out of date.

use ictl_fs::unixfs::FileExt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The hint's size in the file: written whole each time, so a shorter one leaves nothing of a longer one behind
const HINT_LEN: usize = 512;
const INSTANCE: &str = "instance:";
const PROBE: &str = "probe:";

/// Who holds a lease, as the holder describes itself (a hint, see the module)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// `instance:<name>` or `probe:<name>`
    pub by: String,
    pub pid: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub ios: String,
}

impl Holder {
    /// The instance `name` controlling the device
    pub fn instance(name: &str) -> Self {
        Self { by: format!("{INSTANCE}{name}"), pid: std::process::id(), ..Self::default() }
    }

    /// The instance `name` reading the device's details for a moment
    pub fn probe(name: &str) -> Self {
        Self { by: format!("{PROBE}{name}"), pid: std::process::id(), ..Self::default() }
    }

    /// The instance controlling the device; `None` for a probe or a hint that can't be read
    pub fn instance_name(&self) -> Option<&str> {
        self.by.strip_prefix(INSTANCE)
    }

    /// Written by this process as the instance `name`: a lease it let go of, still held by its own work
    pub fn is_own(&self, name: &str) -> bool {
        self.pid == std::process::id() && self.instance_name() == Some(name)
    }

    pub fn is_probe(&self) -> bool {
        self.by.starts_with(PROBE)
    }

    /// The same holder, describing `info`'s device
    pub fn with_device(mut self, info: Option<&ictl_device::DeviceInfo>) -> Self {
        if let Some(i) = info {
            self.name = cap(&i.name);
            self.model = cap(&i.product_type);
            self.ios = cap(&i.product_version);
        }
        self
    }
}

/// Room for every field in [`HINT_LEN`]
fn cap(s: &str) -> String {
    s.chars().take(96).collect()
}

/// A held lease; let go of when dropped, and every [`Hold`] of it with it
#[derive(Debug)]
pub struct Lease {
    lock: std::sync::Arc<ictl_fs::FileLock>,
    udid: String,
    described: Holder,
}

/// What keeps a lease held for work still going on after the instance let go of it (docs/dev/multi-instance-plan.md
/// 10.5): the lock is held behind `Arc<ictl_fs::FileLock>` so a re-signing thread still installing on the device keeps
/// it from another instance until the last handle drops (which calls `LOCK_UN` before closing the descriptor)
#[derive(Debug, Clone)]
pub struct Hold(#[allow(dead_code)] std::sync::Arc<ictl_fs::FileLock>);

impl Lease {
    /// Keeps the lease held for as long as the `Hold` is
    pub fn hold(&self) -> Hold {
        Hold(self.lock.clone())
    }

    /// The device, as it was named when the lease was taken
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// Whether this is the lease of `udid` (in either case)
    pub fn is_for(&self, udid: &str) -> bool {
        self.udid.eq_ignore_ascii_case(udid)
    }

    /// Writes the hint again when it changed
    pub fn describe(&mut self, holder: Holder) -> io::Result<()> {
        if holder == self.described {
            return Ok(());
        }
        write_hint(self.lock.file(), &holder)?;
        self.described = holder;
        Ok(())
    }
}

/// What [`try_claim`] found
#[derive(Debug)]
pub enum Claim {
    Got(Lease),
    /// Someone else holds it; what it says of itself, if that can be read
    Held(Option<Holder>),
}

/// A UDID that can name a file: usbmuxd's are letters, digits and dashes
fn valid_udid(udid: &str) -> bool {
    !udid.is_empty() && udid.len() <= 64 && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn path(dir: &Path, udid: &str) -> io::Result<PathBuf> {
    if !valid_udid(udid) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("not a device UDID: {udid:?}")));
    }
    Ok(dir.join(format!("{}.lock", udid.to_ascii_uppercase())))
}

const CLAIM_ATTEMPTS: usize = 3;
const CLAIM_RETRY_GAP: std::time::Duration = std::time::Duration::from_millis(5);

fn open_lease_file(dir: &Path, udid: &str) -> io::Result<File> {
    let p = path(dir, udid)?;
    ictl_fs::ensure_private_dir(dir)?;
    // std opens with O_CLOEXEC: a child the daemon starts doesn't keep the lease after it ends
    ictl_fs::open_lock_file(&p, 0o600)
}

enum Attempt {
    Got(ictl_fs::FileLock),
    Busy(File),
}

/// One non-blocking claim attempt: `Got` = lock acquired, `Busy(file)` = still held (returning the unlocked `file`
/// for retry or hint reading), `Err` = I/O error.
fn attempt(file: File) -> io::Result<Attempt> {
    match ictl_fs::FileLock::try_lock_exclusive_file(file) {
        Ok(lock) => Ok(Attempt::Got(lock)),
        Err((f, e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(Attempt::Busy(f)),
        Err((_, e)) => Err(e),
    }
}

fn finish_claim(lock: ictl_fs::FileLock, udid: &str, holder: Holder) -> io::Result<Claim> {
    write_hint(lock.file(), &holder)?;
    Ok(Claim::Got(Lease { lock: std::sync::Arc::new(lock), udid: udid.to_owned(), described: holder }))
}

/// Takes the lease of `udid` if no one holds it, describing the holder as `holder`. Never waits
pub fn try_claim(dir: &Path, udid: &str, holder: Holder) -> io::Result<Claim> {
    let mut file = open_lease_file(dir, udid)?;
    // a few tries a few milliseconds apart: [`holder`] takes a shared lock for an instant on a lease no one holds
    for _ in 1..CLAIM_ATTEMPTS {
        match attempt(file)? {
            Attempt::Got(lock) => return finish_claim(lock, udid, holder),
            Attempt::Busy(f) => {
                file = f;
                std::thread::sleep(CLAIM_RETRY_GAP);
            }
        }
    }
    match attempt(file)? {
        Attempt::Got(lock) => finish_claim(lock, udid, holder),
        Attempt::Busy(f) => Ok(Claim::Held(live_hint(&f))),
    }
}

/// Async variant of [`try_claim`] for Tokio / `LocalSet` callers: retries with `tokio::time::sleep` instead of
/// blocking the executor thread via `std::thread::sleep`.
pub async fn try_claim_async(dir: &Path, udid: &str, holder: Holder) -> io::Result<Claim> {
    let mut file = open_lease_file(dir, udid)?;
    for _ in 1..CLAIM_ATTEMPTS {
        match attempt(file)? {
            Attempt::Got(lock) => return finish_claim(lock, udid, holder),
            Attempt::Busy(f) => {
                file = f;
                tokio::time::sleep(CLAIM_RETRY_GAP).await;
            }
        }
    }
    match attempt(file)? {
        Attempt::Got(lock) => finish_claim(lock, udid, holder),
        Attempt::Busy(f) => Ok(Claim::Held(live_hint(&f))),
    }
}

/// Best-effort liveness probe via `kill(pid, 0)`: returns `true` when the PID exists (including `EPERM` when owned by
/// another user) and `false` on `ESRCH` or invalid/zero PIDs, filtering stale hints from exited processes.
#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    pid > 0 && ictl_fs::procgroup::any_left(pid)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: signal 0 only probes process existence without delivering a signal.
    if unsafe { libc::kill(raw, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn live_hint(file: &File) -> Option<Holder> {
    read_hint(file).filter(|h| pid_alive(h.pid))
}

/// What the holder of `udid`'s lease says of itself, without taking it; `None` when no one holds it, the hint can't
/// be read, or the recorded PID has already exited
pub fn holder(dir: &Path, udid: &str) -> Option<Holder> {
    let target: PathBuf = dir.components().collect();
    if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_dir()) {
        return None;
    }
    let file = ictl_fs::open_read_no_follow(&path(&target, udid).ok()?).ok()?;
    let probe = file.try_clone().ok()?;
    // held: a shared lock fails with WouldBlock while an exclusive lock is held; any other error is treated as unknown.
    match ictl_fs::FileLock::try_lock_shared_file(probe) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => live_hint(&file),
        _ => None,
    }
}

/// Serializes `holder` into an exact [`HINT_LEN`]-byte space-padded JSON record.
/// Multi-byte UTF-8 or JSON-escaped fields are trimmed on char boundaries before serialization so the buffer is never
/// sliced mid-string or mid-codepoint (which previously produced invalid JSON that [`read_hint`] discarded).
fn encode_hint(holder: &Holder) -> io::Result<Vec<u8>> {
    let mut buf = serde_json::to_vec(holder).map_err(io::Error::other)?;
    if buf.len() <= HINT_LEN {
        buf.resize(HINT_LEN, b' ');
        return Ok(buf);
    }
    let mut trimmed = holder.clone();
    // Trim expendable display fields first (`name` -> `model` -> `ios` -> `by`), preserving `by` and `pid` whenever possible.
    fn shrink_to_fit(trimmed: &mut Holder, pick: impl Fn(&mut Holder) -> &mut String) -> io::Result<Option<Vec<u8>>> {
        loop {
            let buf = serde_json::to_vec(trimmed).map_err(io::Error::other)?;
            if buf.len() <= HINT_LEN {
                return Ok(Some(buf));
            }
            let field = pick(trimmed);
            if field.is_empty() {
                return Ok(None);
            }
            // Drop excess characters proportionally (at least 1) on valid UTF-8 char boundaries.
            let over = buf.len() - HINT_LEN;
            let chars = field.chars().count();
            let drop_chars = (over / 3).max(1).min(chars);
            let keep = chars - drop_chars;
            if let Some((idx, _)) = field.char_indices().nth(keep) {
                field.truncate(idx);
            } else {
                field.clear();
            }
        }
    }
    for pick in [
        (|h: &mut Holder| &mut h.name) as fn(&mut Holder) -> &mut String,
        |h| &mut h.model,
        |h| &mut h.ios,
        |h| &mut h.by,
    ] {
        if let Some(mut fitted) = shrink_to_fit(&mut trimmed, pick)? {
            fitted.resize(HINT_LEN, b' ');
            return Ok(fitted);
        }
    }
    let mut minimal = serde_json::to_vec(&trimmed).map_err(io::Error::other)?;
    minimal.resize(HINT_LEN, b' ');
    Ok(minimal)
}

fn write_hint(file: &File, holder: &Holder) -> io::Result<()> {
    let buf = encode_hint(holder)?;
    file.write_all_at(&buf, 0)
}

fn read_hint(file: &File) -> Option<Holder> {
    let mut buf = vec![0; HINT_LEN];
    let n = file.read_at(&mut buf, 0).ok()?;
    serde_json::from_slice(buf[..n].trim_ascii()).ok()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// One holder at a time, across separate opens (as in two processes), whatever the case of the UDID; the others
    /// see who holds it; dropped, it is free again (even when a duplicated fd simulates an un-exec'd child)
    #[cfg(unix)]
    #[test]
    fn a_lease_has_one_holder_whatever_the_case() {
        let _tmp = dir();
        let d = _tmp.path().join("lease");
        let Claim::Got(mut a) = try_claim(&d, "00008020-00bb00bb00bb00bb", Holder::instance("ipad")).unwrap() else {
            panic!("free")
        };
        assert!(a.is_for("00008020-00BB00BB00BB00BB"));
        match try_claim(&d, "00008020-00BB00BB00BB00BB", Holder::instance("default")).unwrap() {
            Claim::Held(Some(h)) => assert_eq!(h.instance_name(), Some("ipad")),
            other => panic!("{other:?}"),
        }
        let info = ictl_device::DeviceInfo {
            udid: "x".into(),
            name: "iPad".into(),
            product_type: "iPad11,1".into(),
            product_version: "26.1".into(),
        };
        a.describe(Holder::instance("ipad").with_device(Some(&info))).unwrap();
        let h = holder(&d, "00008020-00BB00BB00BB00BB").unwrap();
        assert_eq!((h.name.as_str(), h.ios.as_str(), h.pid), ("iPad", "26.1", std::process::id()));
        drop(a);
        assert!(holder(&d, "00008020-00BB00BB00BB00BB").is_none(), "no one holds it");
        // work going on under it keeps it held after the lease itself went
        let Claim::Got(again) = try_claim(&d, "00008020-00BB00BB00BB00BB", Holder::instance("ipad")).unwrap() else {
            panic!("free")
        };
        // Simulate a forked child still holding a duplicated descriptor on the same open file description across
        // dropping both the Lease and its last Hold: explicit LOCK_UN on drop must still release immediately.
        let dup_raw = unsafe { libc::dup(again.lock.as_raw_fd()) };
        assert!(dup_raw >= 0, "dup failed: {}", io::Error::last_os_error());
        let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        let hold = again.hold();
        drop(again);
        assert!(matches!(try_claim(&d, "00008020-00BB00BB00BB00BB", Holder::probe("x")).unwrap(), Claim::Held(_)));
        drop(hold);
        let Claim::Got(_reclaimed) = try_claim(&d, "00008020-00BB00BB00BB00BB", Holder::probe("default")).unwrap()
        else {
            panic!("free after hold dropped even with duplicated fd still open")
        };
        drop(dup_fd);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "one file per device");
    }

    /// A probe says so; a long hint is cut to fit and still leaves nothing of an earlier one; a UDID that isn't one
    /// names no file
    #[test]
    fn hints_and_udids() {
        let _tmp = dir();
        let d = _tmp.path().join("lease");
        let Claim::Got(mut l) = try_claim(&d, "AAAA", Holder::instance("phone")).unwrap() else { panic!() };
        let long = ictl_device::DeviceInfo { name: "n".repeat(400), ..Default::default() };
        l.describe(Holder::instance("phone").with_device(Some(&long))).unwrap();
        assert_eq!(holder(&d, "AAAA").unwrap().name.len(), 96);
        drop(l);
        let Claim::Got(_p) = try_claim(&d, "aaaa", Holder::probe("phone")).unwrap() else {
            panic!("free after lease dropped")
        };
        assert!(holder(&d, "AAAA").unwrap().is_probe());
        for bad in ["", "../x", "a/b", "a b"] {
            assert!(try_claim(&d, bad, Holder::probe("x")).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn cjk_and_escaped_long_hints_always_roundtrip_as_valid_json() {
        let _tmp = dir();
        let d = _tmp.path().join("lease");
        let Claim::Got(mut l) = try_claim_async(&d, "BBBB", Holder::instance("phone-cjk")).await.unwrap() else {
            panic!("free")
        };
        // 96 CJK/emoji/quote chars per field serialize well past 512 bytes when combined.
        let long_cjk = ictl_device::DeviceInfo {
            udid: "BBBB".into(),
            name: "测试📱\"设备\"".repeat(32),
            product_type: "型号🔥\"Pro\"".repeat(32),
            product_version: "版本\"27.2.1\"".repeat(32),
        };
        l.describe(Holder::instance("phone-cjk").with_device(Some(&long_cjk))).unwrap();
        let h = holder(&d, "BBBB").expect("hint must remain valid JSON after trimming");
        assert_eq!(h.instance_name(), Some("phone-cjk"));
        assert_eq!(h.pid, std::process::id());
        // Second caller via try_claim_async sees Held(Some(h)) without blocking thread.
        match try_claim_async(&d, "bbbb", Holder::probe("other")).await.unwrap() {
            Claim::Held(Some(seen)) => assert_eq!(seen.instance_name(), Some("phone-cjk")),
            other => panic!("expected Held(Some), got {other:?}"),
        }
        drop(l);
    }

    #[cfg(unix)]
    #[test]
    fn holder_and_try_claim_ignore_dead_pid_hints() {
        let _tmp = dir();
        let d = _tmp.path().join("lease");
        let Claim::Got(mut lease) = try_claim(&d, "DEAD", Holder::instance("live")).unwrap() else { panic!("free") };
        assert_eq!(holder(&d, "DEAD").and_then(|h| h.instance_name().map(str::to_owned)).as_deref(), Some("live"));

        // Spawn and reap a short-lived child to obtain a guaranteed-dead PID.
        let mut child = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = child.id();
        let _ = child.wait().unwrap();
        assert!(!pid_alive(dead_pid), "reaped child PID must not probe alive");
        assert!(pid_alive(std::process::id()), "current process PID must probe alive");
        assert!(!pid_alive(0), "PID 0 must not probe alive");

        // Simulate a stale hint written by an exited process while another process holds the flock before rewriting it.
        lease.describe(Holder { by: format!("{INSTANCE}stale"), pid: dead_pid, ..Holder::default() }).unwrap();
        assert_eq!(holder(&d, "DEAD"), None, "holder() must filter out stale dead-PID hints");
        assert!(
            matches!(try_claim(&d, "DEAD", Holder::probe("other")).unwrap(), Claim::Held(None)),
            "try_claim() must still report Held but drop stale dead-PID hint"
        );
        drop(lease);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lease_tightens_permissive_dir_and_rejects_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let _tmp = dir();
        let root = _tmp.path().to_path_buf();

        // 1. Owned directory with 0o775 mode is tightened to 0o700, parent synced, and claim succeeds.
        let wide = root.join("devices");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o775)).unwrap();
        ictl_fs::take_synced_dirs();
        let Claim::Got(lease) = try_claim(&wide, "AAAA", Holder::instance("default")).unwrap() else {
            panic!("claim must succeed after tightening 0o775 dir");
        };
        assert_eq!(std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777, 0o700);
        assert!(ictl_fs::take_synced_dirs().contains(&root));
        drop(lease);

        // 2. Symlink directory is refused by try_claim, try_claim_async, and ignored by holder().
        let link_dir = root.join("devices-link");
        symlink(&wide, &link_dir).unwrap();
        assert_eq!(
            try_claim(&link_dir, "AAAA", Holder::instance("default")).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            try_claim_async(&link_dir, "AAAA", Holder::instance("default")).await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let Claim::Got(held) = try_claim(&wide, "AAAA", Holder::instance("default")).unwrap() else { panic!() };
        assert_eq!(holder(&link_dir, "AAAA"), None, "holder() must refuse symlink directory");
        drop(held);

        // 3. Symlink lock file is refused by try_claim and ignored by holder().
        let outside = root.join("outside.lock");
        let outside_lock = ictl_fs::FileLock::try_lock_exclusive(&outside).unwrap();
        write_hint(outside_lock.file(), &Holder::instance("victim")).unwrap();
        symlink(&outside, wide.join("BBBB.lock")).unwrap();
        assert!(try_claim(&wide, "BBBB", Holder::instance("default")).is_err());
        assert_eq!(holder(&wide, "BBBB"), None, "holder() must not follow symlink lock file");
        drop(outside_lock);
    }
}
