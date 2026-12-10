//! Where auto-unlock is recorded as disabled after a failure: one record per device, so a wrong passcode on one
//! device leaves the others alone (docs/dev/multi-instance-plan.md 4.3).
//!
//! Every change goes through [`DisableStore`] under one file lock (`.lock` in [`DisableStore::dir`]), and is made so
//! that a crash or a power cut at any point leaves auto-unlock disabled for more devices, never fewer: an interrupted
//! write or removal must not let a wrong passcode be entered a second time (#25).
//!
//! The files, all in [`DisableStore::dir`] except the shadow:
//! - `<UDID>`: this device is disabled. The text says when and why.
//! - `LEGACY`: a record from a version that kept one flag for all devices. Nobody knows which device failed, so every
//!   device counts as disabled while it exists, except one released from it by `unlock-reset`
//!   (`<UDID>.legacy-released`). It goes once every device that could be unlocked automatically is released
//!   ([`DisableStore::retire_legacy`]): kept for good, it would disable every device connected later and keep the
//!   shadow, with nothing the user could do about it.
//! - The shadow, `logs/UNLOCK-DISABLED`: the single flag older versions read. It exists whenever any record above
//!   does, so a downgraded daemon keeps every device disabled rather than entering a passcode again. This version
//!   writes `ictl-shadow v2 <UDID>` on its first line; a shadow without that line was written by an older version.
//!
//! Every change first brings the files into line ([`DisableStore::migrate`]) under the lock, and fails if that can't
//! be done: an older version's flag is never written over or removed before it is kept as `LEGACY`. Until the files
//! are in line every device counts as disabled ([`DeviceFlag::is_disabled`]), so a migration that failed at start-up
//! (a read-only directory, a full disk) keeps auto-unlock off instead of trusting half of what is there.
//!
//! Files and directories are written as [`ictl_fs`] describes: each change is on disk, names included, before
//! the next step.

use std::io;
use std::path::{Path, PathBuf};

use ictl_fs::remove;

const LEGACY: &str = "LEGACY";
const RELEASED: &str = ".legacy-released";
const LOCK: &str = ".lock";
const SHADOW_MARK: &str = "ictl-shadow v2";

/// What [`DisableStore::migrate`] found and did
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Migration {
    /// Nothing to do
    None,
    /// An older version's flag: every device is disabled until reset one by one
    Legacy,
    /// A shadow left alone by a cut-short write or removal: the device it names stays disabled
    Orphan(Option<String>),
    /// Records without their shadow (removed by hand, or by an older version's `unlock-reset`): written again
    Shadow,
}

/// What [`DisableStore::reset`] cleared
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    /// The device wasn't disabled
    WasEnabled,
    /// Its own record was removed and, if it was disabled by an older version's flag, it was released from that
    Cleared,
}

/// The records of one installation. Cheap to clone
#[derive(Debug, Clone)]
pub struct DisableStore {
    dir: PathBuf,
    shadow: PathBuf,
}

/// One device's record in a [`DisableStore`]
#[derive(Debug, Clone)]
pub struct DeviceFlag {
    store: DisableStore,
    name: String,
}

impl DisableStore {
    /// `dir` holds the records, `shadow` is the older versions' single flag
    pub fn new(dir: impl Into<PathBuf>, shadow: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), shadow: shadow.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The record of the device `udid`
    pub fn device(&self, udid: &str) -> DeviceFlag {
        DeviceFlag { store: self.clone(), name: file_name(udid) }
    }

    /// Whether an older version's flag still disables devices that weren't released from it
    pub fn legacy(&self) -> bool {
        present(&self.dir.join(LEGACY))
    }

    /// Whether the files are in line, so that a device without a record of its own may be trusted to be enabled: no
    /// shadow at all, or this version's shadow with a record or `LEGACY` behind it, everything readable. An older
    /// version's shadow not migrated yet, or a shadow left alone by a cut-short change, is not
    pub fn settled(&self) -> bool {
        let text = match std::fs::read_to_string(&self.shadow) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        if !text.lines().next().unwrap_or_default().starts_with(SHADOW_MARK) {
            return false;
        }
        match (self.records(), self.dir.join(LEGACY).try_exists()) {
            (Ok(r), Ok(legacy)) => !r.is_empty() || legacy,
            _ => false,
        }
    }

