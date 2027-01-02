//! The record of the WDA launched in the background on a device, shared by every instance (docs/dev/multi-instance-
//! plan.md 4.6): `<data root>/wda-adopt/<UDID>.json`.
//!
//! A background WDA outlives the daemon that launched it, so the next one to control the device (the same instance
//! restarted or updated, or another instance taking the device over) can attach to it instead of launching it again
//! ([`crate::detached`]). The record says which process it is and whose it is:
//! - `pid`, `bundle`, `team`, and the process's `executable` as the phone lists it: the proof it is still the
//!   process that was launched (a pid alone may be another process's after the phone restarted). `loopback`: launched
//!   listening on the phone's loopback only (reached over USB); `tunnel_address`: listening on the phone's side of
//!   the tunnel it was launched through (reached over Wi-Fi). One with neither listens on every interface and is never
//!   attached to;
//! - `owner_id`: the id of the instance that wrote it (an instance name can be used again, an id isn't);
//! - `generation`: moved on with every write;
//! - `cleanup_pending`: an explicit stop couldn't end it: the next holder ends it, it isn't attached to.
//!
//! It is only written by the holder of the device's lease. A process without the lease (a `service stop` while
//! another instance has the device) only adds an intent (`<UDID>.intent-<id>-<n>.json`) naming the record's
//! generation and process as it saw them; the next holder ends the process only if the record still says the same,
//! and drops the intent either way ([`consume_intents`]).

use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub pid: u64,
    pub bundle: String,
    #[serde(default)]
    pub team: Option<String>,
    /// The process's executable as the phone listed it when it was launched or attached to
    #[serde(default)]
    pub executable: Option<String>,
    /// When the process started, as the phone says (`ictl_device::Tunnel::process_starts`): with the pid, its
    /// creation identity (a pid alone, or with the executable, may be another process's after the phone restarted).
    /// None (a record moved over from an older version's, or a start not given): no proof, never attached to
    #[serde(default)]
    pub started: Option<String>,
    #[serde(default)]
    pub loopback: bool,
    /// Launched over Wi-Fi, listening on the phone's side of the authenticated tunnel it was launched through only.
    /// Older versions don't know it (and see `loopback: false`): they don't attach to it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_address: Option<IpAddr>,
    pub owner_id: String,
    pub generation: u64,
    #[serde(default)]
    pub cleanup_pending: bool,
    /// Migrated from a pre-0.4.2 `state.json` entry that carried only a PID (no process executable/start proof):
    /// never attached to, and stopped via `Expect::Legacy` rather than `Expect::Created`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_pid_only: bool,
}

impl Record {
    /// What it listens on: the phone's loopback, or its tunnel address. None: every interface (an older version's)
    pub fn address(&self) -> Option<IpAddr> {
        if self.loopback { Some(Ipv4Addr::LOCALHOST.into()) } else { self.tunnel_address }
    }

    /// May be attached to: launched as this version does, with its creation identity known, and not to be ended.
    /// Whether it listens where it is reached now is for the caller to check ([`Self::address`])
    pub fn adoptable(&self) -> bool {
        self.address().is_some()
            && !self.cleanup_pending
            && !self.legacy_pid_only
            && self.executable.is_some()
            && self.started.is_some()
    }

    /// Whether the process `pid`, with `executable` and its `started`, is the one recorded (creation identity)
    pub fn proves(&self, pid: u64, executable: Option<&str>, started: Option<&str>) -> bool {
        pid == self.pid
            && self.executable.as_deref().is_some_and(|e| Some(e) == executable)
            && self.started.as_deref().is_some_and(|s| Some(s) == started)
    }
}

/// An instance that couldn't touch the record asks the holder to end the process
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub owner_id: String,
    /// The record's generation it saw
    pub generation: u64,
    pub pid: u64,
    pub bundle: String,
    /// The record's owner and its process's start, as it saw them: a record written again (or removed and written
    /// anew) is never taken for the one the intent was about
    #[serde(default)]
    pub record_owner: String,
    #[serde(default)]
    pub started: Option<String>,
}

fn valid(udid: &str) -> io::Result<String> {
    if !udid.is_empty() && udid.len() <= 64 && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        Ok(udid.to_ascii_uppercase())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, format!("not a device UDID: {udid:?}")))
    }
}

fn record_path(dir: &Path, udid: &str) -> io::Result<PathBuf> {
    Ok(dir.join(format!("{}.json", valid(udid)?)))
}

