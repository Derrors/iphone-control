//! 存到 `state.json` 的状态（不含秘密），以及 WDA 签名描述文件还剩多久

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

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

/// A background WDA process recorded in `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DetachedWda {
    pub udid: String,
    pub pid: u64,
}

/// Non-secret daemon state persisted to `state.json`.
///
/// The disk schema is kept backwards- and forwards-compatible across upgrades and downgrades.
/// External control-socket snapshots expose only the narrow read-only projection [`PersistedView`]
/// produced by [`Persisted::to_wire`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Persisted {
    pub team_id: Option<String>,
    pub wda_bundle: Option<String>,
    /// Profile expiry (Unix seconds)
    pub profile_expires: Option<u64>,
    /// Portrait screen size of the last device (kept for backwards compatibility)
    pub screen: Option<ScreenSize>,
    pub screen_udid: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub screens: BTreeMap<String, ScreenSize>,
    /// Legacy formatted resign string kept for downgrade compatibility
    pub last_resign: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resign_result: Option<ResignRecord>,
    pub selected_udid: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub wifi_udids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub wifi_blocked: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_wda: Option<DetachedWda>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub detached_wdas: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub loopback_wdas: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tunnel_wdas: BTreeMap<String, (u64, std::net::IpAddr)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub button_ways: BTreeMap<String, ButtonWays>,
    /// Set when an existing `state.json` failed to load (non-`NotFound` I/O error or backup failure): prevents
    /// subsequent saves from silently overwriting the unreadable file with an empty state.
    #[serde(skip)]
    pub(crate) save_blocked: bool,
}