    /// Brings what an older version or an interrupted change left into line. Run at start-up, before any device is
    /// unlocked; every change runs it too, and fails if it fails
    pub fn migrate(&self) -> io::Result<Migration> {
        let _lock = self.lock()?;
        self.migrate_locked()
    }

    /// [`Self::migrate`] with the lock held
    fn migrate_locked(&self) -> io::Result<Migration> {
        let records = self.records()?;
        let legacy = self.dir.join(LEGACY).try_exists()?;
        let shadow = match std::fs::read_to_string(&self.shadow) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // unreadable but there: an older version's or not, it disables; treat it as theirs
            Err(_) => Some(String::new()),
        };
        let Some(text) = shadow else {
            if records.is_empty() && !legacy {
                return Ok(Migration::None);
            }
            self.write_shadow(records.first().map(String::as_str), "restored: records without the shadow")?;
            return Ok(Migration::Shadow);
        };
        let first = text.lines().next().unwrap_or_default();
        let Some(rest) = first.strip_prefix(SHADOW_MARK) else {
            // an older version's flag (never migrated, or written again after a downgrade): which device failed is
            // unknown, so all of them are disabled again, and earlier releases from a previous LEGACY don't count.
            // The flag itself is replaced last, once LEGACY and the releases are dealt with: cut short before that,
            // it is still an older version's flag and the next try starts over
            write(&self.dir, LEGACY, &format!("{} {}\n", now(), text.trim()))?;
            for r in self.released()? {
                remove(&self.dir, &r)?;
            }
            self.write_shadow(None, "an older version's flag, now LEGACY")?;
            return Ok(Migration::Legacy);
        };
        if !records.is_empty() || legacy {
            return Ok(Migration::None);
        }
        // a shadow with nothing behind it: cut short between its two steps. Which one isn't known, so the device it
        // names stays disabled (or all of them, if it names none)
        let udid = rest.trim();
        if udid.is_empty() {
            write(&self.dir, LEGACY, &format!("{} orphaned shadow without a device\n", now()))?;
            Ok(Migration::Orphan(None))
        } else {
            let name = file_name(udid);
            write(&self.dir, &name, &format!("{} orphaned shadow: an interrupted change\n", now()))?;
            Ok(Migration::Orphan(Some(name)))
        }
    }

    /// Re-enables auto-unlock for `udid`. The caller makes sure nothing is entering its passcode now
    pub fn reset(&self, udid: &str) -> io::Result<Reset> {
        let flag = self.device(udid);
        let _lock = self.lock()?;
        self.migrate_locked()?;
        let was = flag.is_disabled();
        remove(&self.dir, &flag.name)?;
        if self.dir.join(LEGACY).try_exists()? {
            write(&self.dir, &format!("{}{RELEASED}", flag.name), &format!("{}\n", now()))?;
        }
        self.drop_shadow_if_unused()?;
        Ok(if was { Reset::Cleared } else { Reset::WasEnabled })
    }

    /// Removes `LEGACY` (and the releases from it, and the shadow if no record is left) once every one of `devices`
    /// was released from it: the caller passes every device auto-unlock could be used for (those with a saved
    /// passcode), and doesn't call it while there is a passcode whose device isn't known. A device without a passcode
    /// isn't unlocked automatically anyway, and saving one later is the user's own decision. A device's own record is
    /// left as it is. `Ok(true)`: removed; `Ok(false)`: there was none, or a device isn't released yet
    pub fn retire_legacy(&self, devices: &[String]) -> io::Result<bool> {
        let _lock = self.lock()?;
        self.migrate_locked()?;
        if !self.dir.join(LEGACY).try_exists()? {
            return Ok(false);
        }
        for d in devices {
            if !self.dir.join(format!("{}{RELEASED}", file_name(d))).try_exists()? {
                return Ok(false);
            }
        }
        // LEGACY first: cut short after it, the releases left behind mean nothing (a new LEGACY clears them)
        remove(&self.dir, LEGACY)?;
        for r in self.released()? {
            remove(&self.dir, &r)?;
        }
        self.drop_shadow_if_unused()?;
        Ok(true)
    }

    fn lock(&self) -> io::Result<ictl_fs::FileLock> {
        ictl_fs::create_dir_all(&self.dir)?;
        // short sections only (a few small writes), so waiting for it is fine
        ictl_fs::FileLock::lock_exclusive(&self.dir.join(LOCK))
    }

    /// The devices with a record of their own (file names)
    fn records(&self) -> io::Result<Vec<String>> {
        Ok(self.names()?.into_iter().filter(|n| is_device_name(n)).collect())
    }

    fn released(&self) -> io::Result<Vec<String>> {
        Ok(self.names()?.into_iter().filter(|n| n.ends_with(RELEASED)).collect())
    }

    /// Every name in [`Self::dir`]. An entry that can't be read is an error, never left out: a listing cut short
    /// would look like a device without a record
    fn names(&self) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut v = Vec::new();
        for e in entries {
            // not UTF-8: no name this module writes
            if let Ok(n) = e?.file_name().into_string() {
                v.push(n);
            }
        }
        v.sort();
        Ok(v)
    }

    fn write_shadow(&self, udid: Option<&str>, why: &str) -> io::Result<()> {
        let (dir, name) = self.shadow_parts();
        let head = match udid {
            Some(u) => format!("{SHADOW_MARK} {u}"),
            None => SHADOW_MARK.to_owned(),
        };
        write(dir, name, &format!("{head}\n{} {why}\n", now()))
    }

    /// The shadow goes only once no record is left: until then an older version must still see it
    fn drop_shadow_if_unused(&self) -> io::Result<()> {
        if self.records()?.is_empty() && !self.dir.join(LEGACY).try_exists()? {
            let (dir, name) = self.shadow_parts();
            remove(dir, name)?;
        }
        Ok(())
    }

    fn shadow_parts(&self) -> (&Path, &str) {
        let dir = match self.shadow.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        (dir, self.shadow.file_name().and_then(|n| n.to_str()).unwrap_or("UNLOCK-DISABLED"))
    }
}

