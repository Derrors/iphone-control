//! Typed wire DTOs for the daemon status snapshot (`Request::Daemon`) and its device/state payloads.
//!
//! Kept in `ictl-protocol` so `ictl-mcp`, `ictl-viewer`, `ictl-update`, and CLI commands can decode
//! daemon snapshots without depending on `ictl-daemon` or the iOS device stack.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

/// Device link type reported by usbmuxd or Wi-Fi discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Usb,
    Wifi,
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
        })
    }
}

/// Screen dimensions in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenSize {
    pub width: f64,
    pub height: f64,
}

impl ScreenSize {
    /// Returns the portrait orientation `(min, max)`.
    pub fn portrait(self) -> Self {
        if self.width <= self.height { self } else { Self { width: self.height, height: self.width } }
    }
}

/// Basic device metadata read from lockdown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: String,
    pub product_type: String,
    pub product_version: String,
}

impl DeviceInfo {
    /// iOS major version, or `0` if unparseable.
    pub fn major_version(&self) -> u32 {
        self.product_version.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0)
    }
}

/// Device state machine state (`docs/architecture.md §3`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeviceState {
    /// usbmuxd / discovery sees no phone
    #[default]
    Absent,
    /// No pairing record; user must tap "Trust" (`iphone-control setup`)
    NeedsTrust,
    DeveloperModeOff,
    /// Locked before first unlock (BFU); tunnel cannot open until unlocked manually
    NeedsUnlock,
    /// WDA not signed and installed yet (`iphone-control sign`)
    NeedsSigning,
    /// Opening tunnel, mounting DDI, starting WDA, or backing off after a failure
    WdaStarting {
        last_error: Option<String>,
    },
    /// First UI Automation launch after reboot; waiting for passcode prompt on phone
    NeedsAutomationPin,
    /// Native control (iOS 27+ without WDA): mounting DDI / connecting AX, or backing off
    Preparing {
        last_error: Option<String>,
    },
    Ready,
    /// Another instance holds this device's lease (`docs/dev/multi-instance-plan.md 4.1`)
    ClaimedElsewhere {
        by: String,
    },
    /// The default instance beside named instances controls only an explicitly selected device
    NeedsSelection,
    /// A future state emitted by a newer daemon that this client does not recognize yet
    #[serde(other)]
    Unknown,
}

impl DeviceState {
    pub fn describe(&self) -> String {
        match self {
            Self::Absent => ictl_l10n::tr!("手机未连接", "Phone not connected").into(),
            Self::NeedsTrust => ictl_l10n::tr!(
                "未配对：运行 iphone-control setup，在手机上点「信任」",
                "Not paired: run iphone-control setup and tap “Trust” on the phone"
            )
            .into(),
            Self::DeveloperModeOff => {
                ictl_l10n::tr!("开发者模式未打开：运行 iphone-control setup", "Developer Mode is off: run iphone-control setup")
                    .into()
            }
            Self::NeedsUnlock => {
                ictl_l10n::tr!("手机锁屏，隧道建不起来：请解锁手机", "The phone is locked, the tunnel can't be opened: unlock the phone")
                    .into()
            }
            Self::NeedsSigning => {
                ictl_l10n::tr!("WDA 还没签名安装：运行 iphone-control sign", "WDA not signed and installed yet: run iphone-control sign")
                    .into()
            }
            Self::WdaStarting { last_error: None } => ictl_l10n::tr!("正在启动 WDA", "Starting WDA").into(),
            Self::WdaStarting { last_error: Some(e) } => {
                ictl_l10n::trf!("WDA 启动失败，稍后重试：{e}", "WDA failed to start, retrying later: {e}")
            }
            Self::NeedsAutomationPin => ictl_l10n::tr!(
                "WDA 卡在手机上的「Enable UI Automation」密码框：请在手机上输入锁屏密码",
                "WDA is stuck at the “Enable UI Automation” passcode prompt on the phone: enter the passcode on the phone"
            )
            .into(),
            Self::Preparing { last_error: None } => ictl_l10n::tr!(
                "正在准备手机（挂载开发者镜像、连接无障碍服务）",
                "Preparing the phone (mounting the developer disk image, connecting to the accessibility service)"
            )
            .into(),
            Self::Preparing { last_error: Some(e) } => {
                ictl_l10n::trf!("准备手机失败，稍后重试：{e}", "Preparing the phone failed, retrying later: {e}")
            }
            Self::Ready => ictl_l10n::tr!("就绪", "Ready").into(),
            Self::ClaimedElsewhere { by } => ictl_l10n::trf!(
                "这台设备由实例 {by} 控制：本实例不碰它，它放开后自动接手",
                "This device is controlled by the instance {by}: this instance leaves it alone and takes over once it is let go"
            ),
            Self::NeedsSelection => ictl_l10n::tr!(
                "有命名实例时默认实例只控制选定的那台，还没选：用 iphone-control select <UDID> 选一台（别的实例的设备除外）",
                "With named instances the default instance only controls the device selected for it, and none is: choose one with iphone-control select <UDID> (not another instance's)"
            )
            .into(),
            Self::Unknown => ictl_l10n::tr!("未知状态（请升级客户端）", "Unknown state (upgrade client)").into(),
        }
    }
}

