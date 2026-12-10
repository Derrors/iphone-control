//! Where auto-unlock is recorded as disabled after a failure: one record per device, so a wrong passcode on one
//! device leaves the others alone (docs/dev/multi-instance-plan.md 4.3).
//!
//! Every change goes through [`DisableStore`] under one file lock (`.lock` in [`DisableStore::dir`]), and is made so
//! that a crash or a power cut at any point leaves auto-unlock disabled for more devices, never fewer: an interrupted
//! write or removal must not let a wrong passcode be entered a second time (#25).
//!
//! The files in [`DisableStore::dir`]:
//! - `<UDID>`: this device is disabled. The text says when and why.
//! - `LEGACY`: a record from a version that kept one flag for all devices. Nobody knows which device failed, so every
//!   device counts as disabled while it exists, except one released from it by `unlock-reset`
//!   (`<UDID>.legacy-released`). It goes once every device that could be unlocked automatically is released
//!   ([`DisableStore::retire_legacy`]): kept for good, it would disable every device connected later with nothing the
//!   user could do about it.
//!
//! Legacy one-time migration input (no longer written or maintained):
//! - `logs/UNLOCK-DISABLED`: the single flag older versions (0.3.2 and earlier) wrote, and the `ictl-shadow v2` shadow
//!   0.3.3–0.4.1 maintained for downgrades. When present on disk after an upgrade, [`DisableStore::migrate`] converts
//!   an unmarked pre-0.3.3 flag into `LEGACY` (clearing any prior `.legacy-released` files) before removing it, and
//!   ensures any `ictl-shadow v2` shadow is backed by durable state in [`DisableStore::dir`] before removing it.
//!
//! Every change first runs [`DisableStore::migrate`] under the lock, and fails if that can't be done: an older
//! version's flag is never removed before it is durably kept as `LEGACY`. Until any leftover shadow is covered or
//! removed, every device counts as disabled ([`DeviceFlag::is_disabled`]), so a migration that failed at start-up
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
    /// Nothing to do (or an already-covered `v2` shadow was cleaned up)
    None,
    /// An older version's flag: every device is disabled until reset one by one
    Legacy,
    /// A `v2` shadow left without matching durable state by a cut-short write or removal: the device it names stays
    /// disabled
    Orphan(Option<String>),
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

    /// Whether the files are in line, so that a device without a record of its own may be trusted to be enabled:
    /// 1. Shadow `NotFound` → `true` (normal steady state; shadow files are no longer written).
    /// 2. Shadow unreadable or without `ictl-shadow v2` → `false` (unmigrated pre-0.3.3 global flag; fail-closed).
    /// 3. Shadow `ictl-shadow v2 <X>` → `true` iff `X` is already covered in [`Self::dir`] (`device_covered`:
    ///    its own record exists, or `LEGACY` exists and `<X>.legacy-released` does not); `false` otherwise or on I/O
    ///    error.
    /// 4. Shadow `ictl-shadow v2` (no device) → `true` iff `LEGACY` exists or `records` is non-empty; `false`
    ///    otherwise or on I/O error.
    pub fn settled(&self) -> bool {
        let text = match std::fs::read_to_string(&self.shadow) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        let Some(udid) = parse_shadow_v2(&text) else {
            return false;
        };
        self.shadow_v2_covered(udid).unwrap_or(false)
    }

    /// Brings what an older version or an interrupted change left into line. Run at start-up, before any device is
    /// unlocked; every change runs it too, and fails if it fails
    pub fn migrate(&self) -> io::Result<Migration> {
        let _lock = self.lock()?;
        self.migrate_locked()
    }

    /// [`Self::migrate`] with the lock held
    fn migrate_locked(&self) -> io::Result<Migration> {
        let text = match std::fs::read_to_string(&self.shadow) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Migration::None),
            // unreadable but present: treat as an older version's flag (fail-closed)
            Err(_) => String::new(),
        };
        let Some(udid) = parse_shadow_v2(&text) else {
            // Pre-0.3.3 single global flag (never migrated, or unreadable): which device failed is unknown, so every
            // device is disabled via `LEGACY` and earlier releases are cleared. The old flag is removed last so any
            // crash or I/O error before that leaves it untouched and keeps every device disabled until a retry
            // finishes cleanly.
            write(&self.dir, LEGACY, &format!("{} {}\n", now(), text.trim()))?;
            for r in self.released()? {
                remove(&self.dir, &r)?;
            }
            self.remove_shadow()?;
            return Ok(Migration::Legacy);
        };
        if self.shadow_v2_covered(udid)? {
            self.remove_shadow()?;
            return Ok(Migration::None);
        }
        // A `v2` shadow not covered by durable state in `self.dir`: cut short between writing the shadow and writing
        // its record (or removing the record and removing the shadow). Persist the durable record first, then remove
        // the shadow so a crash or read-only `logs/` between the two leaves the record on disk and covered.
        if udid.is_empty() {
            write(&self.dir, LEGACY, &format!("{} orphaned shadow without a device\n", now()))?;
            self.remove_shadow()?;
            Ok(Migration::Orphan(None))
        } else {
            let name = file_name(udid);
            write(&self.dir, &name, &format!("{} orphaned shadow: an interrupted change\n", now()))?;
            self.remove_shadow()?;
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
        Ok(if was { Reset::Cleared } else { Reset::WasEnabled })
    }

    /// Removes `LEGACY` (and the releases from it) once every one of `devices` was released from it: the caller passes
    /// every device auto-unlock could be used for (those with a saved passcode), and doesn't call it while there is a
    /// passcode whose device isn't known. A device without a passcode isn't unlocked automatically anyway, and saving
    /// one later is the user's own decision. A device's own record is left as it is. `Ok(true)`: removed; `Ok(false)`:
    /// there was none, or a device isn't released yet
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
        Ok(true)
    }

    /// Whether `name` is already recorded as disabled in [`Self::dir`]: either by its own record `<name>`, or by an
    /// active `LEGACY` record that `<name>` has not been released from (`<name>.legacy-released` absent).
    ///
    /// Shared by [`DeviceFlag::is_disabled`] (which fails closed as `true` on I/O error), [`Self::settled`] (which
    /// fails closed as `false` on I/O error), and [`Self::migrate_locked`] (which propagates I/O errors before
    /// modifying any file).
    fn device_covered(&self, name: &str) -> io::Result<bool> {
        if self.dir.join(name).try_exists()? {
            return Ok(true);
        }
        if !self.dir.join(LEGACY).try_exists()? {
            return Ok(false);
        }
        Ok(!self.dir.join(format!("{name}{RELEASED}")).try_exists()?)
    }

    /// Whether a `v2` shadow (trimmed `udid`, empty for a no-device shadow) is already backed by durable state in
    /// [`Self::dir`].
    ///
    /// - With a device `<X>`: covered iff `X` is currently disabled in `dir` ([`Self::device_covered`]), so a crash
    ///   after writing `ictl-shadow v2 <X>` never drops `<X>`'s disabled state even when another device has a record
    ///   or `LEGACY` exists alongside `<X>.legacy-released`.
    /// - Without a device (`ictl-shadow v2`): covered iff `LEGACY` exists or `records` is non-empty. During migration
    ///   `LEGACY` was always written before a no-device `v2` shadow; if `LEGACY` was later retired while another
    ///   device's record remained, that no-device shadow staying behind is legitimate and must not re-create `LEGACY`
    ///   (which would disable every device again).
    fn shadow_v2_covered(&self, udid: &str) -> io::Result<bool> {
        if udid.is_empty() {
            Ok(self.dir.join(LEGACY).try_exists()? || !self.records()?.is_empty())
        } else {
            self.device_covered(&file_name(udid))
        }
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

    fn remove_shadow(&self) -> io::Result<()> {
        let (dir, name) = self.shadow_parts();
        remove(dir, name)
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
        self.store.device_covered(&self.name).unwrap_or(true) || !self.store.settled()
    }

    /// Records this device as disabled on disk before returning. Only after that may a digit that could complete the
    /// passcode be entered. Fails, writing nothing, if a leftover legacy shadow can't be migrated first.
    pub(crate) fn disable(&self, why: &str) -> io::Result<()> {
        let _lock = self.store.lock()?;
        self.store.migrate_locked()?;
        write(&self.store.dir, &self.name, &format!("{} {why}\n", now()))
    }

    /// Removes this device's record once the passcode was confirmed to have unlocked the phone, or confirmed not to
    /// have been submitted.
    pub(crate) fn clear(&self) -> io::Result<()> {
        let _lock = self.store.lock()?;
        self.store.migrate_locked()?;
        remove(&self.store.dir, &self.name)
    }
}

