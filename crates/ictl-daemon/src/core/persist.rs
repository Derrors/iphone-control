//! 存到 `state.json` 的状态（不含秘密），以及 WDA 签名描述文件还剩多久

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use ictl_protocol::ScreenSize;
pub use ictl_protocol::{DeviceProfile, PersistedView, ResignRecord};

/// Which way the buttons work on a device, learned when one way didn't and the other did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ButtonWays {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home_via_xctest: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_via_wda: bool,
}

/// A background WDA process recorded in `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedWda {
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
pub struct Persisted {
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
}

impl Persisted {
    /// Projects the externally read subset of persisted state for [`ictl_protocol::DaemonSnapshot::persisted`].
    pub fn to_wire(&self) -> PersistedView {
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
    pub fn known_udid(&self, query: &str) -> Option<String> {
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
    pub fn screen_for(&self, udid: Option<&str>) -> Option<ScreenSize> {
        if let Some(u) = udid
            && let Some(s) = self.screens.iter().find(|(k, _)| k.eq_ignore_ascii_case(u)).map(|(_, s)| *s)
        {
            return Some(s);
        }
        let same = match (&self.screen_udid, udid) {
            (Some(s), Some(u)) => s.eq_ignore_ascii_case(u),
            (Some(_), None) => false,
            (None, _) => true,
        };
        self.screen.filter(|_| same)
    }

    /// Records `udid`'s screen size; returns whether anything changed.
    pub fn record_screen(&mut self, udid: &str, size: ScreenSize) -> bool {
        let changed = self.screen != Some(size)
            || self.screen_udid.as_deref() != Some(udid)
            || self.screens.get(udid) != Some(&size);
        self.screen = Some(size);
        self.screen_udid = Some(udid.to_owned());
        self.screens.insert(udid.to_owned(), size);
        changed
    }

    /// How the buttons work on `udid`, as learned so far.
    pub fn ways_for(&self, udid: Option<&str>) -> ButtonWays {
        udid.and_then(|u| self.button_ways.iter().find(|(k, _)| k.eq_ignore_ascii_case(u)).map(|(_, w)| *w))
            .unwrap_or_default()
    }

    /// Changes what is known of `udid`'s buttons with `f`; returns whether anything changed.
    pub fn record_ways(&mut self, udid: &str, f: impl FnOnce(&mut ButtonWays)) -> bool {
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
    pub fn detached_for(&self, udid: &str) -> Option<u64> {
        self.detached_wdas
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(udid))
            .map(|(_, p)| *p)
            .or_else(|| self.detached_wda.as_ref().filter(|d| d.udid.eq_ignore_ascii_case(udid)).map(|d| d.pid))
    }

    /// The background WDA on `udid` that may be attached to again, and what address it listens on.
    pub fn detached_binding(&self, udid: &str) -> Option<(u64, std::net::IpAddr)> {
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
    pub fn detached_all(&self) -> Vec<(String, u64)> {
        let mut all: Vec<_> = self.detached_wdas.iter().map(|(u, p)| (u.clone(), *p)).collect();
        if let Some(d) = &self.detached_wda
            && !all.iter().any(|(u, _)| u.eq_ignore_ascii_case(&d.udid))
        {
            all.push((d.udid.clone(), d.pid));
        }
        all
    }

    /// Records the background WDA launched on `udid`; returns whether anything changed.
    pub fn record_detached(&mut self, udid: &str, pid: u64, address: std::net::IpAddr) -> bool {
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
    pub fn forget_detached(&mut self, udid: &str, pid: Option<u64>) -> bool {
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
    pub fn wifi_enabled(&self, udid: &str) -> bool {
        self.wifi_udids.iter().any(|u| u.eq_ignore_ascii_case(udid))
    }

    /// Case-insensitive check for whether `udid` is blocked after a Wi-Fi identity mismatch.
    pub fn wifi_is_blocked(&self, udid: &str) -> bool {
        self.wifi_blocked.iter().any(|u| u.eq_ignore_ascii_case(udid))
    }

    pub fn set_wifi(&mut self, udid: &str, on: bool) {
        self.wifi_udids.retain(|u| !u.eq_ignore_ascii_case(udid));
        if on {
            self.wifi_udids.insert(udid.to_owned());
        }
        self.wifi_blocked.retain(|u| !u.eq_ignore_ascii_case(udid));
    }

    pub fn block_wifi_udid(&mut self, udid: &str) -> bool {
        if self.wifi_is_blocked(udid) {
            return false;
        }
        let key =
            self.wifi_udids.iter().find(|u| u.eq_ignore_ascii_case(udid)).cloned().unwrap_or_else(|| udid.to_owned());
        self.wifi_blocked.insert(key)
    }

    /// Records the latest resign outcome in both structured and legacy formats.
    pub fn record_resign(&mut self, at: u64, error: Option<String>) {
        let when = ictl_protocol::time::format_utc(at);
        self.last_resign = Some(match &error {
            None => format!("{when} 成功"),
            Some(e) => format!("{when} 失败：{e}"),
        });
        self.resign_result = Some(ResignRecord { at, error });
    }

    /// Latest resign outcome formatted in the active language.
    pub fn last_resign_text(&self) -> Option<String> {
        self.resign_result.as_ref().map(ResignRecord::display_text).or_else(|| self.last_resign.clone())
    }

    /// Remaining lifetime of the last signed profile, if known.
    pub fn profile_left(&self) -> Option<Duration> {
        let at = self.profile_expires?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(Duration::from_secs(at.saturating_sub(now)))
    }

    /// Atomically persists `self` as pretty JSON to an existing directory with `0o600` permissions.
    pub fn try_save(&self, path: &Path) -> std::io::Result<()> {
        let data = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        ictl_fs::write_atomic_path_existing(path, &data, 0o600)
    }
}

/// Daemon-local persistence and screen-size adapter methods for [`Persisted`].
pub(crate) trait PersistedIo: Sized {
    fn load(path: &Path) -> Self;
    async fn save_async(&self, path: std::path::PathBuf);
    async fn try_save_async(&self, path: std::path::PathBuf) -> std::io::Result<()>;
    fn screen_size_for(&self, udid: Option<&str>) -> Option<ictl_device::ScreenSize>;
    fn record_screen_size(&mut self, udid: &str, size: ictl_device::ScreenSize) -> bool;
}

impl PersistedIo for Persisted {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else { return Self::default() };
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            // 损坏时按空状态启动（会显示「WDA 还没签名」），但要留痕
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "state.json 解析失败，按空状态启动：{e}",
                    "Parsing state.json failed, starting with an empty state: {e}"
                )
            );
            Self::default()
        })
    }