/// Logical points measured on this connection. A different id invalidates queued coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    pub id: String,
    pub width: f64,
    pub height: f64,
    pub rotation: u16,
}

/// Why this instance can't switch to a device: who owns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Elsewhere {
    /// Another instance controls it now (its lease)
    Controlled(String),
    /// Registered to (or being added as) a named instance that doesn't control it now
    Registered(String),
}

impl Elsewhere {
    /// For a device line, without brackets.
    pub fn describe(&self) -> String {
        match self {
            Self::Controlled(n) => ictl_l10n::trf!("由实例 {n} 控制", "controlled by the instance {n}"),
            Self::Registered(n) => ictl_l10n::trf!("登记给了实例 {n}", "registered to the instance {n}"),
        }
    }
}

/// Which daemon instance answered (`docs/dev/multi-instance-plan.md 3.2, 4.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceIdentity {
    /// `default` or the instance's name
    pub name: String,
    /// [`crate::instance::DEFAULT_ID`] or the id `instance add` gave it
    pub id: String,
    pub data_dir: PathBuf,
    /// The data root every instance shares
    pub root: PathBuf,
    /// The instance registry it reads
    #[serde(default)]
    pub registry: PathBuf,
    pub socket: PathBuf,
    /// New at every start: a token made with an earlier start's generation is never taken
    pub boot_id: String,
    /// Moves on with every selection written
    pub selection_generation: u64,
}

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

/// One WDA re-signing result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResignRecord {
    /// Finish time (Unix seconds)
    pub at: u64,
    /// Failure detail; `None` on success
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Non-secret daemon state persisted to `state.json` and mirrored in [`DaemonSnapshot`].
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
        let when = crate::time::format_utc(at);
        self.last_resign = Some(match &error {
            None => format!("{when} 成功"),
            Some(e) => format!("{when} 失败：{e}"),
        });
        self.resign_result = Some(ResignRecord { at, error });
    }

    /// Latest resign outcome formatted in the active language.
    pub fn last_resign_text(&self) -> Option<String> {
        let Some(r) = &self.resign_result else { return self.last_resign.clone() };
        let when = crate::time::format_local(r.at);
        Some(match &r.error {
            None => ictl_l10n::trf!("{when} 成功", "{when} succeeded"),
            Some(e) => ictl_l10n::trf!("{when} 失败：{e}", "{when} failed: {e}"),
        })
    }

    /// Remaining lifetime of the last signed profile, if known.
    pub fn profile_left(&self) -> Option<Duration> {
        self.profile_expires.and_then(left_until)
    }

    /// Atomically persists `self` as pretty JSON to an existing directory with `0o600` permissions.
    pub fn try_save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let data = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        ictl_fs::write_atomic_path_existing(path, &data, 0o600)
    }
}

fn left_until(at: u64) -> Option<Duration> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(at.saturating_sub(now)))
}

/// Provisioning profile status on the currently connected device.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum DeviceProfile {
    #[default]
    NotChecked,
    Unknown(String),
    Missing,
    Expires(u64),
}

impl DeviceProfile {
    pub fn left(&self, persisted: &Persisted) -> Option<Duration> {
        match self {
            Self::Expires(e) => left_until(*e),
            Self::Missing => None,
            Self::NotChecked | Self::Unknown(_) => persisted.profile_left(),
        }
    }
}