/// Parses a `v2` shadow's first line (`ictl-shadow v2` or `ictl-shadow v2 <UDID>`), returning the trimmed UDID (empty
/// when no device was named), or `None` for a pre-0.3.3 flag without the `v2` mark.
fn parse_shadow_v2(text: &str) -> Option<&str> {
    let first = text.lines().next().unwrap_or_default();
    let rest = first.strip_prefix(SHADOW_MARK)?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim())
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

    /// Simulates a `v2` shadow file left on disk by an older 0.3.3–0.4.1 daemon prior to upgrading.
    fn seed_v2_shadow(s: &DisableStore, udid: Option<&str>, why: &str) {
        let head = match udid {
            Some(u) => format!("{SHADOW_MARK} {u}"),
            None => SHADOW_MARK.to_owned(),
        };
        std::fs::write(&s.shadow, format!("{head}\n1700000000 {why}\n")).unwrap();
    }

    /// A failure on one device disables that one only; no legacy shadow file is written
    #[test]
    fn one_device_failing_leaves_the_others_alone() {
        let (s, root) = store();
        let (a, b) = (s.device(A), s.device(B));
        a.disable("wrong").unwrap();
        assert!(a.is_disabled() && !b.is_disabled());
        assert!(!s.shadow.exists(), "shadow file is no longer written");
        b.disable("wrong").unwrap();
        assert_eq!(s.reset(A).unwrap(), Reset::Cleared);
        assert!(!a.is_disabled() && b.is_disabled());
        assert!(!s.shadow.exists());
        b.clear().unwrap();
        assert!(!s.shadow.exists() && !b.is_disabled());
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

    /// An older version's single flag is migrated into `LEGACY` and removed; every device stays disabled until reset
    /// one by one, and a newly appearing pre-v2 flag clears prior releases and disables all devices again
    #[test]
    fn an_older_versions_flag_disables_every_device_until_reset_one_by_one() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 still locked after entering the whole passcode\n").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.legacy() && !s.shadow.exists());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None, "once");
        assert_eq!(s.reset(A).unwrap(), Reset::Cleared);
        assert!(!s.device(A).is_disabled() && s.device(B).is_disabled());
        assert!(!s.shadow.exists());
        // If an older pre-v2 flag appears again (e.g. restored backup), earlier releases no longer count
        std::fs::write(&s.shadow, "1700000100 entering the passcode\n").unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(!s.shadow.exists());
        assert!(s.device(A).is_disabled(), "the earlier release doesn't count any more");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A `v2` shadow left without matching durable state keeps the device it names (or all devices) disabled and
    /// removes the shadow once materialized
    #[test]
    fn a_shadow_left_alone_keeps_its_device_disabled() {
        let (s, root) = store();
        seed_v2_shadow(&s, Some(&file_name(A)), "entering");
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(A))));
        assert!(!s.shadow.exists());
        assert!(s.device(A).is_disabled() && !s.device(B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        std::fs::remove_dir_all(&root).unwrap();

        let (s, root) = store();
        seed_v2_shadow(&s, None, "?");
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(None));
        assert!(!s.shadow.exists());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled(), "no device named: all of them");
        assert_eq!(s.migrate().unwrap(), Migration::None);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Records without a shadow file are the normal steady state: `migrate` does not recreate `logs/UNLOCK-DISABLED`
    #[test]
    fn records_without_shadow_stay_settled_and_do_not_recreate_shadow() {
        let (s, root) = store();
        s.device(A).disable("wrong").unwrap();
        assert!(!s.shadow.exists());
        assert!(s.settled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists() && s.device(A).is_disabled() && !s.device(B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Every state an older version's interrupted change can leave behind disables at least what was disabled before
    /// and, for a write, the device being written: never fewer
    #[test]
    fn a_change_cut_short_anywhere_disables_more_never_fewer() {
        // Older 0.3.8 disable(A): shadow written, crashed before writing A's record -> next start keeps A disabled
        let (s, root) = store();
        seed_v2_shadow(&s, Some(&file_name(A)), "entering");
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(A))));
        assert!(s.device(A).is_disabled() && !s.shadow.exists());
        std::fs::remove_dir_all(&root).unwrap();

        // Older 0.3.8 clear(A) with B disabled too (shadow named B): A's record gone, B's record still covers shadow
        let (s, root) = store();
        s.device(A).disable("x").unwrap();
        s.device(B).disable("x").unwrap();
        seed_v2_shadow(&s, Some(&file_name(B)), "x");
        remove(&s.dir, &file_name(A)).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.device(A).is_disabled() && s.device(B).is_disabled() && !s.shadow.exists());
        std::fs::remove_dir_all(&root).unwrap();

        // Older 0.3.8 last record removed, shadow not yet removed: orphan keeps A disabled (more, not fewer)
        let (s, root) = store();
        s.device(A).disable("x").unwrap();
        seed_v2_shadow(&s, Some(&file_name(A)), "x");
        remove(&s.dir, &file_name(A)).unwrap();
        assert!(matches!(s.migrate().unwrap(), Migration::Orphan(Some(_))));
        assert!(s.device(A).is_disabled() && !s.shadow.exists());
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

    /// LEGACY goes once every device given is released: then a device connected later isn't disabled, while a device's
    /// own record remains intact
    #[test]
    fn legacy_is_retired_once_every_device_with_a_passcode_is_released() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        assert!(!s.shadow.exists());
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

        // a device's own record stays, with no shadow file written
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        s.reset(A).unwrap();
        s.device(B).disable("wrong").unwrap();
        assert!(s.retire_legacy(&[A.to_owned()]).unwrap());
        assert!(!s.device(A).is_disabled() && s.device(B).is_disabled() && !s.shadow.exists());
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
        assert!(!s.settled());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        assert!(s.device(A).disable("wrong").is_err(), "not before the old flag is kept");
        assert!(s.reset(A).is_err(), "nor reset");
        assert_eq!(std::fs::read_to_string(&s.shadow).unwrap(), old, "the old flag untouched");
        std::fs::remove_dir_all(s.dir.join("LEGACY")).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(!s.shadow.exists() && s.settled());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The same when the releases from an earlier LEGACY can't be cleared: the old flag stays, and the release doesn't
    /// let the device through
    #[test]
    fn releases_that_cannot_be_cleared_keep_the_old_flag() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "1700000000 x\n").unwrap();
        s.migrate().unwrap();
        s.reset(A).unwrap();
        assert!(!s.device(A).is_disabled());
        // an older flag appears again, and A's release can't be removed (a directory with something in it)
        let old = "1700000100 entering the passcode\n";
        std::fs::write(&s.shadow, old).unwrap();
        let released = s.dir.join(format!("{}{RELEASED}", file_name(A)));
        std::fs::remove_file(&released).unwrap();
        std::fs::create_dir_all(released.join("in-the-way")).unwrap();
        assert!(s.migrate().is_err());
        assert!(!s.settled());
        assert!(s.device(A).is_disabled(), "the old flag, not the release, decides");
        assert_eq!(std::fs::read_to_string(&s.shadow).unwrap(), old);
        std::fs::remove_dir_all(&released).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(!s.shadow.exists());
        assert!(s.device(A).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Before a start-up migration has run, an uncovered `v2` shadow disables every device
    #[test]
    fn a_shadow_left_alone_disables_every_device_until_migrated() {
        let (s, root) = store();
        seed_v2_shadow(&s, Some(&file_name(A)), "entering");
        assert!(!s.settled());
        assert!(s.device(A).is_disabled() && s.device(B).is_disabled());
        s.migrate().unwrap();
        assert!(!s.shadow.exists() && s.settled());
        assert!(s.device(A).is_disabled() && !s.device(B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Made from nothing, the records' directory and the directory above it are kept by syncing their parents before
    /// the first record is written; no shadow file is created in `logs/`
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
        assert!(!synced.contains(&root.join("logs")), "logs/ must not be written or synced during disable");
        assert!(!s.shadow.exists(), "disable must never create logs/UNLOCK-DISABLED");
        std::fs::remove_dir_all(root).unwrap();
    }

    const FIXTURE_A: &str = "00008130-00000000000000AA";
    const FIXTURE_B: &str = "00008020-00000000000000BB";
    const FIXTURE_C: &str = "00008030-00000000000000CC";
    const FIXTURE_V0_3_2: &str = include_str!("../testdata/unlock_disabled_v0_3_2.txt");
    const FIXTURE_V2_DEVICE: &str = include_str!("../testdata/unlock_disabled_shadow_v2_device.txt");
    const FIXTURE_V2_LEGACY: &str = include_str!("../testdata/unlock_disabled_shadow_v2_legacy.txt");

    /// Normal steady state: missing shadow is settled (`settled() == true`), enabled devices stay enabled, and
    /// `disable` / `clear` / `reset` never create `logs/UNLOCK-DISABLED`.
    #[test]
    fn steady_state_without_shadow_is_settled_and_never_creates_shadow() {
        let (s, root) = store();
        assert!(!s.shadow.exists());
        assert!(s.settled(), "missing shadow is normal steady state");
        assert!(!s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists());

        s.device(FIXTURE_A).disable("wrong").unwrap();
        assert!(!s.shadow.exists(), "disable must not create shadow");
        assert!(s.settled() && s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());

        s.device(FIXTURE_A).clear().unwrap();
        assert!(!s.shadow.exists() && s.settled() && !s.device(FIXTURE_A).is_disabled());

        s.device(FIXTURE_A).disable("wrong").unwrap();
        assert_eq!(s.reset(FIXTURE_A).unwrap(), Reset::Cleared);
        assert!(!s.shadow.exists() && s.settled() && !s.device(FIXTURE_A).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Upgrading from `v0.3.2` (`unlock_disabled_v0_3_2.txt`): writes `LEGACY` durably before deleting the old flag,
    /// clears prior `.legacy-released` files, leaves every device disabled until `reset`, and is idempotent on rerun.
    #[test]
    fn v0_3_2_fixture_migrates_to_legacy_before_deleting_flag_idempotently() {
        let (s, root) = store();
        // Seed an earlier release to verify pre-v2 migration clears it.
        write(&s.dir, &format!("{}{RELEASED}", file_name(FIXTURE_A)), "1700000000\n").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();

        assert!(!s.settled(), "unmigrated v0.3.2 flag must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());

        ictl_fs::take_synced_dirs();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        let synced = ictl_fs::take_synced_dirs();
        let record_sync = synced
            .iter()
            .position(|p| p == &s.dir)
            .unwrap_or_else(|| panic!("{} not synced: {synced:?}", s.dir.display()));
        let shadow_sync = synced
            .iter()
            .rposition(|p| p == &root.join("logs"))
            .unwrap_or_else(|| panic!("logs/ not synced: {synced:?}"));
        assert!(record_sync < shadow_sync, "LEGACY must be synced to disk before deleting logs/UNLOCK-DISABLED");

        assert!(s.legacy(), "LEGACY record must be written");
        assert!(!s.shadow.exists(), "old logs/UNLOCK-DISABLED flag must be removed after writing LEGACY");
        assert!(s.settled());
        assert!(s.device(FIXTURE_A).is_disabled(), "prior release must be cleared by pre-v2 migration");
        assert!(s.device(FIXTURE_B).is_disabled());

        // Idempotency: a second migrate is a no-op with identical state.
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(s.legacy() && !s.shadow.exists() && s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());

        // Re-enabling one device leaves the other disabled until its own reset.
        assert_eq!(s.reset(FIXTURE_A).unwrap(), Reset::Cleared);
        assert!(!s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert!(!s.shadow.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Failed `v0.3.2` migration (blocked `LEGACY` write, read-only `logs/`, or unreadable shadow directory) preserves
    /// fail-closed semantics: `settled()` remains `false`, all devices stay disabled, and retrying once fixed succeeds.
    #[test]
    fn v0_3_2_migration_failure_keeps_flag_and_keeps_settled_false() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Writing LEGACY fails: old flag must NOT be deleted first.
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();
        std::fs::create_dir_all(s.dir.join("LEGACY/in-the-way")).unwrap();
        assert!(s.migrate().is_err());
        assert!(!s.settled());
        assert_eq!(std::fs::read_to_string(&s.shadow).unwrap(), FIXTURE_V0_3_2, "old flag must stay intact");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(s.dir.join("LEGACY")).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(!s.shadow.exists() && s.settled() && s.legacy());
        std::fs::remove_dir_all(&root).unwrap();

        // 2. logs/ is read-only (non-root): LEGACY is written, removing old flag fails, settled() stays false until fixed.
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();
        let logs = root.join("logs");
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o500)).unwrap();
        let ro_enforced = std::fs::remove_file(&s.shadow).is_err();
        if !ro_enforced {
            // Running as root: restore fixture and verify directory-blocker failure path below.
            std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();
        } else {
            assert!(s.migrate().is_err(), "cannot remove flag in read-only logs/");
            assert!(s.legacy(), "LEGACY was durably written before attempting shadow removal");
            assert!(s.shadow.is_file(), "pre-v2 flag still present");
            assert!(!s.settled(), "unremoved pre-v2 flag keeps settled() false");
            assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
            std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(s.migrate().unwrap(), Migration::Legacy);
            assert!(!s.shadow.exists() && s.settled() && s.legacy());
            assert_eq!(s.migrate().unwrap(), Migration::None);
        }
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        // 3. Portable (even as root): UNLOCK-DISABLED is an unreadable directory -> settled() false, migrate writes
        // LEGACY then fails removing directory while staying fail-closed.
        let (s, root) = store();
        std::fs::create_dir_all(&s.shadow).unwrap();
        assert!(!s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert!(s.migrate().is_err());
        assert!(s.legacy(), "LEGACY must be persisted even when removing shadow directory fails");
        assert!(!s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `v0.3.8` device shadow fixture (`unlock_disabled_shadow_v2_device.txt`) on both uncovered and covered paths,
    /// including durability order (record synced before shadow removed), idempotency, and read-only `logs/` recovery.
    #[test]
    fn v2_device_shadow_fixture_covers_both_uncovered_and_covered_paths() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Uncovered (no record, no LEGACY): settled() false -> writes A before deleting shadow -> Orphan(Some(A))
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert!(!s.settled(), "uncovered v2 device shadow must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        ictl_fs::take_synced_dirs();
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(FIXTURE_A))));
        let synced = ictl_fs::take_synced_dirs();
        let rec_pos = synced.iter().position(|p| p == &s.dir).unwrap();
        let log_pos = synced.iter().rposition(|p| p == &root.join("logs")).unwrap();
        assert!(rec_pos < log_pos, "device record must be synced before removing v2 shadow");
        assert!(!s.shadow.exists() && s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None, "idempotent");
        std::fs::remove_dir_all(&root).unwrap();

        // 2. Covered by A's own record: settled() true -> migrate deletes shadow & returns None; reset(A) unlocks cleanly
        let (s, root) = store();
        s.device(FIXTURE_A).disable("existing").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert!(s.settled(), "covered v2 device shadow must be settled");
        assert!(s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists(), "covered v2 shadow must be deleted by migrate");
        assert_eq!(s.migrate().unwrap(), Migration::None, "idempotent");
        assert_eq!(s.reset(FIXTURE_A).unwrap(), Reset::Cleared);
        assert!(!s.device(FIXTURE_A).is_disabled() && !s.shadow.exists() && s.settled());
        std::fs::remove_dir_all(&root).unwrap();

        // 3. Covered by active LEGACY (A not released): settled() true -> migrate deletes shadow & returns None
        let (s, root) = store();
        write(&s.dir, LEGACY, "1700000000 existing legacy\n").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert!(s.settled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists() && s.legacy());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(&root).unwrap();

        // 4. Uncovered with read-only logs/: writes A record first, then fails shadow removal -> A is now covered,
        // so settled() turns true (B is not permanently blocked); fixing logs/ lets migrate clean up shadow.
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        let logs = root.join("logs");
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o500)).unwrap();
        let ro_enforced = std::fs::OpenOptions::new().write(true).create_new(true).open(logs.join("probe")).is_err();
        let _ = std::fs::remove_file(logs.join("probe"));
        if ro_enforced {
            assert!(s.migrate().is_err());
            assert!(s.shadow.is_file());
            assert!(s.settled(), "A's record was written before shadow removal failed, so shadow is now covered");
            assert!(s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
            std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(s.migrate().unwrap(), Migration::None);
            assert!(!s.shadow.exists() && s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        }
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `v0.3.8` no-device shadow fixture (`unlock_disabled_shadow_v2_legacy.txt`) on uncovered (`Orphan(None)`) and
    /// both covered (`LEGACY` present, or `LEGACY` retired with remaining device record) paths.
    #[test]
    fn v2_legacy_shadow_fixture_covers_both_uncovered_and_covered_paths() {
        // 1. Uncovered (no LEGACY, no records): settled() false -> writes LEGACY before deleting shadow -> Orphan(None)
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V2_LEGACY).unwrap();
        assert!(!s.settled(), "uncovered no-device v2 shadow must be unsettled");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        ictl_fs::take_synced_dirs();
        assert_eq!(s.migrate().unwrap(), Migration::Orphan(None));
        let synced = ictl_fs::take_synced_dirs();
        let rec_pos = synced.iter().position(|p| p == &s.dir).unwrap();
        let log_pos = synced.iter().rposition(|p| p == &root.join("logs")).unwrap();
        assert!(rec_pos < log_pos, "LEGACY must be synced before removing no-device v2 shadow");
        assert!(!s.shadow.exists() && s.legacy() && s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None, "idempotent");
        std::fs::remove_dir_all(&root).unwrap();

        // 2. Covered by LEGACY: settled() true -> deletes shadow, returns None
        let (s, root) = store();
        write(&s.dir, LEGACY, "1700000000 existing legacy\n").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_LEGACY).unwrap();
        assert!(s.settled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists() && s.legacy());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        std::fs::remove_dir_all(&root).unwrap();

        // 3. Covered by remaining device record B after LEGACY was retired: settled() true -> deletes shadow without
        // recreating LEGACY (so A stays enabled while B stays disabled).
        let (s, root) = store();
        s.device(FIXTURE_B).disable("wrong").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_LEGACY).unwrap();
        assert!(s.settled());
        assert!(!s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::None);
        assert!(!s.shadow.exists() && !s.legacy(), "must not recreate LEGACY when another record covers v2 shadow");
        assert!(!s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Regression case #343 (Scenario 1): device B already has a disable record while device A crashed after writing
    /// `ictl-shadow v2 <A>` and before writing A's record. `settled()` must be false before migration, and `migrate()`
    /// must materialize A's record before deleting the shadow so both A and B stay disabled.
    #[test]
    fn orphan_v2_device_shadow_with_other_device_record_still_disables_named_device() {
        let (s, root) = store();
        s.device(FIXTURE_B).disable("existing failure on B").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();

        assert!(!s.settled(), "B's record must not cover A's v2 shadow");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());

        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(FIXTURE_A))));
        assert!(!s.shadow.exists(), "shadow must be deleted after materializing A");
        assert!(s.settled());
        assert!(s.device(FIXTURE_A).is_disabled(), "A must stay disabled after migration");
        assert!(s.device(FIXTURE_B).is_disabled(), "B's disabled state must remain unchanged");
        assert!(!s.device(FIXTURE_C).is_disabled(), "unrelated device C must remain enabled");
        assert_eq!(s.migrate().unwrap(), Migration::None, "idempotent");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Regression case #343 (Scenario 2): `LEGACY` exists and A was already released (`A.legacy-released`), while A
    /// crashed after writing `ictl-shadow v2 <A>` and before writing A's own record. `LEGACY` alone must not treat A
    /// as covered: `settled()` must be false before migration, and `migrate()` must write A's own record before
    /// deleting the shadow so A stays disabled while B (unreleased) and C (released) preserve their states.
    #[test]
    fn orphan_v2_device_shadow_with_legacy_and_released_still_disables_named_device() {
        let (s, root) = store();
        std::fs::write(&s.shadow, FIXTURE_V0_3_2).unwrap();
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert_eq!(s.reset(FIXTURE_A).unwrap(), Reset::Cleared);
        assert_eq!(s.reset(FIXTURE_C).unwrap(), Reset::Cleared);
        assert!(
            !s.device(FIXTURE_A).is_disabled()
                && s.device(FIXTURE_B).is_disabled()
                && !s.device(FIXTURE_C).is_disabled()
        );

        // Simulate 0.3.8/0.4.1 crash on A right after writing `ictl-shadow v2 <A>`, before writing `<A>` record.
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();

        assert!(!s.settled(), "LEGACY with A.legacy-released must not cover A's v2 shadow");
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());

        assert_eq!(s.migrate().unwrap(), Migration::Orphan(Some(file_name(FIXTURE_A))));
        assert!(!s.shadow.exists());
        assert!(s.settled());
        assert!(s.device(FIXTURE_A).is_disabled(), "A must be disabled by its own materialized record");
        assert!(s.device(FIXTURE_B).is_disabled(), "B must remain disabled via LEGACY");
        assert!(!s.device(FIXTURE_C).is_disabled(), "C remains released from LEGACY");
        assert_eq!(s.migrate().unwrap(), Migration::None, "idempotent");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Direct `reset(A)` after upgrading with a covered `v2` shadow deletes the shadow and clears A without leaving
    /// any stale shadow that would permanently disable devices.
    #[test]
    fn reset_after_v2_shadow_upgrade_never_permanently_disables_device() {
        let (s, root) = store();
        s.device(FIXTURE_A).disable("wrong").unwrap();
        std::fs::write(&s.shadow, FIXTURE_V2_DEVICE).unwrap();
        assert_eq!(s.reset(FIXTURE_A).unwrap(), Reset::Cleared);
        assert!(!s.shadow.exists());
        assert!(s.settled());
        assert!(!s.device(FIXTURE_A).is_disabled() && !s.device(FIXTURE_B).is_disabled());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Malformed `v2` header prefixes (e.g. `ictl-shadow v2-corrupt`) do not match `SHADOW_MARK` and are treated
    /// conservatively as pre-v2 legacy flags.
    #[test]
    fn malformed_v2_shadow_prefix_is_treated_as_unmigrated_legacy_flag() {
        let (s, root) = store();
        std::fs::write(&s.shadow, "ictl-shadow v2-corrupt\n1700000000 x\n").unwrap();
        assert!(!s.settled());
        assert!(s.device(FIXTURE_A).is_disabled() && s.device(FIXTURE_B).is_disabled());
        assert_eq!(s.migrate().unwrap(), Migration::Legacy);
        assert!(s.legacy() && !s.shadow.exists() && s.settled());
        std::fs::remove_dir_all(root).unwrap();
    }
}
