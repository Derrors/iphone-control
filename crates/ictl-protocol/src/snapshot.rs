//! Typed wire DTOs for the daemon status snapshot (`Request::Daemon`) and its device/state payloads.
//!
//! Kept in `ictl-protocol` so `ictl-mcp`, `ictl-viewer`, `ictl-update`, and CLI commands can decode
//! daemon snapshots without depending on `ictl-daemon` or the iOS device stack.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use ictl_types::{DeviceInfo, DisplayGeometry, Link, ScreenSize};
use serde::{Deserialize, Deserializer, Serialize};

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

/// One WDA re-signing result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResignRecord {
    /// Finish time (Unix seconds)
    pub at: u64,
    /// Failure detail; `None` on success
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ResignRecord {
    /// Formats this resign record in the active reader language and local time zone.
    pub fn display_text(&self) -> String {
        let when = crate::time::format_local(self.at);
        match &self.error {
            None => ictl_l10n::trf!("{when} 成功", "{when} succeeded"),
            Some(e) => ictl_l10n::trf!("{when} 失败：{e}", "{when} failed: {e}"),
        }
    }
}

/// Read-only wire projection of persisted daemon state mirrored in [`DaemonSnapshot::persisted`].
///
/// Only fields consumed by external clients (CLI `status` / `setup` / `guide` and the web viewer)
/// cross the control socket; daemon-internal `state.json` fields (`team_id`, `selected_udid`,
/// `wifi_blocked`, `detached_wda`, `detached_wdas`, `loopback_wdas`, `tunnel_wdas`, `button_ways`)
/// remain private to `ictl-daemon`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedView {
    pub wda_bundle: Option<String>,
    /// Profile expiry (Unix seconds)
    pub profile_expires: Option<u64>,
    /// Legacy portrait screen size (retained to decode snapshots from older daemons and fallback-only states;
    /// omitted on the wire when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<ScreenSize>,
    /// Legacy screen UDID (retained to decode snapshots from older daemons; no longer populated by current daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_udid: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub screens: BTreeMap<String, ScreenSize>,
    /// Legacy formatted resign string (retained to decode snapshots from older daemons or unparseable legacy strings;
    /// omitted on the wire when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_resign: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resign_result: Option<ResignRecord>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub wifi_udids: BTreeSet<String>,
}

/// Looks up the recorded screen size for `udid` from per-device `screens` or legacy `screen`/`screen_udid`.
///
/// Shared by [`PersistedView::screen_for`] and daemon-side `Persisted::screen_for` so both follow identical
/// matching rules without flattening structs on disk.
pub fn screen_for_fields(
    screens: &BTreeMap<String, ScreenSize>,
    screen: Option<ScreenSize>,
    screen_udid: Option<&str>,
    udid: Option<&str>,
) -> Option<ScreenSize> {
    if let Some(u) = udid
        && let Some(s) = screens.iter().find(|(k, _)| k.eq_ignore_ascii_case(u)).map(|(_, s)| *s)
    {
        return Some(s);
    }
    let same = match (screen_udid, udid) {
        (Some(s), Some(u)) => s.eq_ignore_ascii_case(u),
        (Some(_), None) => false,
        (None, _) => true,
    };
    screen.filter(|_| same)
}

impl PersistedView {
    /// Recorded screen size for `udid`.
    pub fn screen_for(&self, udid: Option<&str>) -> Option<ScreenSize> {
        screen_for_fields(&self.screens, self.screen, self.screen_udid.as_deref(), udid)
    }

    /// Case-insensitive check for whether `udid` has Wi-Fi control enabled.
    pub fn wifi_enabled(&self, udid: &str) -> bool {
        self.wifi_udids.iter().any(|u| u.eq_ignore_ascii_case(udid))
    }

