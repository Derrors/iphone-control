//! 存到 `state.json` 的状态（不含秘密），以及 WDA 签名描述文件还剩多久

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::Path;

use serde::{Deserialize, Serialize, Serializer};

pub use ictl_protocol::{DeviceProfile, ResignRecord};
use ictl_protocol::{PersistedView, ScreenSize};

/// Which way the buttons work on a device, learned when one way didn't and the other did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ButtonWays {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home_via_xctest: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_via_wda: bool,
}

/// Legacy singular background WDA record read from pre-0.4.2 `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DetachedWda {
    udid: String,
    pid: u64,
}

/// Which legacy `state.json` key a pending background WDA record came from, so a failed migration can be written
/// back under that single original key with its exact legacy shape (no new format, never duplicated across keys).
#[derive(Debug, Clone, PartialEq, Eq)]
enum LegacyWdaOrigin {
    DetachedWda,
    DetachedWdas,
    LoopbackWdas,
    TunnelWdas(IpAddr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLegacyWda {
    udid: String,
    pid: u64,
    origin: LegacyWdaOrigin,
}

impl PendingLegacyWda {
    fn to_adopt_record(&self, persisted: &Persisted, owner_id: &str) -> crate::adopt::Record {
        let (loopback, tunnel_address) = match self.origin {
            LegacyWdaOrigin::TunnelWdas(addr) if addr.is_loopback() => (true, None),
            LegacyWdaOrigin::TunnelWdas(addr) => (false, Some(addr)),
            LegacyWdaOrigin::LoopbackWdas => (true, None),
            LegacyWdaOrigin::DetachedWda | LegacyWdaOrigin::DetachedWdas => (false, None),
        };
        crate::adopt::Record {
            pid: self.pid,
            bundle: persisted.wda_bundle.clone().unwrap_or_default(),
            team: persisted.team_id.clone(),
            executable: None,
            started: None,
            loopback,
            tunnel_address,
            owner_id: owner_id.to_owned(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: true,
        }
    }
}

/// Outcome of eagerly migrating legacy `detached_*` entries from `state.json` into `<data root>/wda-adopt/`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyWdaMigration {
    /// Records newly created under `wda-adopt/<UDID>.json` via atomic `create_new`.
    pub migrated: usize,
    /// Records skipped because `wda-adopt/<UDID>.json` already existed (never overwritten).
    pub skipped_existing: usize,
    /// Records whose migration failed and remain in memory to be written back under their original legacy key on save.
    pub failed: usize,
}

impl LegacyWdaMigration {
    /// Whether at least one legacy entry was drained (migrated or skipped because already present on disk),
    /// meaning `state.json` on disk can now be rewritten cleanly without those drained entries.
    pub(crate) fn drained_any(&self) -> bool {
        self.migrated > 0 || self.skipped_existing > 0
    }
}

/// Private disk representation used to decode both current and pre-0.4.2 `state.json` schemas and to encode the
/// clean current schema (writing legacy `detached_*` keys solely when a migration attempt failed).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct RawPersisted {
    team_id: Option<String>,
    wda_bundle: Option<String>,
    profile_expires: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screen: Option<ScreenSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screen_udid: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    screens: BTreeMap<String, ScreenSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_udid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_resign: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resign_result: Option<ResignRecord>,
    selected_udid: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    wifi_udids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    wifi_blocked: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detached_wda: Option<DetachedWda>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    detached_wdas: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    loopback_wdas: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tunnel_wdas: BTreeMap<String, (u64, IpAddr)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    button_ways: BTreeMap<String, ButtonWays>,
}

/// Parses a legacy `last_resign` string written by pre-0.4.2 daemons (`"YYYY-MM-DD HH:MM:SS 成功"` or
/// `"YYYY-MM-DD HH:MM:SS 失败：<reason>"`, UTC) into a structured [`ResignRecord`].
fn parse_legacy_last_resign(s: &str) -> Option<ResignRecord> {
    let ts_str = s.get(..19)?;
    let rest = s.get(19..)?;
    let at = ictl_protocol::time::parse_utc(ts_str)?;
    if rest == " 成功" {
        Some(ResignRecord { at, error: None })
    } else {
        rest.strip_prefix(" 失败：").map(|err| ResignRecord { at, error: Some(err.to_owned()) })
    }
}

fn collect_pending_legacy_wdas(raw: &RawPersisted) -> Vec<PendingLegacyWda> {
    let mut out: Vec<PendingLegacyWda> = Vec::new();
    let mut push_if_new = |udid: String, pid: u64, origin: LegacyWdaOrigin| {
        if !out.iter().any(|e| e.udid.eq_ignore_ascii_case(&udid)) {
            out.push(PendingLegacyWda { udid, pid, origin });
        }
    };
    let binding_origin = |udid: &str, pid: u64, fallback: LegacyWdaOrigin| -> LegacyWdaOrigin {
        // Priority: tunnel_wdas > loopback_wdas > fallback (no binding / every interface).
        if let Some((_, &(_, addr))) =
            raw.tunnel_wdas.iter().find(|(k, (p, _))| k.eq_ignore_ascii_case(udid) && *p == pid)
        {
            LegacyWdaOrigin::TunnelWdas(addr)
        } else if raw.loopback_wdas.iter().any(|(k, p)| k.eq_ignore_ascii_case(udid) && *p == pid) {
            LegacyWdaOrigin::LoopbackWdas
        } else {
            fallback
        }
    };

    for (udid, &pid) in &raw.detached_wdas {
        let origin = binding_origin(udid, pid, LegacyWdaOrigin::DetachedWdas);
        push_if_new(udid.clone(), pid, origin);
    }
    if let Some(d) = &raw.detached_wda {
        let origin = binding_origin(&d.udid, d.pid, LegacyWdaOrigin::DetachedWda);
        push_if_new(d.udid.clone(), d.pid, origin);
    }
    // Standalone binding entries written back after a previous failed migration attempt.
    for (udid, &(pid, addr)) in &raw.tunnel_wdas {
        push_if_new(udid.clone(), pid, LegacyWdaOrigin::TunnelWdas(addr));
    }
    for (udid, &pid) in &raw.loopback_wdas {
        push_if_new(udid.clone(), pid, LegacyWdaOrigin::LoopbackWdas);
    }
    out
}

/// Non-secret daemon state persisted to `state.json`.
///
/// Deserializes legacy pre-0.4.2 keys via [`RawPersisted`] with one-way in-memory migration, and serializes only
/// the clean current schema (writing back legacy `detached_*` keys solely when eager migration to `wda-adopt/`
/// failed). External control-socket snapshots expose only the narrow read-only projection [`PersistedView`]
/// produced by [`Persisted::to_wire`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(from = "RawPersisted")]
pub(crate) struct Persisted {
    pub team_id: Option<String>,
    pub wda_bundle: Option<String>,
    /// Profile expiry (Unix seconds)
    pub profile_expires: Option<u64>,
    pub screens: BTreeMap<String, ScreenSize>,
    /// Last device that became ready / recorded a screen size (used to resume in automatic mode).
    pub last_udid: Option<String>,
    pub resign_result: Option<ResignRecord>,
    pub selected_udid: Option<String>,
    pub wifi_udids: BTreeSet<String>,
    pub wifi_blocked: BTreeSet<String>,
    pub button_ways: BTreeMap<String, ButtonWays>,
    /// In-memory-only fallback for a very old `state.json` that stored `screen` without `screen_udid`. Never written back.
    legacy_screen: Option<ScreenSize>,
    /// In-memory-only fallback for a legacy `last_resign` string that could not be parsed into `resign_result`. Never written back.
    legacy_last_resign: Option<String>,
    /// Legacy `detached_*` WDA entries loaded from `state.json` awaiting eager migration into `wda-adopt/<UDID>.json`
    /// (or retained after a failed migration so `save` writes only those failed entries back to their original key).
    pending_legacy_wdas: Vec<PendingLegacyWda>,
    /// Set when an existing `state.json` failed to load (non-`NotFound` I/O error or backup failure): prevents
    /// subsequent saves from silently overwriting the unreadable file with an empty state.
    pub(crate) save_blocked: bool,
}

impl From<RawPersisted> for Persisted {
    fn from(raw: RawPersisted) -> Self {
        let pending_legacy_wdas = collect_pending_legacy_wdas(&raw);

        let mut screens = raw.screens;
        let mut last_udid = raw.last_udid;
        let mut legacy_screen = None;
        match (raw.screen, raw.screen_udid) {
            (Some(size), Some(udid)) => {
                if !screens.keys().any(|k| k.eq_ignore_ascii_case(&udid)) {
                    screens.insert(udid.clone(), size);
                }
                if last_udid.is_none() {
                    last_udid = Some(udid);
                }
            }
            (None, Some(udid)) => {
                if last_udid.is_none() {
                    last_udid = Some(udid);
                }
            }
            (Some(size), None) => {
                legacy_screen = Some(size);
            }
            (None, None) => {}
        }

        let mut resign_result = raw.resign_result;
        let mut legacy_last_resign = None;
        if resign_result.is_none()
            && let Some(raw_resign) = raw.last_resign
        {
            match parse_legacy_last_resign(&raw_resign) {
                Some(rec) => resign_result = Some(rec),
                None => legacy_last_resign = Some(raw_resign),
            }
        }

        Self {
            team_id: raw.team_id,
            wda_bundle: raw.wda_bundle,
            profile_expires: raw.profile_expires,
            screens,
            last_udid,
            resign_result,
            selected_udid: raw.selected_udid,
            wifi_udids: raw.wifi_udids,
            wifi_blocked: raw.wifi_blocked,
            button_ways: raw.button_ways,
            legacy_screen,
            legacy_last_resign,
            pending_legacy_wdas,
            save_blocked: false,
        }
    }
}

impl Serialize for Persisted {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut raw = RawPersisted {
            team_id: self.team_id.clone(),
            wda_bundle: self.wda_bundle.clone(),
            profile_expires: self.profile_expires,
            screen: None,
            screen_udid: None,
            screens: self.screens.clone(),
            last_udid: self.last_udid.clone(),
            last_resign: None,
            resign_result: self.resign_result.clone(),
            selected_udid: self.selected_udid.clone(),
            wifi_udids: self.wifi_udids.clone(),
            wifi_blocked: self.wifi_blocked.clone(),
            detached_wda: None,
            detached_wdas: BTreeMap::new(),
            loopback_wdas: BTreeMap::new(),
            tunnel_wdas: BTreeMap::new(),
            button_ways: self.button_ways.clone(),
        };
        for entry in &self.pending_legacy_wdas {
            match entry.origin {
                LegacyWdaOrigin::DetachedWda => {
                    if raw.detached_wda.is_none() {
                        raw.detached_wda = Some(DetachedWda { udid: entry.udid.clone(), pid: entry.pid });
                    } else {
                        raw.detached_wdas.insert(entry.udid.clone(), entry.pid);
                    }
                }
                LegacyWdaOrigin::DetachedWdas => {
                    raw.detached_wdas.insert(entry.udid.clone(), entry.pid);
                }
                LegacyWdaOrigin::LoopbackWdas => {
                    raw.loopback_wdas.insert(entry.udid.clone(), entry.pid);
                }
                LegacyWdaOrigin::TunnelWdas(addr) => {
                    raw.tunnel_wdas.insert(entry.udid.clone(), (entry.pid, addr));
                }
            }
        }
        raw.serialize(serializer)
    }
}