/// `udid`'s record; `None` when there is none. One that can't be read counts as none to attach to, but is said so
pub fn read(dir: &Path, udid: &str) -> io::Result<Option<Record>> {
    let target: PathBuf = dir.components().collect();
    let p = record_path(&target, udid)?;
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing symlink adopt directory: {}", target.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    match ictl_fs::read_no_follow(&p) {
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Writes `udid`'s record whole, with the generation after the one on disk. Only with the device's lease held
pub fn write(dir: &Path, udid: &str, mut r: Record) -> io::Result<Record> {
    let name = format!("{}.json", valid(udid)?);
    ictl_fs::ensure_private_dir(dir)?;
    // moves on from the one before, and never back below a time-based floor: a record removed and written anew
    // doesn't reuse a generation an earlier intent may name
    let floor = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    let before = read(dir, udid).ok().flatten().map_or(0, |o| o.generation);
    r.generation = (before + 1).max(floor);
    let data = serde_json::to_vec_pretty(&r).map_err(io::Error::other)?;
    ictl_fs::write_atomic_in_existing(dir, &name, &data, 0o600)?;
    Ok(r)
}

/// Atomically creates `udid`'s record only when no record file exists on disk yet (never clobbering a record
/// written by another instance or an earlier start).
///
/// Returns `Ok(Some(record))` when the file was newly created and durably synced, or `Ok(None)` when a file for
/// `udid` already existed and was left untouched.
pub fn write_if_absent(dir: &Path, udid: &str, mut r: Record) -> io::Result<Option<Record>> {
    let name = format!("{}.json", valid(udid)?);
    ictl_fs::ensure_private_dir(dir)?;
    let floor = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    r.generation = floor.max(1);
    let data = serde_json::to_vec_pretty(&r).map_err(io::Error::other)?;
    if ictl_fs::write_atomic_create_new_in_existing(dir, &name, &data, 0o600)? { Ok(Some(r)) } else { Ok(None) }
}

/// Removes `udid`'s record. Only with the device's lease held
pub fn remove(dir: &Path, udid: &str) -> io::Result<()> {
    let name = format!("{}.json", valid(udid)?);
    let target: PathBuf = dir.components().collect();
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink adopt directory: {}", target.display()),
        )),
        Ok(_) => ictl_fs::remove(&target, &name),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Every record in `dir`, by UDID (upper case); ones that can't be read are left out
pub fn all(dir: &Path) -> Vec<(String, Record)> {
    let target: PathBuf = dir.components().collect();
    if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&target) else { return Vec::new() };
    let mut out: Vec<(String, Record)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.strip_suffix(".json")?.to_owned();
            valid(&name).ok().filter(|u| *u == name)?;
            let r = serde_json::from_slice(&ictl_fs::read_no_follow(&e.path()).ok()?).ok()?;
            Some((name, r))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Adds an intent to end `udid`'s process, for whoever holds the lease next
pub fn add_intent(dir: &Path, udid: &str, i: &Intent) -> io::Result<()> {
    let u = valid(udid)?;
    ictl_fs::ensure_private_dir(dir)?;
    let id: String = i.owner_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(40).collect();
    let name = format!("{u}.intent-{id}-{}.json", uuid::Uuid::new_v4().simple());
    let data = serde_json::to_vec_pretty(i).map_err(io::Error::other)?;
    ictl_fs::write_atomic_in_existing(dir, &name, &data, 0o600)
}