    /// Latest resign outcome formatted in the active language.
    pub fn last_resign_text(&self) -> Option<String> {
        self.resign_result.as_ref().map(ResignRecord::display_text).or_else(|| self.last_resign.clone())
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
    /// Remaining profile lifetime, falling back to `fallback_expires` (from `state.json`) only when
    /// the on-device profile could not be checked.
    pub fn left_with_fallback(&self, fallback_expires: Option<u64>) -> Option<Duration> {
        match self {
            Self::Expires(e) => left_until(*e),
            Self::Missing => None,
            Self::NotChecked | Self::Unknown(_) => fallback_expires.and_then(left_until),
        }
    }

    /// Remaining profile lifetime using [`PersistedView::profile_expires`] as the fallback.
    pub fn left(&self, persisted: &PersistedView) -> Option<Duration> {
        self.left_with_fallback(persisted.profile_expires)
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
    pub persisted: PersistedView,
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
    persisted: PersistedView,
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
            persisted: PersistedView::default(),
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

    /// Captured verbatim from pre-E1-a `c97ee09` (`DaemonSnapshot` with full `Persisted` on the wire).
    const PRE_E1A_SNAPSHOT_JSON: &str = r#"{"version":"0.3.8","pid":4242,"state":{"state":"ready"},"device":{"udid":"PHONE-UDID-1","name":"iPhone","product_type":"iPhone16,2","product_version":"27.2.1"},"link":"usb","endpoint_id":"usb:1","devices":[{"udid":"PHONE-UDID-1","name":"iPhone","product_type":"iPhone16,2","product_version":"27.2.1"}],"display":null,"pinned":"PHONE-UDID-1","pinned_by_env":false,"persisted":{"team_id":"TEAM123456","wda_bundle":"com.example.WebDriverAgentRunner.xctrunner","profile_expires":1800000000,"screen":{"width":430.0,"height":932.0},"screen_udid":"PHONE-UDID-1","screens":{"PAD-UDID-2":{"width":768.0,"height":1024.0},"PHONE-UDID-1":{"width":430.0,"height":932.0}},"last_resign":"2026-12-06 10:00:00 成功","resign_result":{"at":1796551200},"selected_udid":"PHONE-UDID-1","wifi_udids":["PAD-UDID-2","PHONE-UDID-1"],"wifi_blocked":["BLOCKED-UDID"],"detached_wda":{"udid":"PAD-UDID-2","pid":4321},"detached_wdas":{"PAD-UDID-2":4321,"PHONE-UDID-1":1234},"loopback_wdas":{"PHONE-UDID-1":1234},"tunnel_wdas":{"PAD-UDID-2":[4321,"fd00::2"]},"button_ways":{"PHONE-UDID-1":{"home_via_xctest":true,"lock_via_wda":true}}},"device_profile":{"Expires":1800000000},"native":true,"auto_unlock":true,"unlock_disabled":false,"notify_configured":true,"log_tail":["State: Ready"],"task_opening":0,"no_auto":false,"no_switch":false}"#;

    #[test]
    fn new_client_reads_pre_e1a_daemon_snapshot_fixture() {
        let snap: DaemonSnapshot = serde_json::from_str(PRE_E1A_SNAPSHOT_JSON).unwrap();
        assert_eq!(snap.version.as_deref(), Some("0.3.8"));
        assert_eq!(snap.pinned.as_deref(), Some("PHONE-UDID-1"));
        assert_eq!(snap.persisted.wda_bundle.as_deref(), Some("com.example.WebDriverAgentRunner.xctrunner"));
        assert_eq!(snap.persisted.profile_expires, Some(1_800_000_000));
        assert_eq!(snap.persisted.screen, Some(ScreenSize { width: 430.0, height: 932.0 }));
        assert_eq!(snap.persisted.screen_udid.as_deref(), Some("PHONE-UDID-1"));
        assert_eq!(snap.persisted.screen_for(Some("pad-udid-2")), Some(ScreenSize { width: 768.0, height: 1024.0 }));
        assert_eq!(snap.persisted.screen_for(None), None);
        assert_eq!(snap.persisted.last_resign.as_deref(), Some("2026-12-06 10:00:00 成功"));
        assert_eq!(snap.persisted.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
        assert!(snap.persisted.wifi_enabled("phone-udid-1"));
        assert!(snap.persisted.wifi_enabled("PAD-UDID-2"));
        assert!(!snap.persisted.wifi_enabled("BLOCKED-UDID"));
        assert!(snap.device_profile.left(&snap.persisted).is_some());
    }

    #[test]
    fn persisted_view_last_resign_text_prefers_structured_record_over_legacy() {
        use ictl_l10n::{Lang, with_lang};

        let at = 1_796_551_200;
        let when = crate::time::format_local(at);
        let both = PersistedView {
            last_resign: Some("legacy-stale-string".into()),
            resign_result: Some(ResignRecord { at, error: None }),
            ..Default::default()
        };
        assert_eq!(with_lang(Lang::En, || both.last_resign_text()), Some(format!("{when} succeeded")));
        assert_eq!(with_lang(Lang::Zh, || both.last_resign_text()), Some(format!("{when} 成功")));

        let err_both = PersistedView {
            last_resign: Some("legacy-stale-string".into()),
            resign_result: Some(ResignRecord { at, error: Some("boom".into()) }),
            ..Default::default()
        };
        assert_eq!(with_lang(Lang::En, || err_both.last_resign_text()), Some(format!("{when} failed: boom")));

        let legacy_only =
            PersistedView { last_resign: Some("2026-11-07 01:11:54 成功".into()), ..Default::default() };
        assert_eq!(with_lang(Lang::En, || legacy_only.last_resign_text()).as_deref(), Some("2026-11-07 01:11:54 成功"));
        assert_eq!(PersistedView::default().last_resign_text(), None);
    }

    /// Verifies both directions of mixed-version coexistence during rolling updates:
    /// 1) A legacy pre-E1-a client (old `Persisted` schema) decodes snapshots emitted by the new daemon, and
    /// 2) None of the daemon-internal `state.json` fields appear on the wire under `"persisted"`.
    #[test]
    fn old_client_reads_new_daemon_snapshot_and_internal_fields_stay_off_wire() {
        #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
        struct LegacyButtonWays {
            #[serde(default)]
            home_via_xctest: bool,
            #[serde(default)]
            lock_via_wda: bool,
        }
        #[derive(Debug, PartialEq, Eq, Deserialize)]
        struct LegacyDetachedWda {
            udid: String,
            pid: u64,
        }
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct LegacyPersisted {
            team_id: Option<String>,
            wda_bundle: Option<String>,
            profile_expires: Option<u64>,
            screen: Option<ScreenSize>,
            screen_udid: Option<String>,
            screens: BTreeMap<String, ScreenSize>,
            last_resign: Option<String>,
            resign_result: Option<ResignRecord>,
            selected_udid: Option<String>,
            wifi_udids: BTreeSet<String>,
            wifi_blocked: BTreeSet<String>,
            detached_wda: Option<LegacyDetachedWda>,
            detached_wdas: BTreeMap<String, u64>,
            loopback_wdas: BTreeMap<String, u64>,
            tunnel_wdas: BTreeMap<String, (u64, std::net::IpAddr)>,
            button_ways: BTreeMap<String, LegacyButtonWays>,
        }
        #[derive(Debug, Deserialize)]
        struct LegacySnapshot {
            persisted: LegacyPersisted,
        }

        // First sanity-check that LegacySnapshot faithfully decodes the genuine pre-E1-a fixture with all 16 fields.
        let pre: LegacySnapshot = serde_json::from_str(PRE_E1A_SNAPSHOT_JSON).unwrap();
        assert_eq!(pre.persisted.team_id.as_deref(), Some("TEAM123456"));
        assert_eq!(pre.persisted.selected_udid.as_deref(), Some("PHONE-UDID-1"));
        assert!(pre.persisted.wifi_blocked.contains("BLOCKED-UDID"));
        assert_eq!(pre.persisted.detached_wda, Some(LegacyDetachedWda { udid: "PAD-UDID-2".into(), pid: 4321 }));
        assert_eq!(pre.persisted.detached_wdas.get("PHONE-UDID-1"), Some(&1234));
        assert_eq!(pre.persisted.loopback_wdas.get("PHONE-UDID-1"), Some(&1234));
        assert!(pre.persisted.tunnel_wdas.contains_key("PAD-UDID-2"));
        assert_eq!(
            pre.persisted.button_ways.get("PHONE-UDID-1"),
            Some(&LegacyButtonWays { home_via_xctest: true, lock_via_wda: true })
        );

        // Now decode the pre-E1-a fixture into the new snapshot and re-emit as a new daemon would.
        let new_snap: DaemonSnapshot = serde_json::from_str(PRE_E1A_SNAPSHOT_JSON).unwrap();
        let wire_json = serde_json::to_string(&new_snap).unwrap();
        let wire_val: serde_json::Value = serde_json::from_str(&wire_json).unwrap();
        let wire_persisted = wire_val["persisted"].as_object().expect("wire snapshot keeps `persisted` key");

        // Internal daemon-only fields must never appear on the wire.
        for internal in [
            "team_id",
            "selected_udid",
            "wifi_blocked",
            "detached_wda",
            "detached_wdas",
            "loopback_wdas",
            "tunnel_wdas",
            "button_ways",
        ] {
            assert!(!wire_persisted.contains_key(internal), "internal field `{internal}` leaked on wire: {wire_val}");
        }

        // Old viewer / CLI binary reading the new daemon's JSON succeeds and gets every field it reads.
        let legacy_read: LegacySnapshot = serde_json::from_str(&wire_json).unwrap();
        assert_eq!(legacy_read.persisted.wda_bundle.as_deref(), Some("com.example.WebDriverAgentRunner.xctrunner"));
        assert_eq!(legacy_read.persisted.profile_expires, Some(1_800_000_000));
        assert_eq!(legacy_read.persisted.screen, Some(ScreenSize { width: 430.0, height: 932.0 }));
        assert_eq!(legacy_read.persisted.screen_udid.as_deref(), Some("PHONE-UDID-1"));
        assert_eq!(legacy_read.persisted.screens.get("PAD-UDID-2"), Some(&ScreenSize { width: 768.0, height: 1024.0 }));
        assert_eq!(legacy_read.persisted.last_resign.as_deref(), Some("2026-12-06 10:00:00 成功"));
        assert_eq!(legacy_read.persisted.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
        assert_eq!(
            legacy_read.persisted.wifi_udids,
            BTreeSet::from(["PAD-UDID-2".to_owned(), "PHONE-UDID-1".to_owned()])
        );
        assert!(legacy_read.persisted.team_id.is_none());
        assert!(legacy_read.persisted.selected_udid.is_none());
        assert!(legacy_read.persisted.wifi_blocked.is_empty());
        assert!(legacy_read.persisted.detached_wda.is_none());
        assert!(legacy_read.persisted.detached_wdas.is_empty());
        assert!(legacy_read.persisted.loopback_wdas.is_empty());
        assert!(legacy_read.persisted.tunnel_wdas.is_empty());
        assert!(legacy_read.persisted.button_ways.is_empty());
    }

    #[test]
    fn persisted_view_omits_unset_legacy_keys_and_decodes_in_v0_4_1_shape() {
        /// Exact `PersistedView` definition shipped in `v0.4.1` (`58f63fa`, `crates/ictl-protocol/src/snapshot.rs:228`).
        #[derive(Debug, Default, PartialEq, Deserialize)]
        #[serde(default)]
        struct V041PersistedView {
            wda_bundle: Option<String>,
            profile_expires: Option<u64>,
            screen: Option<ScreenSize>,
            screen_udid: Option<String>,
            screens: BTreeMap<String, ScreenSize>,
            last_resign: Option<String>,
            resign_result: Option<ResignRecord>,
            wifi_udids: BTreeSet<String>,
        }

        let view = PersistedView {
            wda_bundle: Some("com.example.WebDriverAgentRunner.xctrunner".into()),
            profile_expires: Some(1_800_000_000),
            screen: None,
            screen_udid: None,
            screens: BTreeMap::from([("00008130-00000000000000AA".into(), ScreenSize { width: 430.0, height: 932.0 })]),
            last_resign: None,
            resign_result: Some(ResignRecord { at: 1_796_551_200, error: None }),
            wifi_udids: BTreeSet::from(["00008130-00000000000000AA".into()]),
        };
        let encoded = serde_json::to_string(&view).unwrap();
        let val: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let obj = val.as_object().unwrap();
        for omitted in ["screen", "screen_udid", "last_resign"] {
            assert!(!obj.contains_key(omitted), "legacy wire key `{omitted}` should be omitted when None: {val}");
        }

        let decoded: V041PersistedView = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.wda_bundle, view.wda_bundle);
        assert_eq!(decoded.profile_expires, view.profile_expires);
        assert_eq!(decoded.screen, None);
        assert_eq!(decoded.screen_udid, None);
        assert_eq!(decoded.screens, view.screens);
        assert_eq!(decoded.last_resign, None);
        assert_eq!(decoded.resign_result, view.resign_result);
        assert_eq!(decoded.wifi_udids, view.wifi_udids);
    }
}