impl DeviceFlag {
    /// Whether auto-unlock is disabled for this device: by its own record, by an older version's flag it wasn't
    /// released from, or because the files aren't in line ([`DisableStore::settled`]). Whatever can't be read counts
    /// as disabled
    pub fn is_disabled(&self) -> bool {
        let dir = &self.store.dir;
        if present(&dir.join(&self.name)) {
            return true;
        }
        if present(&dir.join(LEGACY)) && !matches!(dir.join(format!("{}{RELEASED}", self.name)).try_exists(), Ok(true))
        {
            return true;
        }
        !self.store.settled()
    }

    /// Records this device as disabled: the shadow first, then its own record, both on disk before this returns.
    /// Only after that may a digit that could complete the passcode be entered. Fails, writing nothing, if the
    /// files can't be brought into line first
    pub(crate) fn disable(&self, why: &str) -> io::Result<()> {
        let _lock = self.store.lock()?;
        self.store.migrate_locked()?;
        self.store.write_shadow(Some(&self.name), why)?;
        write(&self.store.dir, &self.name, &format!("{} {why}\n", now()))
    }

    /// Removes this device's record once the passcode was confirmed to have unlocked the phone, or confirmed not to
    /// have been submitted. Its own record goes first, the shadow last. An error may come after the record is gone
    /// (syncing, the shadow): the device may then be enabled already, and the shadow left keeps it disabled for an
    /// older version only
    pub(crate) fn clear(&self) -> io::Result<()> {
        let _lock = self.store.lock()?;
        self.store.migrate_locked()?;
        remove(&self.store.dir, &self.name)?;
        self.store.drop_shadow_if_unused()
    }
}

/// Exists, or can't be told: either way it disables
fn present(p: &Path) -> bool {
    !matches!(p.try_exists(), Ok(false))
}

/// A UDID as a record's name: letters, digits and dashes only, upper case (usbmuxd reports them either way)
fn file_name(udid: &str) -> String {
    let name: String = udid
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_uppercase() } else { '_' })
        .collect();
    if name.is_empty() || name == LEGACY { format!("_{name}") } else { name }
}