impl Persisted {
    /// Projects the externally read subset of persisted state for [`ictl_protocol::DaemonSnapshot::persisted`].
    pub(crate) fn to_wire(&self) -> PersistedView {
        PersistedView {
            wda_bundle: self.wda_bundle.clone(),
            profile_expires: self.profile_expires,
            screen: self.screen,
            screen_udid: self.screen_udid.clone(),
            screens: self.screens.clone(),
            last_resign: self.last_resign.clone(),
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
            .chain(self.detached_wdas.keys())
            .chain(self.screen_udid.iter())
            .chain(self.selected_udid.iter())
            .find(|u| u.eq_ignore_ascii_case(q))
            .cloned()
    }

    /// Recorded screen size for `udid`.
    pub(crate) fn screen_for(&self, udid: Option<&str>) -> Option<ScreenSize> {
        ictl_protocol::screen_for_fields(&self.screens, self.screen, self.screen_udid.as_deref(), udid)
    }

    /// Records `udid`'s screen size; returns whether anything changed.
    pub(crate) fn record_screen(&mut self, udid: &str, size: ScreenSize) -> bool {
        let changed = self.screen != Some(size)
            || self.screen_udid.as_deref() != Some(udid)
            || self.screens.get(udid) != Some(&size);
        self.screen = Some(size);
        self.screen_udid = Some(udid.to_owned());
        self.screens.insert(udid.to_owned(), size);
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

    /// The background WDA PID recorded for `udid`.
    pub(crate) fn detached_for(&self, udid: &str) -> Option<u64> {
        self.detached_wdas
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(udid))
            .map(|(_, p)| *p)
            .or_else(|| self.detached_wda.as_ref().filter(|d| d.udid.eq_ignore_ascii_case(udid)).map(|d| d.pid))
    }

    /// The background WDA on `udid` that may be attached to again, and what address it listens on.
    pub(crate) fn detached_binding(&self, udid: &str) -> Option<(u64, std::net::IpAddr)> {
        let pid = self.detached_for(udid)?;
        if let Some((_, &(_, address))) =
            self.tunnel_wdas.iter().find(|(k, (p, _))| k.eq_ignore_ascii_case(udid) && *p == pid)
        {
            return Some((pid, address));
        }
        self.loopback_wdas
            .iter()
            .any(|(k, p)| k.eq_ignore_ascii_case(udid) && *p == pid)
            .then_some((pid, std::net::Ipv4Addr::LOCALHOST.into()))
    }

    /// Every recorded background WDA: `(UDID, pid)`.
    pub(crate) fn detached_all(&self) -> Vec<(String, u64)> {
        let mut all: Vec<_> = self.detached_wdas.iter().map(|(u, p)| (u.clone(), *p)).collect();
        if let Some(d) = &self.detached_wda
            && !all.iter().any(|(u, _)| u.eq_ignore_ascii_case(&d.udid))
        {
            all.push((d.udid.clone(), d.pid));
        }
        all
    }

    /// Records the background WDA launched on `udid`; returns whether anything changed.
    pub(crate) fn record_detached(&mut self, udid: &str, pid: u64, address: std::net::IpAddr) -> bool {
        if let Some(d) = self.detached_wda.clone()
            && !self.detached_wdas.keys().any(|k| k.eq_ignore_ascii_case(&d.udid))
        {
            self.detached_wdas.insert(d.udid, d.pid);
        }
        let key = self
            .detached_wdas
            .keys()
            .find(|k| k.eq_ignore_ascii_case(udid))
            .cloned()
            .unwrap_or_else(|| udid.to_owned());
        let last = Some(DetachedWda { udid: key.clone(), pid });
        let changed = self.detached_binding(udid) != Some((pid, address)) || self.detached_wda != last;
        self.loopback_wdas.retain(|k, _| !k.eq_ignore_ascii_case(udid));
        self.tunnel_wdas.retain(|k, _| !k.eq_ignore_ascii_case(udid));
        if address.is_loopback() {
            self.loopback_wdas.insert(key.clone(), pid);
        } else {
            self.tunnel_wdas.insert(key.clone(), (pid, address));
        }
        self.detached_wdas.insert(key, pid);
        self.detached_wda = last;
        changed
    }

    /// Forgets the background WDA recorded for `udid`; returns whether anything changed.
    pub(crate) fn forget_detached(&mut self, udid: &str, pid: Option<u64>) -> bool {
        let before = (self.detached_wdas.len(), self.detached_wda.is_some());
        self.detached_wdas.retain(|k, p| !(k.eq_ignore_ascii_case(udid) && pid.is_none_or(|x| x == *p)));
        self.loopback_wdas.retain(|k, p| !(k.eq_ignore_ascii_case(udid) && pid.is_none_or(|x| x == *p)));
        self.tunnel_wdas.retain(|k, (p, _)| !(k.eq_ignore_ascii_case(udid) && pid.is_none_or(|x| x == *p)));
        if self
            .detached_wda
            .as_ref()
            .is_some_and(|d| d.udid.eq_ignore_ascii_case(udid) && pid.is_none_or(|x| x == d.pid))
        {
            self.detached_wda = None;
        }
        before != (self.detached_wdas.len(), self.detached_wda.is_some())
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

    /// Records the latest resign outcome in both structured and legacy formats.
    pub(crate) fn record_resign(&mut self, at: u64, error: Option<String>) {
        let when = ictl_protocol::time::format_utc(at);
        self.last_resign = Some(match &error {
            None => format!("{when} 成功"),
            Some(e) => format!("{when} 失败：{e}"),
        });
        self.resign_result = Some(ResignRecord { at, error });
    }

    /// Latest resign outcome formatted in the active language.
    pub(crate) fn last_resign_text(&self) -> Option<String> {
        self.resign_result.as_ref().map(ResignRecord::display_text).or_else(|| self.last_resign.clone())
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
        tokio::task::spawn_blocking(move || snapshot.try_save(&path)).await.map_err(std::io::Error::other)?
    }

    pub(crate) fn screen_size_for(&self, udid: Option<&str>) -> Option<ictl_device::ScreenSize> {
        self.screen_for(udid).map(|s| ictl_device::ScreenSize { width: s.width, height: s.height })
    }

    pub(crate) fn record_screen_size(&mut self, udid: &str, size: ictl_device::ScreenSize) -> bool {
        self.record_screen(udid, ictl_protocol::ScreenSize { width: size.width, height: size.height })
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
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV)) => {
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