/// Three-state wire representation of optional JSON fields during deserialization so clients can distinguish a
/// legacy daemon that omitted `endpoint_id` and all handoff keys from a handoff-aware daemon reporting explicit
/// `null` values (e.g. `"endpoint_id": null` or `"handoff": null`).
#[derive(Debug, Default)]
enum WireField<T> {
    #[default]
    Missing,
    Null,
    Present(T),
}

impl<T> WireField<T> {
    fn is_present_key(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    fn into_option(self) -> Option<T> {
        match self {
            Self::Present(v) => Some(v),
            Self::Missing | Self::Null => None,
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for WireField<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            Some(v) => Ok(Self::Present(v)),
            None => Ok(Self::Null),
        }
    }
}

/// Typed snapshot returned as JSON in `Response::Text` for [`crate::Request::Daemon`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct DaemonSnapshot {
    /// Older daemons do not report process identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<bool>,
    pub state: DeviceState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
    pub device: Option<DeviceInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    /// Unique across reattachments and daemon restarts. Serialized as `null` while absent or changing routes.
    pub endpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Link>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_issue: Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub links: HashMap<String, Vec<Link>>,
    pub devices: Vec<DeviceInfo>,
    pub display: Option<DisplayGeometry>,
    pub pinned: Option<String>,
    pub pinned_by_env: bool,
    pub persisted: Persisted,
    pub device_profile: DeviceProfile,
    pub native: bool,
    pub auto_unlock: bool,
    pub unlock_disabled: bool,
    pub notify_configured: bool,
    pub log_tail: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<InstanceIdentity>,
    pub task_opening: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub elsewhere: BTreeMap<String, Elsewhere>,
    pub no_auto: bool,
    pub no_switch: bool,
    /// True only when deserialized from a legacy pre-handoff JSON snapshot that omitted `endpoint_id`
    /// as well as all handoff metadata (`link`, `links`, `handoff`, `connection_issue`).
    #[serde(skip)]
    pub legacy_without_handoff: bool,
}

#[derive(Deserialize)]
#[serde(default)]
struct WireDaemonSnapshot {
    version: Option<String>,
    pid: Option<u32>,
    maintenance: Option<bool>,
    state: DeviceState,
    state_reason: Option<String>,
    device: Option<DeviceInfo>,
    link: WireField<Link>,
    endpoint_id: WireField<String>,
    handoff: WireField<Link>,
    connection_issue: WireField<String>,
    links: WireField<HashMap<String, Vec<Link>>>,
    devices: Vec<DeviceInfo>,
    display: Option<DisplayGeometry>,
    pinned: Option<String>,
    pinned_by_env: bool,
    persisted: Persisted,
    device_profile: DeviceProfile,
    native: bool,
    auto_unlock: bool,
    unlock_disabled: bool,
    notify_configured: bool,
    log_tail: Vec<String>,
    instance: Option<InstanceIdentity>,
    task_opening: usize,
    elsewhere: BTreeMap<String, Elsewhere>,
    no_auto: bool,
    no_switch: bool,
}

impl Default for WireDaemonSnapshot {
    fn default() -> Self {
        Self {
            version: None,
            pid: None,
            maintenance: None,
            state: DeviceState::default(),
            state_reason: None,
            device: None,
            link: WireField::Missing,
            endpoint_id: WireField::Missing,
            handoff: WireField::Missing,
            connection_issue: WireField::Missing,
            links: WireField::Missing,
            devices: Vec::new(),
            display: None,
            pinned: None,
            pinned_by_env: false,
            persisted: Persisted::default(),
            device_profile: DeviceProfile::default(),
            native: false,
            auto_unlock: false,
            unlock_disabled: false,
            notify_configured: false,
            log_tail: Vec::new(),
            instance: None,
            task_opening: 0,
            elsewhere: BTreeMap::new(),
            no_auto: false,
            no_switch: false,
        }
    }
}