fn is_device_name(n: &str) -> bool {
    n != LEGACY && !n.starts_with('.') && !n.contains('.')
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// `name` in `dir` replaced by `text`, private, on disk (file and name) when it returns
fn write(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    ictl_fs::write_atomic(dir, name, text.as_bytes(), 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (DisableStore, PathBuf) {
        let root = std::env::temp_dir().join(format!("ictl-disable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("logs")).unwrap();
        (DisableStore::new(root.join("secrets/unlock-disabled"), root.join("logs/UNLOCK-DISABLED")), root)
    }

    const A: &str = "00008130-00AA00AA00AA00AA";
    const B: &str = "00008020-00BB00BB00BB00BB";

    /// A failure on one device disables that one only; the shadow stays until the last record goes
    #[test]
    fn one_device_failing_leaves_the_others_alone() {
        let (s, root) = store();
        let (a, b) = (s.device(A), s.device(B));
        a.disable("wrong").unwrap();
        assert!(a.is_disabled() && !b.is_disabled());
        assert!(s.shadow.is_file(), "an older version still sees it");
        b.disable("wrong").unwrap();
        assert_eq!(s.reset(A).unwrap(), Reset::Cleared);
        assert!(!a.is_disabled() && b.is_disabled());
        assert!(s.shadow.is_file(), "B is still disabled");
        b.clear().unwrap();
        assert!(!s.shadow.exists(), "nothing left");
        assert_eq!(s.reset(A).unwrap(), Reset::WasEnabled);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The same device in either case is one record
    #[test]
    fn a_udid_is_one_record_in_any_case() {
        let (s, root) = store();
        s.device(&A.to_lowercase()).disable("wrong").unwrap();
        assert!(s.device(A).is_disabled());
        s.reset(A).unwrap();
        assert!(!s.device(&A.to_lowercase()).is_disabled());
        assert_eq!(file_name("../LEGACY"), "___LEGACY", "never a path or the legacy record");
        assert_eq!(file_name("LEGACY"), "_LEGACY");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An older version's single flag disables every device until each is reset; written again after a downgrade,
    /// it disables them all again
    #[test]
    fn an_older_versions_flag_disables_every_device_until_reset_one_by_one() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 still locked after entering the whole passcode\n").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.legacy() && s.device(A).is_disabled() && s.device(B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None, "once");
        assert_eq!(s.reset(A).unwrap(), Reset::Cleared);
        assert!(!s.device(A).is_disabled() && s.device(B).is_disabled());
        assert!(s.shadow.is_file(), "B was never released");
        // downgraded: the older version writes its flag again over the shadow
        std::fs::write(&s.shadow, "1700000100 entering the passcode\n").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.device(A).is_disabled(), "the earlier release doesn't count any more");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Cut short between the shadow and the record (or after the record went, before the shadow did): the device
    /// the shadow names stays disabled
    #[test]
    fn a_shadow_left_alone_keeps_its_device_disabled() {
        let (s, root) = store();
        s.write_shadow(Some(&file_name(A)), "entering").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(A))));
        assert!(s.device(A).is_disabled() && !s.device(B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        std::fs::remove_dir_all(&root).unwrap();

        let (s, root) = store();
        s.write_shadow(None, "?").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(None));
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled(), "no device named: all of them");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Records whose shadow is gone get it back, so a downgrade still sees them
    #[test]
    fn records_without_their_shadow_get_it_back() {
        let (s, root) = store();
        s.device(A).disable("wrong").unwrap();
        std::fs::remove_file(&s.shadow).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Shadow);
        assert!(s.shadow.is_file() && s.device(A).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Every state a crash can leave between the steps of a change disables at least what was disabled before it
    /// and, for a write, the device being written: never fewer
    #[test]
    fn a_change_cut_short_anywhere_disables_more_never_fewer() {
        // disable(A): shadow, then A's record. Cut after the shadow: the next start keeps A disabled
        let (s, root) = store();
        s.write_shadow(Some(&file_name(A)), "entering").unwrap();
        s.migrate().unwrap();
        assert!(s.device(A).is_disabled());
        std::fs::remove_dir_all(&root).unwrap();

        // clear(A) with B disabled too: A's record goes, then the shadow would; cut in between
        let (s, root) = store();
        s.device(A).disable("x").unwrap();
        s.device(B).disable("x").unwrap();
        remove(&s.dir, &file_name(A)).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(s.device(B).is_disabled() && s.shadow.is_file());
        std::fs::remove_dir_all(&root).unwrap();

        // the last record removed, the shadow not yet: an orphan, so A stays disabled (more, not fewer)
        let (s, root) = store();
        s.device(A).disable("x").unwrap();
        remove(&s.dir, &file_name(A)).unwrap();
        assert!(matches!(s.migrate().unwrap(), Migration::Orphan(_)));
        assert!(s.device(A).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Records that can't be read disable
    #[test]
    fn unreadable_records_disable() {
        use std::os::unix::fs::PermissionsExt;
        let (s, root) = store();
        s.device(B).disable("x").unwrap();
        std::fs::set_permissions(&s.dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root can read anything: the check only means something for a regular user
        let unreadable = std::fs::read_dir(&s.dir).is_err();
        let disabled = s.device(A).is_disabled();
        std::fs::set_permissions(&s.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        if unreadable {
            assert!(disabled);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// LEGACY goes once every device given is released: then a device connected later isn't disabled, and the shadow
    /// goes unless a device's own record is left
    #[test]
    fn legacy_is_retired_once_every_device_with_a_passcode_is_released() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        let both = [A.to_lowercase(), B.to_owned()];
        assert!(!s.retire_legacy(&both).unwrap(), "neither released");
        s.reset(A).unwrap();
        assert!(!s.retire_legacy(&both).unwrap(), "B isn't");
        assert!(s.device(B).is_disabled() && s.device("NEW-DEVICE").is_disabled());
        s.reset(B).unwrap();
        assert!(s.retire_legacy(&both).unwrap());
        assert!(!s.legacy() && !s.shadow.exists());
        assert!(!s.device(A).is_disabled() && !s.device(B).is_disabled() && !s.device("NEW-DEVICE").is_disabled());
        assert!(!s.retire_legacy(&both).unwrap(), "nothing left to retire");
        let left: Vec<_> = std::fs::read_dir(&s.dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "only the lock: {left:?}");
        std::fs::remove_dir_all(&root).unwrap();

        // a device's own record stays, and so does the shadow for it
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        s.reset(A).unwrap();
        s.device(B).disable("wrong").unwrap();
        assert!(s.retire_legacy(&[A.to_owned()]).unwrap());
        assert!(!s.device(A).is_disabled() && s.device(B).is_disabled() && s.shadow.is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An older version's flag that can't be kept as LEGACY (here: something in the way of its name) stays as it
    /// is, every device stays disabled, and no change gets through until the migration does
    #[test]
    fn a_migration_that_cannot_finish_keeps_every_device_disabled() {
        let (s, root) = store();
        let old = "1700000000 still locked after entering the whole passcode\n";
        std::fs::write(&s.shadow, old).unwrap();
        std::fs::create_dir_all(s.dir.join("LEGACY/in-the-way")).unwrap();
        assert!(s.migrate().is_err());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        assert!(s.device(A).disable("wrong").is_err(), "not before the old flag is kept");
        assert!(s.reset(A).is_err(), "nor reset");
        assert_eq!(std::fs::read_to_string(&s.shadow).unwrap(), old, "the old flag untouched");
        std::fs::remove_dir_all(s.dir.join("LEGACY")).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The same when the releases from an earlier LEGACY can't be cleared (an older version wrote its flag again
    /// after a downgrade): the old flag stays, and the release doesn't let the device through
    #[test]
    fn releases_that_cannot_be_cleared_keep_the_old_flag() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        s.reset(A).unwrap();
        assert!(!s.device(A).is_disabled());
        // downgraded, failed again; and A's release can't be removed (a directory with something in it)
        let old = "1700000100 entering the passcode\n";
        std::fs::write(&s.shadow, old).unwrap();
        let released = s.dir.join(format!("{}{RELEASED}", file_name(A)));
        std::fs::remove_file(&released).unwrap();
        std::fs::create_dir_all(released.join("in-the-way")).unwrap();
        assert!(s.migrate().is_err());
        assert!(s.device(A).is_disabled(), "the old flag, not the release, decides");
        assert_eq!(std::fs::read_to_string(&s.shadow).unwrap(), old);
        std::fs::remove_dir_all(&released).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.device(A).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Before a start-up migration has run, a shadow left alone by a cut-short change disables every device
    #[test]
    fn a_shadow_left_alone_disables_every_device_until_migrated() {
        let (s, root) = store();
        s.write_shadow(Some(&file_name(A)), "entering").unwrap();
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        s.migrate().unwrap();
        assert!(s.device(A).is_disabled() && !s.device(B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Made from nothing, the records' directory and the directory above it are kept by syncing their parents before
    /// the first record is written; the shadow is on disk before the record
    #[test]
    fn the_first_record_keeps_the_directories_it_made() {
        let (s, root) = store();
        ictl_fs::take_synced_dirs();
        s.device(A).disable("wrong").unwrap();
        let synced = ictl_fs::take_synced_dirs();
        let at = |p: &Path| {
            synced.iter().position(|q| q == p).unwrap_or_else(|| panic!("{} not synced: {synced:?}", p.display()))
        };
        assert!(at(&root) < at(&root.join("secrets")), "secrets/ named in the root first");
        assert!(at(&root.join("secrets")) < at(&s.dir), "then unlock-disabled/ in secrets/");
        let shadow = synced.iter().rposition(|q| q == &root.join("logs")).unwrap();
        let record = synced.iter().rposition(|q| q == &s.dir).unwrap();
        assert!(shadow < record, "the shadow before the record");
        std::fs::remove_dir_all(root).unwrap();
    }

    const FIXTURE_A: &str = "00008130-00000000000000AA";
    const FIXTURE_B: &str = "00008020-00000000000000BB";
    const FIXTURE_V0_3_2: &str = include_str!("../testdata/unlock_disabled_v0_3_2.txt");
    const FIXTURE_V2_DEVICE: &str = include_str!("../testdata/unlock_disabled_shadow_v2_device.txt");
    const FIXTURE_V2_LEGACY: &str = include_str!("../testdata/unlock_disabled_shadow_v2_legacy.txt");

    /// Commit 1 baseline: proves untouched pre-D26 `main` reads and migrates all three captured
    /// historical `UNLOCK-DISABLED` fixtures (`v0.3.2` global flag, `v0.3.8` device shadow, and
    /// `v0.3.8` legacy shadow).
    #[test]
    fn legacy_unlock_disabled_fixtures_match_pre_d26_main_behavior() {
        // 1. v0.3.2 single global flag (no `ictl-shadow v2` header) -> LEGACY
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();
        assert!(!s.settled(), "unmigrated v0.3.2 flag must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.legacy() && s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        std::fs::remove_dir_all(&root).unwrap();

        // 2a. v0.3.8 device shadow without any record -> Orphan(Some(FIXTURE_A))
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert!(!s.settled(), "orphaned v2 device shadow must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(FIXTURE_A))));
        assert!(s.settled() && s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(&root).unwrap();

        // 2b. v0.3.8 device shadow with device A already recorded -> settled & Migration::None
        let (s, root) = store();
        s.device(FIXTURE_A).disable("already recorded").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert!(s.settled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(&root).unwrap();

        // 3a. v0.3.8 no-device shadow without LEGACY or records -> Orphan(None)
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V2_LEGACY).unwrap();
        assert!(!s.settled(), "orphaned v2 legacy shadow must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(None));
        assert!(s.settled() && s.legacy());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(&root).unwrap();

        // 3b. v0.3.8 no-device shadow with LEGACY present -> settled & Migration::None
        let (s, root) = store();
        write(&s.dir, LEGACY, "1700000000 existing legacy\n").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_LEGACY).unwrap();
        assert!(s.settled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(s.legacy() && s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }
}