impl Persisted {
    /// Projects the externally read subset of persisted state for [`ictl_protocol::DaemonSnapshot::persisted`].
    pub(crate) fn to_wire(&self) -> PersistedView {
        PersistedView {
            wda_bundle: self.wda_bundle.clone(),
            profile_expires: self.profile_expires,
            screen: self.legacy_screen,
            screen_udid: None,
            screens: self.screens.clone(),
            last_resign: if self.resign_result.is_none() { self.legacy_last_resign.clone() } else { None },
            resign_result: self.resign_result.clone(),
            wifi_udids: self.wifi_udids.clone(),
        }
    }

    /// Canonical UDID if `query` matches (case-insensitively) a device already known from `state.json`.
    pub(crate) fn known_udid(&self, query: &str) -> Option<String> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        self.wifi_udids
            .iter()
            .chain(self.screens.keys())
            .chain(self.button_ways.keys())
            .chain(self.last_udid.iter())
            .chain(self.selected_udid.iter())
            .find(|u| u.eq_ignore_ascii_case(q))
            .cloned()
    }

    /// Recorded screen size for `udid`.
    pub(crate) fn screen_for(&self, udid: Option<&str>) -> Option<ScreenSize> {
        ictl_protocol::screen_for_fields(&self.screens, self.legacy_screen, None, udid)
    }

    /// Records `udid`'s screen size and marks `udid` as the last ready device; returns whether anything changed.
    pub(crate) fn record_screen(&mut self, udid: &str, size: ScreenSize) -> bool {
        let key =
            self.screens.keys().find(|k| k.eq_ignore_ascii_case(udid)).cloned().unwrap_or_else(|| udid.to_owned());
        let changed = self.screens.get(&key) != Some(&size) || self.last_udid.as_deref() != Some(udid);
        self.screens.insert(key, size);
        self.last_udid = Some(udid.to_owned());
        self.legacy_screen = None;
        changed
    }

    /// How the buttons work on `udid`, as learned so far.
    pub(crate) fn ways_for(&self, udid: Option<&str>) -> ButtonWays {
        udid.and_then(|u| self.button_ways.iter().find(|(k, _)| k.eq_ignore_ascii_case(u)).map(|(_, w)| *w))
            .unwrap_or_default()
    }

    /// Changes what is known of `udid`'s buttons with `f`; returns whether anything changed.
    pub(crate) fn record_ways(&mut self, udid: &str, f: impl FnOnce(&mut ButtonWays)) -> bool {
        let key =
            self.button_ways.keys().find(|k| k.eq_ignore_ascii_case(udid)).cloned().unwrap_or_else(|| udid.to_owned());
        let before = self.button_ways.get(&key).copied().unwrap_or_default();
        let mut now = before;
        f(&mut now);
        if now == before {
            return false;
        }
        self.button_ways.insert(key, now);
        true
    }

    /// Eagerly migrates legacy `detached_*` entries from `state.json` into `<adopt_dir>/<UDID>.json` via atomic
    /// `create_new` (skipping existing files without overwriting).
    ///
    /// Only runs for the default instance (`is_default_instance == true`); named instances drop any accidental
    /// legacy entries in memory without touching `adopt_dir`. Failed entries remain in memory so a subsequent
    /// `save` writes only those failed entries back into their original legacy key for retry on the next start.
    pub(crate) fn migrate_legacy_detached_wdas(
        &mut self,
        adopt_dir: &Path,
        owner_id: &str,
        is_default_instance: bool,
    ) -> LegacyWdaMigration {
        if self.pending_legacy_wdas.is_empty() {
            return LegacyWdaMigration::default();
        }
        if !is_default_instance {
            self.pending_legacy_wdas.clear();
            return LegacyWdaMigration::default();
        }
        let entries = std::mem::take(&mut self.pending_legacy_wdas);
        let mut summary = LegacyWdaMigration::default();
        let mut remaining = Vec::new();
        for entry in entries {
            let rec = entry.to_adopt_record(self, owner_id);
            match crate::adopt::write_if_absent(adopt_dir, &entry.udid, rec) {
                Ok(Some(_)) => summary.migrated += 1,
                Ok(None) => summary.skipped_existing += 1,
                Err(e) => {
                    tracing::warn!(
                        "migrating legacy background WDA record of {} to {} failed (will retry on next start): {e}",
                        entry.udid,
                        adopt_dir.display()
                    );
                    summary.failed += 1;
                    remaining.push(entry);
                }
            }
        }
        self.pending_legacy_wdas = remaining;
        summary
    }

    /// Case-insensitive check for whether `udid` has Wi-Fi control enabled.
    pub(crate) fn wifi_enabled(&self, udid: &str) -> bool {
        self.wifi_udids.iter().any(|u| u.eq_ignore_ascii_case(udid))
    }

    /// Case-insensitive check for whether `udid` is blocked after a Wi-Fi identity mismatch.
    pub(crate) fn wifi_is_blocked(&self, udid: &str) -> bool {
        self.wifi_blocked.iter().any(|u| u.eq_ignore_ascii_case(udid))
    }

    pub(crate) fn set_wifi(&mut self, udid: &str, on: bool) {
        self.wifi_udids.retain(|u| !u.eq_ignore_ascii_case(udid));
        if on {
            self.wifi_udids.insert(udid.to_owned());
        }
        self.wifi_blocked.retain(|u| !u.eq_ignore_ascii_case(udid));
    }

    pub(crate) fn block_wifi_udid(&mut self, udid: &str) -> bool {
        if self.wifi_is_blocked(udid) {
            return false;
        }
        let key =
            self.wifi_udids.iter().find(|u| u.eq_ignore_ascii_case(udid)).cloned().unwrap_or_else(|| udid.to_owned());
        self.wifi_blocked.insert(key)
    }

    /// Records the latest resign outcome in structured format (legacy `last_resign` is no longer written).
    pub(crate) fn record_resign(&mut self, at: u64, error: Option<String>) {
        self.resign_result = Some(ResignRecord { at, error });
        self.legacy_last_resign = None;
    }

    /// Latest resign outcome formatted in the active language.
    pub(crate) fn last_resign_text(&self) -> Option<String> {
        self.resign_result.as_ref().map(ResignRecord::display_text).or_else(|| self.legacy_last_resign.clone())
    }

    /// Atomically persists `self` as pretty JSON to an existing directory with `0o600` permissions.
    pub(crate) fn try_save(&self, path: &Path) -> std::io::Result<()> {
        if self.save_blocked {
            return Err(std::io::Error::other("refusing to overwrite state.json after an earlier load failure"));
        }
        let data = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        ictl_fs::write_atomic_path_existing(path, &data, 0o600)
    }

    /// Loads `state.json` safely:
    /// - `NotFound` starts with an empty state;
    /// - non-`NotFound` I/O errors are returned so callers can refuse startup rather than overwriting user state;
    /// - JSON parse errors atomically rename the corrupt file to `state.json.corrupt` (syncing its directory) before
    ///   returning an empty state; if the backup itself fails, returns `Err` instead of risking silent clobbering.
    pub(crate) fn load_checked(path: &Path) -> std::io::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        match serde_json::from_slice(&bytes) {
            Ok(p) => Ok(p),
            Err(e) => {
                let backup = backup_corrupt_file(path)?;
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "state.json 解析失败（已备份到 {}），按空状态启动：{e}",
                        "Parsing state.json failed (backed up to {}), starting with an empty state: {e}",
                        backup.display()
                    )
                );
                Ok(Self::default())
            }
        }
    }

    pub(crate) fn load(path: &Path) -> Self {
        match Self::load_checked(path) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "读取 state.json 失败（{}），禁止回写以免覆盖原状态：{e}",
                        "Reading state.json failed ({}), disabling writes to avoid overwriting existing state: {e}",
                        path.display()
                    )
                );
                Self { save_blocked: true, ..Self::default() }
            }
        }
    }

    pub(crate) async fn save_async(&self, path: std::path::PathBuf) {
        if let Err(e) = self.try_save_async(path).await {
            tracing::warn!("{}", ictl_l10n::log_trf!("保存 state.json 失败：{e}", "Saving state.json failed: {e}"));
        }
    }

    pub(crate) async fn try_save_async(&self, path: std::path::PathBuf) -> std::io::Result<()> {
        let snapshot = self.clone();
        let turn = save_turn(&path);
        // The turn is taken inside the blocking closure: a caller preempted while its write is under way (the handle
        // dropped) leaves the write finishing before any later save of the same file, never after it
        tokio::task::spawn_blocking(move || {
            let _turn = turn.lock().unwrap_or_else(|p| p.into_inner());
            #[cfg(test)]
            save_stall(&path);
            snapshot.try_save(&path)
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

/// One turn per state file, for the whole write ([`Persisted::try_save_async`]): a save that is still running keeps
/// it, so a later save of the same file waits rather than being overtaken
fn save_turn(path: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    type Turns = std::collections::HashMap<std::path::PathBuf, std::sync::Arc<std::sync::Mutex<()>>>;
    static TURNS: std::sync::Mutex<Option<Turns>> = std::sync::Mutex::new(None);
    let mut turns = TURNS.lock().unwrap_or_else(|p| p.into_inner());
    let map = turns.get_or_insert_with(Default::default);
    map.entry(path.to_path_buf()).or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(()))).clone()
}

/// Test-only gate: a save of `path` that reaches it tells the test and waits until it is opened, keeping its turn
#[cfg(test)]
pub(crate) struct SaveStall {
    pub path: std::path::PathBuf,
    pub entered: std::sync::mpsc::Sender<()>,
    pub release: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

#[cfg(test)]
pub(crate) static SAVE_STALL: std::sync::Mutex<Option<SaveStall>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn save_stall(path: &Path) {
    let stall = {
        let mut slot = SAVE_STALL.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|s| s.path == path) { slot.take() } else { None }
    };
    let Some(stall) = stall else {
        return;
    };
    let _ = stall.entered.send(());
    let (lock, cv) = &*stall.release;
    let mut open = lock.lock().unwrap_or_else(|p| p.into_inner());
    while !*open {
        open = cv.wait(open).unwrap_or_else(|p| p.into_inner());
    }
}

/// Atomically moves a corrupt JSON file beside itself as `<name>.corrupt` (or `<name>.corrupt.<unix_secs>[.<n>]`
/// when a previous backup already exists so earlier corruptions are never overwritten) and fsyncs its parent directory.
pub(crate) fn backup_corrupt_file(path: &Path) -> std::io::Result<std::path::PathBuf> {
    let base = path.file_name().ok_or_else(|| std::io::Error::other("path has no file name"))?.to_os_string();
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());

    let try_move_no_clobber = |candidate: &Path| -> std::io::Result<bool> {
        match std::fs::hard_link(path, candidate) {
            Ok(()) => {
                std::fs::remove_file(path)?;
                if let Some(d) = dir {
                    ictl_fs::sync_dir(d)?;
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) if ictl_fs::no_hard_link(&e) => {
                if candidate.try_exists()? {
                    return Ok(false);
                }
                std::fs::rename(path, candidate)?;
                if let Some(d) = dir {
                    ictl_fs::sync_dir(d)?;
                }
                Ok(true)
            }
            Err(e) => Err(e),
        }
    };

    let make_candidate = |suffix: &str| {
        let mut name = base.clone();
        name.push(suffix);
        path.with_file_name(name)
    };

    let first = make_candidate(".corrupt");
    if try_move_no_clobber(&first)? {
        return Ok(first);
    }
    let stamped = make_candidate(&format!(".corrupt.{ts}"));
    if try_move_no_clobber(&stamped)? {
        return Ok(stamped);
    }
    for n in 1u32..=1000 {
        let candidate = make_candidate(&format!(".corrupt.{ts}.{n}"));
        if try_move_no_clobber(&candidate)? {
            return Ok(candidate);
        }
    }
    let fallback = make_candidate(&format!(".corrupt.{ts}.{}", uuid::Uuid::new_v4()));
    if try_move_no_clobber(&fallback)? {
        return Ok(fallback);
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate unique .corrupt backup name"))
}

/// 从手机上的描述文件（原始内容）里挑 WDA 的：app-id 是「团队 ID.WDA Bundle ID」（不知道团队 ID 时只看 Bundle ID）、
/// 设备列表里有这台手机，取最晚到期的那份。装过几次会留下几份，旧的过期了也还在
pub(crate) fn wda_profile(
    profiles: &[Vec<u8>],
    team: Option<&str>,
    bundle: &str,
    udid: &str,
) -> Option<ictl_sign::Profile> {
    profiles
        .iter()
        .filter_map(|p| ictl_sign::Profile::parse(p))
        .filter(|p| {
            p.application_identifier
                .split_once('.')
                .is_some_and(|(t, b)| b == bundle && team.is_none_or(|team| t == team))
                && p.devices.iter().any(|d| d.eq_ignore_ascii_case(udid))
        })
        .max_by_key(|p| p.expires)
}