/// The intents for `udid` consumed against `record`: one that still matches it (its generation and process) means
/// the process is to be ended. Then the record is marked `cleanup_pending` on disk first, and only after that are the
/// intents removed: cut short in between, the process is still ended later, never attached to again. One that
/// doesn't match was overtaken (another instance wrote the record since) and is only dropped. Returns the record as
/// it is now. Only with the device's lease held
pub fn consume_intents(dir: &Path, udid: &str, record: Option<Record>) -> io::Result<Option<Record>> {
    let Ok(u) = valid(udid) else { return Ok(record) };
    let target: PathBuf = dir.components().collect();
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing symlink adopt directory: {}", target.display()),
            ));
        }
        Ok(m) if !m.file_type().is_dir() => return Ok(record),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(record),
        Err(e) => return Err(e),
    }
    let prefix = format!("{u}.intent-");
    let entries = match std::fs::read_dir(&target) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(record),
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    let mut end = false;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) || !name.ends_with(".json") {
            continue;
        }
        if !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let intent: Intent = serde_json::from_slice(&ictl_fs::read_no_follow(&e.path())?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Some(r) = &record {
            let i = intent;
            end |= i.generation == r.generation
                && i.pid == r.pid
                && i.bundle == r.bundle
                && i.record_owner == r.owner_id
                && i.started == r.started;
        }
        found.push(e.path());
    }
    let record = match record {
        Some(r) if end && !r.cleanup_pending => Some(write(&target, udid, Record { cleanup_pending: true, ..r })?),
        r => r,
    };
    let mut removed = false;
    for p in found {
        if std::fs::remove_file(p).is_ok() {
            removed = true;
        }
    }
    if removed {
        let _ = ictl_fs::sync_dir(&target);
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u64) -> Record {
        Record {
            pid,
            bundle: "com.x.WebDriverAgentRunner.xctrunner".into(),
            team: Some("T".into()),
            executable: Some("/private/var/containers/Bundle/Application/A/WebDriverAgentRunner-Runner.app/R".into()),
            started: Some("786000000.500000".into()),
            loopback: true,
            tunnel_address: None,
            owner_id: "default".into(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: false,
        }
    }

    /// Each write moves the generation on; one to be cleaned up, or launched otherwise than this version does, isn't
    /// attached to
    #[test]
    fn a_record_moves_on_and_says_whether_to_attach() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("adopt");
        assert_eq!(read(&dir, "aa").unwrap(), None);
        let a = write(&dir, "aa", rec(10)).unwrap();
        assert!(a.generation > 0);
        let b = write(&dir, "AA", rec(11)).unwrap();
        assert!(b.generation > a.generation, "the same device in either case");
        // removed and written anew: never a generation of before
        remove(&dir, "aa").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let again = write(&dir, "aa", rec(11)).unwrap();
        assert!(again.generation > b.generation, "not reused");
        remove(&dir, "aa").unwrap();
        let b = write(&dir, "AA", rec(11)).unwrap();
        assert_eq!(read(&dir, "aa").unwrap(), Some(b.clone()));
        assert!(!Record { cleanup_pending: true, ..b.clone() }.adoptable());
        assert!(!Record { loopback: false, ..b.clone() }.adoptable());
        // launched over Wi-Fi: listening on its tunnel address only
        let wireless = Record { loopback: false, tunnel_address: Some("fd35:1::1".parse().unwrap()), ..b };
        assert!(wireless.adoptable());
        assert_eq!(wireless.address(), Some("fd35:1::1".parse().unwrap()));
        remove(&dir, "aa").unwrap();
        assert_eq!(read(&dir, "aa").unwrap(), None);
        assert!(read(&dir, "../x").is_err());
    }

    /// An intent is acted on only while the record is the one it saw: the record is marked to be cleaned up before
    /// the intent goes (cut short after, it isn't attached to again); overtaken (written again since), it is dropped
    /// without ending anything; either way it is gone afterwards
    #[test]
    fn an_intent_marks_the_record_before_it_goes_and_an_overtaken_one_is_dropped() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("adopt");
        let seen = write(&dir, "aa", rec(10)).unwrap();
        let intent = Intent {
            owner_id: "default".into(),
            generation: seen.generation,
            pid: 10,
            bundle: seen.bundle.clone(),
            record_owner: seen.owner_id.clone(),
            started: seen.started.clone(),
        };
        add_intent(&dir, "aa", &intent).unwrap();
        let after = consume_intents(&dir, "AA", Some(seen.clone())).unwrap().unwrap();
        assert!(after.cleanup_pending && !after.adoptable(), "to be ended");
        assert_eq!(read(&dir, "aa").unwrap(), Some(after.clone()), "on disk");
        assert_eq!(consume_intents(&dir, "aa", Some(after.clone())).unwrap(), Some(after), "consumed once");
        add_intent(&dir, "aa", &intent).unwrap();
        let newer = write(&dir, "aa", rec(12)).unwrap();
        let kept = consume_intents(&dir, "aa", Some(newer.clone())).unwrap().unwrap();
        assert!(!kept.cleanup_pending, "another instance took over meanwhile");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the record is left");
    }

    /// The creation identity: the same pid and executable but another start (the phone restarted) isn't the process
    /// recorded; a record without it (an older version's) is never attached to
    #[test]
    fn a_process_is_proved_by_its_start_too() {
        let r = rec(10);
        let exe = r.executable.clone();
        assert!(r.adoptable());
        assert!(r.proves(10, exe.as_deref(), Some("786000000.500000")));
        assert!(!r.proves(10, exe.as_deref(), Some("786999999.000000")), "restarted: another process");
        assert!(!r.proves(10, exe.as_deref(), None), "start not known");
        assert!(!Record { started: None, ..r.clone() }.adoptable(), "moved over: no proof");
        assert!(!Record { executable: None, ..r.clone() }.adoptable());
        assert!(!Record { legacy_pid_only: true, ..r }.adoptable());
    }

    #[test]
    fn write_if_absent_is_idempotent_and_never_overwrites_existing_record() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("adopt");
        let newer = write(&dir, "AA", rec(99)).unwrap();

        let legacy = Record {
            pid: 42,
            bundle: "com.old.wda".into(),
            team: None,
            executable: None,
            started: None,
            loopback: true,
            tunnel_address: None,
            owner_id: "default".into(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: true,
        };
        assert_eq!(write_if_absent(&dir, "aa", legacy.clone()).unwrap(), None, "existing record must not be clobbered");
        assert_eq!(read(&dir, "AA").unwrap(), Some(newer));

        let created = write_if_absent(&dir, "bb", legacy.clone()).unwrap().expect("absent device must be created");
        assert!(created.legacy_pid_only);
        assert!(created.generation > 0);
        assert_eq!(write_if_absent(&dir, "BB", legacy).unwrap(), None, "second call is a no-op");
        assert_eq!(read(&dir, "BB").unwrap(), Some(created));
    }

    /// Downgrade compatibility with `v0.4.1` (`58f63fa`): `v0.4.1`'s `adopt::Record` has no `deny_unknown_fields`, so
    /// it ignores `legacy_pid_only: true`, decodes `executable: None` / `started: None`, refuses to adopt it, and
    /// leaves the process alone on stop (`detached.rs:37`).
    #[test]
    fn migrated_legacy_record_decodes_safely_with_v0_4_1_schema() {
        /// Exact `adopt::Record` definition shipped in `v0.4.1` (`58f63fa`, `crates/ictl-daemon/src/adopt.rs:28`).
        #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
        struct V041Record {
            pid: u64,
            bundle: String,
            #[serde(default)]
            team: Option<String>,
            #[serde(default)]
            executable: Option<String>,
            #[serde(default)]
            started: Option<String>,
            #[serde(default)]
            loopback: bool,
            #[serde(default)]
            tunnel_address: Option<IpAddr>,
            owner_id: String,
            generation: u64,
            #[serde(default)]
            cleanup_pending: bool,
        }

        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("adopt");
        let migrated = Record {
            pid: 3002,
            bundle: "com.example.WebDriverAgentRunner.xctrunner".into(),
            team: Some("TEAM0000AA".into()),
            executable: None,
            started: None,
            loopback: false,
            tunnel_address: Some("fd35:a1::1".parse().unwrap()),
            owner_id: "default".into(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: true,
        };
        let written = write_if_absent(&dir, "00008020-00000000000000BB", migrated).unwrap().unwrap();
        let raw = std::fs::read_to_string(dir.join("00008020-00000000000000BB.json")).unwrap();
        assert!(raw.contains("\"legacy_pid_only\": true"), "migrated record must persist legacy_pid_only: {raw}");

        let old: V041Record = serde_json::from_str(&raw).expect("v0.4.1 Record must decode migrated JSON");
        assert_eq!(old.pid, 3002);
        assert_eq!(old.bundle, "com.example.WebDriverAgentRunner.xctrunner");
        assert_eq!(old.team.as_deref(), Some("TEAM0000AA"));
        assert_eq!(old.executable, None);
        assert_eq!(old.started, None);
        assert!(!old.loopback);
        assert_eq!(old.tunnel_address, Some("fd35:a1::1".parse().unwrap()));
        assert_eq!(old.owner_id, "default");
        assert_eq!(old.generation, written.generation);
        assert!(!old.cleanup_pending);

        // Normal (non-legacy) records omit `legacy_pid_only` on disk.
        let normal = write(&dir, "00008130-00000000000000AA", rec(55)).unwrap();
        let normal_raw = std::fs::read_to_string(dir.join("00008130-00000000000000AA.json")).unwrap();
        assert!(!normal_raw.contains("legacy_pid_only"), "normal record must omit legacy_pid_only: {normal_raw}");
        assert!(!normal.legacy_pid_only);
    }

    #[cfg(unix)]
    #[test]
    fn adopt_tightens_permissive_dir_syncs_removals_and_rejects_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let _tmp = tempfile::tempdir().unwrap();
        let root = _tmp.path().to_path_buf();

        // 1. Owned 0o775 directory is tightened to 0o700 and parent synced on write.
        let wide = root.join("wda-adopt");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o775)).unwrap();
        ictl_fs::take_synced_dirs();
        let saved = write(&wide, "AA", rec(10)).unwrap();
        assert_eq!(std::fs::symlink_metadata(&wide).unwrap().mode() & 0o777, 0o700);
        let synced = ictl_fs::take_synced_dirs();
        assert!(synced.contains(&root), "tightening must sync parent: {synced:?}");
        assert!(synced.contains(&wide), "atomic write must sync adopt dir: {synced:?}");

        // 2. remove() and consume_intents() sync the adopt directory via ictl-fs.
        let intent = Intent {
            owner_id: "default".into(),
            generation: saved.generation,
            pid: saved.pid,
            bundle: saved.bundle.clone(),
            record_owner: saved.owner_id.clone(),
            started: saved.started.clone(),
        };
        add_intent(&wide, "AA", &intent).unwrap();
        ictl_fs::take_synced_dirs();
        let after = consume_intents(&wide, "AA", Some(saved)).unwrap().unwrap();
        assert!(after.cleanup_pending);
        let synced = ictl_fs::take_synced_dirs();
        assert_eq!(
            synced.iter().filter(|d| **d == wide).count(),
            2,
            "consume_intents must sync adopt dir both after marking cleanup_pending and after removing intents: {synced:?}"
        );

        // Removing an intent without rewriting the record must still sync the adopt directory.
        add_intent(&wide, "AA", &intent).unwrap();
        ictl_fs::take_synced_dirs();
        assert_eq!(consume_intents(&wide, "AA", None).unwrap(), None);
        let synced = ictl_fs::take_synced_dirs();
        assert!(synced.contains(&wide), "consume_intents must sync adopt dir after deleting intent: {synced:?}");
        // Follow-up with no intents left performs no redundant sync.
        assert_eq!(consume_intents(&wide, "AA", None).unwrap(), None);
        assert!(ictl_fs::take_synced_dirs().is_empty());

        ictl_fs::take_synced_dirs();
        remove(&wide, "AA").unwrap();
        assert!(ictl_fs::take_synced_dirs().contains(&wide), "remove must sync adopt dir");

        // 3. Symlink directory is refused on all operations; all() returns empty.
        let link_dir = root.join("adopt-link");
        symlink(&wide, &link_dir).unwrap();
        assert_eq!(write(&link_dir, "BB", rec(20)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(write_if_absent(&link_dir, "BB", rec(20)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(add_intent(&link_dir, "BB", &intent).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(read(&link_dir, "BB").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(remove(&link_dir, "BB").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(consume_intents(&link_dir, "BB", None).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(all(&link_dir).is_empty());

        // 4. Symlink record and symlink intent inside a valid directory are not followed.
        let outside = root.join("outside.json");
        let rec_cc = write(&wide, "CC", rec(30)).unwrap();
        std::fs::copy(wide.join("CC.json"), &outside).unwrap();
        symlink(&outside, wide.join("DD.json")).unwrap();
        assert!(read(&wide, "DD").is_err(), "read() must not follow symlink record");
        assert_eq!(all(&wide), vec![("CC".into(), rec_cc.clone())], "all() must ignore symlink record");

        let outside_intent = root.join("outside-intent.json");
        let cc_intent = Intent {
            owner_id: "default".into(),
            generation: rec_cc.generation,
            pid: rec_cc.pid,
            bundle: rec_cc.bundle.clone(),
            record_owner: rec_cc.owner_id.clone(),
            started: rec_cc.started.clone(),
        };
        std::fs::write(&outside_intent, serde_json::to_vec(&cc_intent).unwrap()).unwrap();
        symlink(&outside_intent, wide.join("CC.intent-evil-1.json")).unwrap();
        let unchanged = consume_intents(&wide, "CC", Some(rec_cc.clone())).unwrap().unwrap();
        assert!(!unchanged.cleanup_pending, "symlink intent must not be followed");
    }

    #[test]
    fn an_unreadable_intent_is_not_deleted_or_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("adopt");
        write(&dir, "aa", rec(10)).unwrap();
        let path = dir.join("AA.intent-stop-1.json");
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(
            consume_intents(&dir, "AA", read(&dir, "AA").unwrap()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(path.exists(), "failed intent must remain available for retry");
    }
}