    async fn save_async(&self, path: std::path::PathBuf) {
        if let Err(e) = self.try_save_async(path).await {
            tracing::warn!("{}", ictl_l10n::log_trf!("保存 state.json 失败：{e}", "Saving state.json failed: {e}"));
        }
    }

    async fn try_save_async(&self, path: std::path::PathBuf) -> std::io::Result<()> {
        let snapshot = self.clone();
        tokio::task::spawn_blocking(move || snapshot.try_save(&path)).await.map_err(std::io::Error::other)?
    }

    fn screen_size_for(&self, udid: Option<&str>) -> Option<ictl_device::ScreenSize> {
        self.screen_for(udid).map(|s| ictl_device::ScreenSize { width: s.width, height: s.height })
    }

    fn record_screen_size(&mut self, udid: &str, size: ictl_device::ScreenSize) -> bool {
        self.record_screen(udid, ictl_protocol::ScreenSize { width: size.width, height: size.height })
    }
}

/// 从手机上的描述文件（原始内容）里挑 WDA 的：app-id 是「团队 ID.WDA Bundle ID」（不知道团队 ID 时只看 Bundle ID）、
/// 设备列表里有这台手机，取最晚到期的那份。装过几次会留下几份，旧的过期了也还在
pub fn wda_profile(profiles: &[Vec<u8>], team: Option<&str>, bundle: &str, udid: &str) -> Option<ictl_sign::Profile> {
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

pub fn wda_profile_expiry(profiles: &[Vec<u8>], team: Option<&str>, bundle: &str, udid: &str) -> Option<SystemTime> {
    wda_profile(profiles, team, bundle, udid).map(|p| p.expires)
}