impl<'de> Deserialize<'de> for DaemonSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = WireDaemonSnapshot::deserialize(deserializer)?;
        let handoff_aware = w.endpoint_id.is_present_key()
            || w.link.is_present_key()
            || w.links.is_present_key()
            || w.handoff.is_present_key()
            || w.connection_issue.is_present_key();
        Ok(Self {
            version: w.version,
            pid: w.pid,
            maintenance: w.maintenance,
            state: w.state,
            state_reason: w.state_reason,
            device: w.device,
            link: w.link.into_option(),
            endpoint_id: w.endpoint_id.into_option(),
            handoff: w.handoff.into_option(),
            connection_issue: w.connection_issue.into_option(),
            links: w.links.into_option().unwrap_or_default(),
            devices: w.devices,
            display: w.display,
            pinned: w.pinned,
            pinned_by_env: w.pinned_by_env,
            persisted: w.persisted,
            device_profile: w.device_profile,
            native: w.native,
            auto_unlock: w.auto_unlock,
            unlock_disabled: w.unlock_disabled,
            notify_configured: w.notify_configured,
            log_tail: w.log_tail,
            instance: w.instance,
            task_opening: w.task_opening,
            elsewhere: w.elsewhere,
            no_auto: w.no_auto,
            no_switch: w.no_switch,
            legacy_without_handoff: !handoff_aware,
        })
    }
}

/// Outcome of inspecting a snapshot's attachment endpoint for MCP preflight checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentEndpoint<'a> {
    /// Live attachment endpoint identity reported by a handoff-aware daemon.
    Live(&'a str),
    /// Legacy pre-handoff daemon snapshot: no `endpoint_id` and no handoff fields present.
    Legacy,
    /// Handoff-aware daemon whose attachment is currently unavailable (`endpoint_id` null, empty, or omitted alongside handoff fields).
    Unavailable,
}

impl DaemonSnapshot {
    /// Human-readable description of the daemon's state.
    pub fn state_describe(&self) -> String {
        self.state.describe()
    }

    /// Distinguishes a live endpoint, a legacy pre-handoff daemon, and an unavailable attachment.
    pub fn attachment_endpoint(&self) -> AttachmentEndpoint<'_> {
        match self.endpoint_id.as_deref() {
            Some(ep) if !ep.is_empty() => AttachmentEndpoint::Live(ep),
            None if self.legacy_without_handoff => AttachmentEndpoint::Legacy,
            _ => AttachmentEndpoint::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_snapshot_distinguishes_legacy_missing_vs_explicit_null_endpoint() {
        let legacy: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"}}"#).unwrap();
        assert_eq!(legacy.device.as_ref().unwrap().udid, "A");
        assert_eq!(legacy.attachment_endpoint(), AttachmentEndpoint::Legacy);

        let live: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"},"endpoint_id":"usb:1"}"#).unwrap();
        assert_eq!(live.attachment_endpoint(), AttachmentEndpoint::Live("usb:1"));

        let null_ep: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"},"endpoint_id":null}"#).unwrap();
        assert_eq!(null_ep.attachment_endpoint(), AttachmentEndpoint::Unavailable);

        let empty_ep: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"},"endpoint_id":""}"#).unwrap();
        assert_eq!(empty_ep.attachment_endpoint(), AttachmentEndpoint::Unavailable);

        let early_handoff: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"},"handoff":"usb"}"#).unwrap();
        assert_eq!(early_handoff.attachment_endpoint(), AttachmentEndpoint::Unavailable);

        let with_links: DaemonSnapshot = serde_json::from_str(r#"{"device":{"udid":"A"},"links":{}}"#).unwrap();
        assert_eq!(with_links.attachment_endpoint(), AttachmentEndpoint::Unavailable);

        for explicit_null in [
            r#"{"device":{"udid":"A"},"handoff":null}"#,
            r#"{"device":{"udid":"A"},"link":null}"#,
            r#"{"device":{"udid":"A"},"links":null}"#,
            r#"{"device":{"udid":"A"},"connection_issue":null}"#,
        ] {
            let snap: DaemonSnapshot = serde_json::from_str(explicit_null).unwrap();
            assert_eq!(snap.attachment_endpoint(), AttachmentEndpoint::Unavailable, "{explicit_null}");
        }
    }

    #[test]
    fn daemon_snapshot_serializes_null_endpoint_id_for_wire_compatibility() {
        let snap = DaemonSnapshot::default();
        let v: serde_json::Value = serde_json::to_value(&snap).unwrap();
        assert!(v.as_object().unwrap().contains_key("endpoint_id"));
        assert!(v["endpoint_id"].is_null());
        let roundtrip: DaemonSnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(roundtrip.attachment_endpoint(), AttachmentEndpoint::Unavailable);
    }
}
