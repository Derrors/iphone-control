//! 守护进程配置：全部来自环境变量（服务从 ~/.config/iphone-control/env 读入，手动运行时由 shell 给），都有默认值。秘密只放文件，不放环境变量以外的地方。

use std::path::{Path, PathBuf};
use std::time::Duration;

use ictl_device::ScreenSize;

/// The anchor and registry of this host's instances. An anchor that can't be read is checked again, as an error,
/// before a daemon starts ([`Config::check_instance`])
#[cfg(not(test))]
fn host_registry() -> (Option<crate::instance::Anchor>, PathBuf) {
    let anchor = crate::instance::anchor().ok().flatten();
    let registry = anchor.as_ref().map(|a| a.registry.clone());
    (anchor, registry.unwrap_or_else(|| crate::instance::config_dir().join("instances")))
}

/// Unit tests never see the host's instances
#[cfg(test)]
fn host_registry() -> (Option<crate::instance::Anchor>, PathBuf) {
    (None, std::env::temp_dir().join(format!("ictl-test-no-registry-{}", std::process::id())))
}

#[derive(Debug, Clone)]
pub struct Config {
    /// This instance's own data directory (state, tasks, logs, WDA, developer disk images)
    pub data_dir: PathBuf,
    /// What every instance on this host shares (the Apple ID account, passcodes, auto-unlock's disabled records,
    /// device leases, background-WDA records): the default instance's data directory ([`crate::instance`]). The same
    /// as [`Self::data_dir`] for the default instance
    pub root: PathBuf,
    /// The named instance this is, `None` for the default one ([`crate::instance`])
    pub instance: Option<String>,
    /// This instance's id ([`crate::instance::DEFAULT_ID`] for the default one): a name can be used again, an id isn't
    pub instance_id: String,
    /// The instance registry directory
    pub registry: PathBuf,
    pub socket: PathBuf,
    /// 固定要控制的手机（`IPHONE_UDID`）；None 时可以在运行中选（存在 `state.json` 的 `selected_udid`）。
    /// 都没选是自动选：正在控制的那台一直用到断开，没有正在控制的才取 usbmuxd 列出的第一台
    pub udid: Option<String>,
    /// 未签名的 WDA：默认是数据目录里的 `wda_unsigned_cache`，第一次签名前下载
    pub wda_unsigned: Option<PathBuf>,
    pub ddi_url: String,
    /// 自己从 Xcode 提取的 DDI Restore 目录；设了就不下载，也从不删除里面的文件
    pub ddi_dir: Option<PathBuf>,
    pub anisette_url: Option<String>,
    /// Optional PEM file of custom CA certificate(s) trusted only when talking to a self-hosted HTTPS/WSS anisette
    /// server (`ICTL_ANISETTE_CA`)
    pub anisette_ca: Option<PathBuf>,
    /// WDA 从没连上过时，HID 换算坐标用的屏幕尺寸
    pub screen_fallback: Option<ScreenSize>,
    pub resign_min: Duration,
    pub resign_check: Duration,
    pub session_check: Duration,
    /// 0 表示不提醒
    pub offline_alert: Duration,
    pub wifi_handoff: Duration,
    /// How long an idle HID session (screen media stream) stays open after the last touch (`IPHONE_CONTROL_HID_IDLE_SECS`)
    pub hid_idle: Duration,
    /// CoreDevice HID keepalive media mode on iOS 27+ (`IPHONE_CONTROL_MEDIA_MODE`: `full` default, or `audio_only`)
    pub media_mode: MediaMode,
    /// Per-request reply timeout for iOS 27+ native `remoteAXService` calls (`IPHONE_CONTROL_AX_TIMEOUT_MS`)
    pub ax_request_timeout: Duration,
    /// Native control: a tap by text whose target the last read had goes by that read once the target, asked alone,
    /// and the element on top at the tap point check out (`IPHONE_CONTROL_TAP_KNOWN`, off by default)
    pub tap_known: bool,
    /// AI task guard: pause for human confirmation before tapping, long-pressing, or starting a swipe/drag on a
    /// sensitive payment, deletion, or send button (`IPHONE_CONTROL_GUARD_SENSITIVE`, on by default)
    pub guard_sensitive: bool,
    /// Fail-closed timeout for AI task confirmation prompts (`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`; default 120 s,
    /// `None` when set to `0` to wait indefinitely)
    pub confirm_timeout: Option<Duration>,
    /// Privacy guard policy for sensitive apps, screenshot masking, OTP redaction, and password/OTP input gating (`1A`)
    pub privacy_policy: ictl_tasks::PrivacyPolicy,
    /// Opt-in gate for `iphone_fill_secret` opaque secret handles (`IPHONE_CONTROL_ALLOW_SECRET_HANDLES`, off by default)
    pub allow_secret_handles: bool,
    /// Incoming / active phone call guard (`IPHONE_CONTROL_CALL_GUARD`, on by default): blocks device actions and
    /// pauses AI tasks when `com.apple.InCallService` is frontmost or a top incoming-call banner is detected
    pub call_guard: bool,
    /// Top notification banner guard mode (`IPHONE_CONTROL_BANNER_GUARD`, default `block`): `off`, `block`, or `dismiss`
    pub banner_guard: BannerGuardMode,
    /// Native control: the layout text is typed in as keys, read back and pasted if it doesn't show as typed
    /// (`IPHONE_CONTROL_TYPE_KEYS`); None: all text is pasted
    pub type_keys: Option<KeyLayout>,
    /// Native control (iOS 27+): unconditionally skip pre-paste AX keyboard/focus checks, `IPHONE_CONTROL_TYPE_KEYS`,
    /// and field readback on `type_text` / `replace_text`, sending blind HID paste (or `Cmd+A` + Backspace/paste) with
    /// bounded SpringBoard "Allow Paste" polling (`IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`, off by default)
    pub skip_keyboard_check: bool,
    /// Native control (iOS 27+): merge confirmation of middle passcode digits (`d2..d(len-1)`) in one HID session
    /// during auto-unlock (`IPHONE_CONTROL_UNLOCK_MERGE_DIGITS`, on by default; never used on WDA)
    pub unlock_merge_digits: bool,
    /// Whether this daemon finds and keeps alive the Wi-Fi phones itself (`ICTL_WIFI_DISCOVERY`)
    pub own_wifi_discovery: bool,
    pub notify: NotifyConfig,
    /// iOS 27 及以上怎么控制（`ICTL_IOS_BACKEND`）
    pub ios_backend: IosBackend,
    /// Which display native control screenshots and touches (`IPHONE_CONTROL_DISPLAY`): unset or `auto`, the one in use
    pub display: Option<String>,
    /// When set by [`Config::for_test`], maintenance leases live inside the test's temporary directory instead of
    /// touching the host's `HOME/.local/share/iphone-control/maintenance.lock`.
    #[cfg(test)]
    pub(crate) maintenance_dir: Option<PathBuf>,
}

/// CoreDevice HID keepalive media mode on iOS 27+ (`IPHONE_CONTROL_MEDIA_MODE`): `full` (default) or `audio_only`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaMode {
    #[default]
    Full,
    AudioOnly,
}

impl MediaMode {
    pub fn parse(v: Option<&str>) -> Self {
        let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Full;
        };
        match raw.to_ascii_lowercase().as_str() {
            "full" => Self::Full,
            "audio_only" | "audio-only" => Self::AudioOnly,
            _ => {
                tracing::warn!(
                    "{}={raw} is not a recognized mode (full, audio_only): falling back to full",
                    crate::protocol::env::MEDIA_MODE
                );
                Self::Full
            }
        }
    }
}

/// Top notification banner guard mode (`IPHONE_CONTROL_BANNER_GUARD`): `off`, `block` (default), or `dismiss`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BannerGuardMode {
    Off,
    #[default]
    Block,
    Dismiss,
}

impl BannerGuardMode {
    pub fn parse(v: Option<&str>) -> Self {
        let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Block;
        };
        match raw.to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => Self::Off,
            "block" | "1" | "true" | "yes" | "on" => Self::Block,
            "dismiss" => Self::Dismiss,
            _ => {
                tracing::warn!(
                    "{}={raw} is not a recognized mode (off, block, dismiss): falling back to block",
                    crate::protocol::env::BANNER_GUARD
                );
                Self::Block
            }
        }
    }
}

/// The layout the phone reads a hardware keyboard by (`IPHONE_CONTROL_TYPE_KEYS`): which key gives a character
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLayout {
    Us,
    De,
}

impl KeyLayout {
    pub(crate) fn parse(v: Option<&str>) -> Option<Self> {
        let v = v.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty())?;
        match v.as_str() {
            "us" => Some(Self::Us),
            "de" => Some(Self::De),
            _ => {
                tracing::warn!(
                    "{}={v} is not a layout this knows (us, de): all text is pasted",
                    crate::protocol::env::TYPE_KEYS
                );
                None
            }
        }
    }

    pub(crate) fn keys(self) -> ictl_device::hid::Layout {
        match self {
            Self::Us => ictl_device::hid::us_to_usage,
            Self::De => ictl_device::hid::german_to_usage,
        }
    }
}

/// iOS 27 及以上的手机怎么控制（`ICTL_IOS_BACKEND`）。iOS 26 及以下没有 HID，总是 WDA
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IosBackend {
    /// 原生（默认）
    #[default]
    Auto,
    Native,
    Wda,
}

impl IosBackend {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("wda") => Self::Wda,
            Some("native") => Self::Native,
            _ => Self::Auto,
        }
    }

    /// Whether a phone is driven natively: iOS 27 and later (HID needs `dtuhidd`), unless `ICTL_IOS_BACKEND=wda`
    pub fn drives_natively(self, info: Option<&ictl_device::DeviceInfo>) -> bool {
        self.resolved(info) == Some(Self::Native)
    }

    /// The backend for this device. An unread iOS version can only resolve a forced WDA backend.
    pub(crate) fn resolved(self, info: Option<&ictl_device::DeviceInfo>) -> Option<Self> {
        if self == Self::Wda {
            return Some(Self::Wda);
        }
        match info?.major_version() {
            0 => None,
            1..27 => Some(Self::Wda),
            _ => Some(Self::Native),
        }
    }
}

/// `ICTL_WIFI_DISCOVERY`: `self` finds Wi-Fi phones over Bonjour and holds their heartbeat in this daemon
/// (`ictl_device::discovery`); `usbmuxd` takes the network devices usbmuxd lists. `auto` (the default) is `self` on
/// Linux, whose usbmuxd lists none, and `usbmuxd` on macOS, whose usbmuxd finds them and keeps them alive itself
pub fn own_wifi_discovery(v: Option<&str>) -> bool {
    match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("self") => true,
        Some("usbmuxd") => false,
        _ => !cfg!(target_os = "macos"),
    }
}

/// An on/off setting: on for `1`, `true`, `yes` or `on` (any case), off for anything else and when unset
pub(crate) fn switched_on(v: Option<&str>) -> bool {
    v.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// An on-by-default setting turned off explicitly by `0`, `false`, `no` or `off` (any case)
pub(crate) fn switched_off(v: Option<&str>) -> bool {
    v.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

/// Parses `IPHONE_CONTROL_ALLOW_SECRET_HANDLES`: defaults to `false`; only `1`/`true`/`on`/`yes` (any case) enables
/// it, `0`/`false`/`off`/`no` silently keeps it off, and any other non-empty value logs a warning and fails closed.
pub(crate) fn parse_allow_secret_handles(v: Option<&str>) -> bool {
    let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => {
            tracing::warn!(
                "{}={raw:?} is not a recognized boolean (1/true/on/yes/0/false/off/no): keeping secret handles disabled",
                crate::protocol::env::ALLOW_SECRET_HANDLES
            );
            false
        }
    }
}

#[derive(Clone, Default)]
pub struct NotifyConfig {
    pub tg_bot_token: Option<String>,
    pub tg_chat_id: Option<String>,
    pub bark_server: String,
    pub bark_key: Option<String>,
}

/// Written out (a `{:?}` of the [`Config`] in a log or a panic) without the keys: only whether each is set
impl std::fmt::Debug for NotifyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |v: &Option<String>| if v.is_some() { "<set>" } else { "<unset>" };
        f.debug_struct("NotifyConfig")
            .field("tg_bot_token", &set(&self.tg_bot_token))
            .field("tg_chat_id", &set(&self.tg_chat_id))
            .field("bark_server", &self.bark_server)
            .field("bark_key", &set(&self.bark_key))
            .finish()
    }
}

impl NotifyConfig {
    pub fn any(&self) -> bool {
        (self.tg_bot_token.is_some() && self.tg_chat_id.is_some()) || self.bark_key.is_some()
    }
}

/// 读环境变量，去掉首尾空白，空值当作没设（配置文件里常留着 `KEY=`）
pub fn env(k: &str) -> Option<String> {
    crate::protocol::env::get(k)
}

fn wda_unsigned_cache(data_dir: &Path) -> PathBuf {
    data_dir.join("wda/WDA-unsigned.ipa")
}

/// The legacy passcode moved aside for `name` (a passcode file's name): bound to that device, never another
const LEGACY_STAGED: &str = ".legacy-for-";

/// A UDID as a passcode file's name: letters, digits and dashes only, normalized to upper case (matching
/// `ictl-unlock` and `lease.rs` so mixed-case user input on Linux maps to the same file); anything else replaced
fn passcode_name(udid: &str) -> String {
    udid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_uppercase() } else { '_' }).collect()
}

const MIN_HID_IDLE_SECS: u64 = 10;
const MAX_HID_IDLE_SECS: u64 = 3600;
const MIN_CONFIRM_TIMEOUT_SECS: u64 = 15;
const MAX_CONFIRM_TIMEOUT_SECS: u64 = 3600;
const MIN_AX_TIMEOUT_MS: u64 = 1_000;
const MAX_AX_TIMEOUT_MS: u64 = 60_000;
const MAX_RESIGN_MIN_DAYS: u64 = 3650;
const MIN_RESIGN_CHECK_HOURS: u64 = 1;
const MAX_RESIGN_CHECK_HOURS: u64 = 24 * 365;
const MAX_OFFLINE_ALERT_MIN: u64 = 60 * 24 * 365;
const MAX_WIFI_HANDOFF_SECS: u64 = 86_400 * 365;

/// Converts an integer count of `unit_secs`-sized units into a [`Duration`], clamping `raw` into `min_units..=max_units`
/// so user-configured env vars can never overflow `u64` multiplication or subsequent `Instant + Duration`.
fn scaled_duration(raw: u64, unit_secs: u64, min_units: u64, max_units: u64) -> Duration {
    Duration::from_secs(raw.clamp(min_units, max_units).saturating_mul(unit_secs))
}

/// Parses `IPHONE_CONTROL_HID_IDLE_SECS`: defaults to [`crate::supervise::HID_IDLE`] when unset or invalid,
/// and clamps to `10..=3600` seconds (logging a warning on invalid or out-of-range values).
pub(crate) fn parse_hid_idle_secs(v: Option<&str>) -> Duration {
    let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
        return crate::supervise::HID_IDLE;
    };
    match raw.parse::<u64>() {
        Ok(n) => {
            let clamped = n.clamp(MIN_HID_IDLE_SECS, MAX_HID_IDLE_SECS);
            if clamped != n {
                tracing::warn!(
                    "{}={raw} out of range ({MIN_HID_IDLE_SECS}..={MAX_HID_IDLE_SECS}), clamped to {clamped}s",
                    crate::protocol::env::HID_IDLE_SECS
                );
            }
            Duration::from_secs(clamped)
        }
        Err(_) => {
            tracing::warn!(
                "{}={raw} is not a valid integer, using default {}s",
                crate::protocol::env::HID_IDLE_SECS,
                crate::supervise::HID_IDLE.as_secs()
            );
            crate::supervise::HID_IDLE
        }
    }
}

/// Parses `IPHONE_CONTROL_AX_TIMEOUT_MS`: defaults to [`ictl_ax::session::REQUEST_TIMEOUT`] (4000 ms) when unset or
/// invalid, and clamps to `1000..=60000` ms (logging a warning on invalid or out-of-range values).
pub fn parse_ax_timeout_ms(v: Option<&str>) -> Duration {
    let default = ictl_ax::session::REQUEST_TIMEOUT;
    let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    match raw.parse::<u64>() {
        Ok(n) => {
            let clamped = n.clamp(MIN_AX_TIMEOUT_MS, MAX_AX_TIMEOUT_MS);
            if clamped != n {
                tracing::warn!(
                    "{}={raw} out of range ({MIN_AX_TIMEOUT_MS}..={MAX_AX_TIMEOUT_MS}), clamped to {clamped}ms",
                    crate::protocol::env::AX_TIMEOUT_MS
                );
            }
            Duration::from_millis(clamped)
        }
        Err(_) => {
            tracing::warn!(
                "{}={raw} is not a valid integer, using default {}ms",
                crate::protocol::env::AX_TIMEOUT_MS,
                default.as_millis()
            );
            default
        }
    }
}

/// Parses `IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`: defaults to [`ictl_tasks::DEFAULT_CONFIRM_TIMEOUT`] (120 s) when
/// unset or invalid, returns `None` on `"0"` (wait indefinitely), and clamps positive integers to `15..=3600` seconds
/// (logging a warning on invalid or out-of-range values).
pub(crate) fn parse_confirm_timeout_secs(v: Option<&str>) -> Option<Duration> {
    let default = ictl_tasks::DEFAULT_CONFIRM_TIMEOUT;
    let Some(raw) = v.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(default);
    };
    match raw.parse::<u64>() {
        Ok(0) => None,
        Ok(n) => {
            let clamped = n.clamp(MIN_CONFIRM_TIMEOUT_SECS, MAX_CONFIRM_TIMEOUT_SECS);
            if clamped != n {
                tracing::warn!(
                    "{}={raw} out of range ({MIN_CONFIRM_TIMEOUT_SECS}..={MAX_CONFIRM_TIMEOUT_SECS}), clamped to {clamped}s",
                    crate::protocol::env::CONFIRM_TIMEOUT_SECS
                );
            }
            Some(Duration::from_secs(clamped))
        }
        Err(_) => {
            tracing::warn!(
                "{}={raw} is not a valid integer, using default {}s",
                crate::protocol::env::CONFIRM_TIMEOUT_SECS,
                default.as_secs()
            );
            Some(default)
        }
    }
}

fn env_num<T: std::str::FromStr>(k: &str, default: T) -> T {
    env(k).and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl Config {
    pub fn from_env(data_dir: &Path) -> Self {
        let screen_fallback = match (
            env(crate::protocol::env::SCREEN_W).and_then(|v| v.parse().ok()),
            env(crate::protocol::env::SCREEN_H).and_then(|v| v.parse().ok()),
        ) {
            (Some(width), Some(height)) => Some(ScreenSize { width, height }),
            _ => None,
        };
        let (anchor, default_registry) = host_registry();
        let layout = crate::instance::resolve_layout_with_anchor(data_dir, anchor.as_ref(), default_registry);
        Self {
            data_dir: data_dir.to_owned(),
            root: layout.root,
            instance_id: layout.instance_id,
            instance: layout.instance,
            registry: layout.registry,
            // 实际值由命令行给（--socket / ICTL_SOCKET，见 apps/iphone-control）
            socket: crate::protocol::default_socket(),
            udid: env(crate::protocol::env::UDID),
            wda_unsigned: env(crate::protocol::env::WDA_UNSIGNED).map(PathBuf::from),
            ddi_url: env(crate::protocol::env::DDI_URL).unwrap_or_else(|| ictl_device::ddi::DEFAULT_BASE_URL.into()),
            ddi_dir: env(crate::protocol::env::DDI_DIR).map(PathBuf::from),
            anisette_url: env(crate::protocol::env::ANISETTE_URL),
            anisette_ca: env(crate::protocol::env::ANISETTE_CA).map(PathBuf::from),
            screen_fallback,
            resign_min: scaled_duration(
                env_num(crate::protocol::env::RESIGN_MIN_DAYS, 2u64),
                86400,
                0,
                MAX_RESIGN_MIN_DAYS,
            ),
            resign_check: scaled_duration(
                env_num(crate::protocol::env::RESIGN_CHECK_HOURS, 6u64),
                3600,
                MIN_RESIGN_CHECK_HOURS,
                MAX_RESIGN_CHECK_HOURS,
            ),
            session_check: Duration::from_secs(24 * 3600),
            wifi_handoff: scaled_duration(
                env_num(crate::protocol::env::WIFI_HANDOFF_SECS, 30u64),
                1,
                0,
                MAX_WIFI_HANDOFF_SECS,
            ),
            hid_idle: parse_hid_idle_secs(env(crate::protocol::env::HID_IDLE_SECS).as_deref()),
            media_mode: MediaMode::parse(env(crate::protocol::env::MEDIA_MODE).as_deref()),
            ax_request_timeout: parse_ax_timeout_ms(env(crate::protocol::env::AX_TIMEOUT_MS).as_deref()),
            tap_known: switched_on(env(crate::protocol::env::TAP_KNOWN).as_deref()),
            guard_sensitive: !switched_off(env(crate::protocol::env::GUARD_SENSITIVE).as_deref()),
            confirm_timeout: parse_confirm_timeout_secs(env(crate::protocol::env::CONFIRM_TIMEOUT_SECS).as_deref()),
            privacy_policy: ictl_tasks::PrivacyPolicy::from_raw(
                env(crate::protocol::env::PRIVACY_GUARD).as_deref(),
                env(crate::protocol::env::PROTECTED_APPS).as_deref(),
                env(crate::protocol::env::UNPROTECT_APPS).as_deref(),
            ),
            allow_secret_handles: parse_allow_secret_handles(
                env(crate::protocol::env::ALLOW_SECRET_HANDLES).as_deref(),
            ),
            call_guard: !switched_off(env(crate::protocol::env::CALL_GUARD).as_deref()),
            banner_guard: BannerGuardMode::parse(env(crate::protocol::env::BANNER_GUARD).as_deref()),
            type_keys: KeyLayout::parse(env(crate::protocol::env::TYPE_KEYS).as_deref()),
            skip_keyboard_check: switched_on(env(crate::protocol::env::SKIP_KEYBOARD_CHECK).as_deref()),
            unlock_merge_digits: !switched_off(env(crate::protocol::env::UNLOCK_MERGE_DIGITS).as_deref()),
            // the daemon's own tests never browse the network nor hold a phone's heartbeat
            own_wifi_discovery: !cfg!(test) && own_wifi_discovery(env(crate::protocol::env::WIFI_DISCOVERY).as_deref()),
            offline_alert: scaled_duration(
                env_num(crate::protocol::env::OFFLINE_ALERT_MIN, 10u64),
                60,
                0,
                MAX_OFFLINE_ALERT_MIN,
            ),
            notify: NotifyConfig {
                tg_bot_token: env(crate::protocol::env::TG_BOT_TOKEN),
                tg_chat_id: env(crate::protocol::env::TG_CHAT_ID),
                bark_server: env(crate::protocol::env::BARK_SERVER).unwrap_or_else(|| "https://api.day.app".into()),
                bark_key: env(crate::protocol::env::BARK_KEY),
            },
            ios_backend: IosBackend::parse(env(crate::protocol::env::IOS_BACKEND).as_deref()),
            display: env(crate::protocol::env::DISPLAY),
            #[cfg(test)]
            maintenance_dir: None,
        }
    }

    /// Returns an isolated configuration rooted at `data_dir` without reading any host environment variables
    /// (`IPHONE_UDID`, `TG_BOT_TOKEN`, `BARK_KEY`, `ICTL_IOS_BACKEND`, `HOME`, `XDG_RUNTIME_DIR`, etc.).
    #[cfg(test)]
    pub fn for_test(data_dir: &Path) -> Self {
        let registry = data_dir.join("instances");
        let layout = crate::instance::resolve_layout_with_anchor(data_dir, None, registry);
        Self {
            data_dir: data_dir.to_owned(),
            root: layout.root,
            instance_id: layout.instance_id,
            instance: layout.instance,
            registry: layout.registry,
            socket: data_dir.join("daemon.sock"),
            udid: None,
            wda_unsigned: None,
            ddi_url: ictl_device::ddi::DEFAULT_BASE_URL.into(),
            ddi_dir: None,
            anisette_url: None,
            anisette_ca: None,
            screen_fallback: None,
            resign_min: Duration::from_secs(2 * 86400),
            resign_check: Duration::from_secs(6 * 3600),
            session_check: Duration::from_secs(24 * 3600),
            wifi_handoff: Duration::from_secs(30),
            hid_idle: crate::supervise::HID_IDLE,
            media_mode: MediaMode::Full,
            ax_request_timeout: ictl_ax::session::REQUEST_TIMEOUT,
            tap_known: false,
            guard_sensitive: true,
            confirm_timeout: Some(ictl_tasks::DEFAULT_CONFIRM_TIMEOUT),
            privacy_policy: ictl_tasks::PrivacyPolicy::default(),
            allow_secret_handles: false,
            call_guard: true,
            banner_guard: BannerGuardMode::Block,
            type_keys: None,
            skip_keyboard_check: false,
            unlock_merge_digits: true,
            own_wifi_discovery: false,
            offline_alert: Duration::from_secs(10 * 60),
            notify: NotifyConfig {
                tg_bot_token: None,
                tg_chat_id: None,
                bark_server: "https://api.day.app".into(),
                bark_key: None,
            },
            ios_backend: IosBackend::Auto,
            display: None,
            maintenance_dir: Some(data_dir.join("maintenance")),
        }
    }

    /// Acquires a shared maintenance lease (isolated to `maintenance_dir` under `Config::for_test`).
    pub(crate) fn maintenance_shared(&self) -> std::io::Result<ictl_fs::FileLock> {
        #[cfg(test)]
        if let Some(dir) = &self.maintenance_dir {
            return crate::maintenance::shared_in(dir);
        }
        crate::maintenance::shared()
    }

    pub fn logs(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
    /// The instance's name as shown and logged: `default` for the default one
    pub fn instance_name(&self) -> &str {
        self.instance.as_deref().unwrap_or(crate::instance::DEFAULT)
    }
    /// Shared by every instance ([`Self::root`])
    pub fn account_dir(&self) -> PathBuf {
        self.root.join("account")
    }
    /// The device leases (`crate::lease`), shared
    pub fn devices_dir(&self) -> PathBuf {
        self.root.join("devices")
    }
    /// The background-WDA records (`crate::adopt`), shared and by device
    pub fn adopt_dir(&self) -> PathBuf {
        self.root.join("wda-adopt")
    }
    /// An update is being prepared (docs/dev/multi-instance-plan.md 5.3): no task is opened while it is there
    pub fn update_intent(&self) -> PathBuf {
        self.root.join("update-intent")
    }
    /// The lock whose holder runs the daily Apple ID session check for every instance
    pub fn account_check_lock(&self) -> PathBuf {
        self.root.join("account-check.lock")
    }
    /// The Apple ID account as this installation uses it ([`ictl_sign::account`]). With other instances an anisette
    /// state of unknown origin isn't used (docs/dev/multi-instance-plan.md 4.2)
    pub fn account(&self) -> ictl_sign::AccountDir {
        ictl_sign::AccountDir {
            dir: self.account_dir(),
            anisette_url: self.anisette_url.clone(),
            anisette_ca: self.anisette_ca.clone(),
            require_known_origin: self.shared_with_others(),
        }
    }
    /// The registry directory as it is now: the anchor's, read again each time (a daemon started before the first
    /// `instance add` sees the registry it wrote), else the one worked out at start ([`Self::registry`])
    #[cfg(not(test))]
    pub fn registry_dir(&self) -> PathBuf {
        match crate::instance::anchor() {
            Ok(Some(a)) => a.registry,
            Ok(None) => self.registry.clone(),
            // there, but unreadable: not taken for no anchor (the registry it names could be another). A path that
            // can't be listed as a directory reads as a registry that can't be read: the default instance keeps to
            // its own device, `select auto` refused
            Err(e) => {
                tracing::warn!("the instance registry's anchor can't be read: {e}");
                PathBuf::from("/dev/null")
            }
        }
    }

    /// Unit tests never see the host's anchor
    #[cfg(test)]
    pub fn registry_dir(&self) -> PathBuf {
        self.registry.clone()
    }

    /// Whether other instances share the data root: this is a named one, or named ones are registered or reserved. A
    /// registry that can't be read counts as shared
    pub fn shared_with_others(&self) -> bool {
        self.instance.is_some() || crate::instance::scan(&self.registry_dir()).map(|s| s.any()).unwrap_or(true)
    }
    /// A named instance's daemon, its lifecycle lock just taken: its registration is still there, with its id and data
    /// directory (removed meanwhile, or removed and added again, it doesn't start from what it read before)
    pub fn check_still_registered(&self) -> anyhow::Result<()> {
        let Some(name) = &self.instance else { return Ok(()) };
        let reg = crate::instance::read(&self.registry_dir(), name)?;
        let ok = reg.is_some_and(|r| r.managed.id == self.instance_id && r.managed.data_dir == self.data_dir);
        anyhow::ensure!(
            ok,
            "{}",
            ictl_l10n::trf!(
                "实例 {} 的登记已经不是这个进程启动时读的那份（被移除或重新添加过），不启动",
                "The instance {}'s registration isn't the one this process started from (removed, or added again): not started",
                name
            )
        );
        Ok(())
    }

    /// Before a daemon starts: the registry and data root are the ones every instance uses
    /// ([`crate::instance::check_anchor`]); a named instance has its device and id, and its data directory where the
    /// data root is worked out from
    pub fn check_instance(&self) -> anyhow::Result<()> {
        let anchor = crate::instance::check_anchor(&self.root).map_err(anyhow::Error::msg)?;
        let Some(name) = &self.instance else { return Ok(()) };
        if self.udid.is_none() || self.instance_id.is_empty() {
            anyhow::bail!(
                "{}",
                ictl_l10n::trf!(
                    "实例 {} 缺 IPHONE_UDID 或 IPHONE_CONTROL_INSTANCE_ID：命名实例要按它的登记启动（--instance {}）",
                    "The instance {} has no IPHONE_UDID or IPHONE_CONTROL_INSTANCE_ID: a named instance starts from its registration (--instance {})",
                    name,
                    name
                )
            );
        }
        let at_home = self.data_dir.file_name().is_some_and(|f| f == name.as_str())
            && self.data_dir.parent().and_then(Path::file_name).is_some_and(|f| f == "instances");
        if anchor.is_none() && !at_home {
            anyhow::bail!(
                "{}",
                ictl_l10n::trf!(
                    "实例 {} 的数据目录 {} 不在 <数据根>/instances/{} 下，找不到共用的数据根",
                    "The instance {}'s data directory {} isn't <data root>/instances/{}: the shared data root can't be found",
                    name,
                    self.data_dir.display(),
                    name
                )
            );
        }
        Ok(())
    }
    pub fn wda_dir(&self) -> PathBuf {
        self.data_dir.join("wda")
    }
    pub fn wda_signed(&self) -> PathBuf {
        self.wda_dir().join("WDA-signed.ipa")
    }
    /// The unsigned package and whether the daemon owns it and may refresh it.
    pub(crate) fn unsigned_wda_source(&self) -> (PathBuf, bool) {
        match &self.wda_unsigned {
            Some(path) => (path.clone(), false),
            None => (wda_unsigned_cache(&self.data_dir), true),
        }
    }
    /// 守护进程自己下载的开发者镜像缓存（没设 `ICTL_DDI_DIR` 时用）
    pub fn ddi_cache(&self) -> PathBuf {
        self.data_dir.join("ddi")
    }
    /// The cache of the image a phone takes: `ddi/personalized/` for the classic personalized image (iOS 17–26),
    /// `ddi/` for the cryptex one
    pub fn ddi_cache_for(&self, legacy: bool) -> PathBuf {
        if legacy { self.ddi_cache().join("personalized") } else { self.ddi_cache() }
    }
    /// 旧版本的锁屏密码：只有一份，不知道是哪台设备的。单实例且唯一已知设备通过 USB 连接时归到它名下（见
    /// `crate::core::Daemon::adopt_legacy_passcode`），接着多台时不用，免得把一台的密码输进另一台
    pub fn legacy_passcode_file(&self) -> PathBuf {
        self.root.join("secrets/passcode")
    }
    pub fn passcodes_dir(&self) -> PathBuf {
        self.root.join("secrets/passcodes")
    }
    /// 建好 [`Self::passcodes_dir`]，只有自己能进；新建的目录在上一级目录里也落盘（[`ictl_fs`]）
    pub fn ensure_passcodes_dir(&self) -> std::io::Result<PathBuf> {
        let dir = self.passcodes_dir();
        ictl_fs::create_dir_all_from(&self.root, &dir)?;
        ictl_fs::restrict_dir(&dir)?;
        Ok(dir)
    }
    /// Canonical uppercase passcode file path for `udid`.
    fn canonical_passcode_file(&self, udid: &str) -> PathBuf {
        self.passcodes_dir().join(passcode_name(udid))
    }

    /// Legacy passcode filenames written before `passcode_name` normalized case (same sanitized UDID, differing case).
    fn legacy_passcode_case_matches(&self, canonical: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.passcodes_dir()) else {
            return Vec::new();
        };
        let mut out: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.') && name != canonical && name.eq_ignore_ascii_case(canonical))
            .collect();
        out.sort();
        out
    }

    /// Removes pre-normalization mixed/lowercase passcode files for `canonical_name` unless the directory entry
    /// resolves to the exact same `(dev, ino)` as `canonical_name` (protecting case-insensitive filesystems such as
    /// macOS APFS where an atomic rename may preserve the previous spelling for the newly written inode).
    fn cleanup_legacy_passcode_variants(&self, dir: &Path, canonical_name: &str) -> std::io::Result<()> {
        let canonical_path = dir.join(canonical_name);
        for legacy in self.legacy_passcode_case_matches(canonical_name) {
            ictl_fs::remove_temps(dir, &legacy)?;
            if same_file(&dir.join(&legacy), &canonical_path) {
                continue;
            }
            ictl_fs::remove(dir, &legacy)?;
        }
        Ok(())
    }

    /// 这台设备的锁屏密码。UDID 来自 usbmuxd，规范化为大写字母、数字和 `-`；兼容读取旧版本以小写/混合大小写保存的文件
    pub fn passcode_file_for(&self, udid: &str) -> PathBuf {
        let canonical = self.canonical_passcode_file(udid);
        if canonical.exists() {
            return canonical;
        }
        let name = passcode_name(udid);
        if let Some(legacy) = self.legacy_passcode_case_matches(&name).into_iter().next() {
            return self.passcodes_dir().join(legacy);
        }
        canonical
    }
    /// Saves `udid`'s passcode in place of the one it had: a crash leaves the old one or the new one whole, never a
    /// truncated file (which would read as no passcode, or as a shorter one)
    pub fn write_passcode(&self, udid: &str, code: &str) -> std::io::Result<()> {
        let _lock = self.passcodes_lock()?;
        let dir = self.ensure_passcodes_dir()?;
        let name = passcode_name(udid);
        ictl_fs::remove_temps(&dir, &name)?;
        ictl_fs::write_atomic(&dir, &name, code.as_bytes(), 0o600)?;
        self.cleanup_legacy_passcode_variants(&dir, &name)?;
        Ok(())
    }
    /// `passcode clear --device`: `udid`'s passcode gone, with any copy of it a crash left while it was being written
    /// The old passcode set aside for it by an adoption cut short goes first: removed after the passcode, a crash in
    /// between would leave it to be linked back as `udid`'s passcode
    pub fn clear_passcode(&self, udid: &str) -> std::io::Result<()> {
        let _lock = self.passcodes_lock()?;
        let dir = self.passcodes_dir();
        let name = passcode_name(udid);
        let staged = format!("{LEGACY_STAGED}{name}");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Ok(existing) = e.file_name().into_string()
                    && existing.starts_with(LEGACY_STAGED)
                    && existing.eq_ignore_ascii_case(&staged)
                {
                    ictl_fs::remove(&dir, &existing)?;
                }
            }
        }
        ictl_fs::remove(&dir, &staged)?;
        ictl_fs::remove_temps(&dir, &name)?;
        ictl_fs::remove(&dir, &name)?;
        self.cleanup_legacy_passcode_variants(&dir, &name)?;
        // the device that held up an older version's flag may have been this one. Not retiring it is the safe way
        // to fail: the passcode is cleared all the same
        let _ = self.retire_legacy_locked();
        Ok(())
    }
    /// An older version's flag on auto-unlock ([`ictl_unlock::DisableStore::retire_legacy`]) removed once every
    /// device with a saved passcode was released from it, unless a passcode whose device isn't known is still there
    /// (the old single one, or one set aside by an adoption cut short). Under the passcodes lock, so no passcode is
    /// saved meanwhile. `Ok(true)`: removed
    pub fn retire_legacy_unlock_disabled(&self) -> std::io::Result<bool> {
        let _lock = self.passcodes_lock()?;
        self.retire_legacy_locked()
    }
    fn retire_legacy_locked(&self) -> std::io::Result<bool> {
        if self.legacy_passcode_file().try_exists()? {
            return Ok(false);
        }
        let mut devices = Vec::new();
        match std::fs::read_dir(self.passcodes_dir()) {
            Ok(entries) => {
                for e in entries {
                    let name = e?.file_name().to_string_lossy().into_owned();
                    if name.starts_with(LEGACY_STAGED) {
                        return Ok(false);
                    }
                    if !name.starts_with('.') {
                        devices.push(name);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.unlock_disabled().retire_legacy(&devices)
    }
    /// `passcode clear --all`: every device's passcode and the one an older version saved, under the same lock as
    /// [`Self::adopt_legacy_passcode`], so an adoption under way can't publish the old one again afterwards
    pub fn clear_all_passcodes(&self) -> std::io::Result<()> {
        let _lock = self.passcodes_lock()?;
        match std::fs::remove_dir_all(self.passcodes_dir()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let legacy = self.legacy_passcode_file();
        let secrets = legacy.parent().unwrap_or(Path::new("."));
        ictl_fs::remove(secrets, "passcode")?;
        if secrets.is_dir() {
            ictl_fs::sync_dir(secrets)?;
        }
        // no passcode left: no device is unlocked automatically, so an older version's flag has nothing to guard
        let _ = self.retire_legacy_locked();
        Ok(())
    }
    /// Whether the passcode an older version saved was set aside for `udid` by an adoption cut short: only `udid`
    /// may finish it
    pub fn legacy_passcode_staged_for(&self, udid: &str) -> bool {
        let want = format!("{LEGACY_STAGED}{}", passcode_name(udid));
        if self.passcodes_dir().join(&want).exists() {
            return true;
        }
        std::fs::read_dir(self.passcodes_dir()).ok().into_iter().flatten().flatten().any(|e| {
            e.file_name().into_string().is_ok_and(|n| n.starts_with(LEGACY_STAGED) && n.eq_ignore_ascii_case(&want))
        })
    }
    /// The single passcode an older version saved, given to `udid` (the only device connected) unless it has one of
    /// its own. Two steps, each on disk before the next, under a lock shared with [`Self::clear_all_passcodes`]:
    /// 1. the old file is moved aside under a name bound to `udid` (it is no one's to take from then on);
    /// 2. that is linked as `udid`'s passcode (a link fails if the name is taken: one set meanwhile is never
    ///    overwritten), then the name set aside is removed.
    ///
    /// Cut short after step 1, only `udid` finishes it; a passcode set aside for another device is left alone.
    /// `Ok(false)`: nothing given (no old passcode, `udid` has its own, or it was set aside for another device)
    pub fn adopt_legacy_passcode(&self, udid: &str) -> std::io::Result<bool> {
        self.migrate_legacy_passcode(udid, true)
    }

    /// When only resuming, recheck the staging file under the shared passcode lock:
    /// another instance might have cleared it after discovery.
    pub(crate) fn migrate_legacy_passcode(&self, udid: &str, allow_unbound: bool) -> std::io::Result<bool> {
        let _lock = self.passcodes_lock()?;
        let dir = self.ensure_passcodes_dir()?;
        let mut mine = format!("{LEGACY_STAGED}{}", passcode_name(udid));
        let mut set_aside = false;
        for e in std::fs::read_dir(&dir)? {
            let name = e?.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(LEGACY_STAGED) {
                if !name.eq_ignore_ascii_case(&mine) {
                    // bound to another device by an adoption cut short: never this one's
                    return Ok(false);
                }
                mine = name.into_owned();
                set_aside = true;
            }
        }
        let target = self.canonical_passcode_file(udid);
        if !set_aside {
            if !allow_unbound || self.passcode_file_for(udid).exists() {
                return Ok(false);
            }
            let legacy = self.legacy_passcode_file();
            match std::fs::rename(&legacy, dir.join(&mine)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
            ictl_fs::sync_dir(&dir)?;
            ictl_fs::sync_dir(legacy.parent().unwrap_or(Path::new(".")))?;
        }
        // an older version may have left it readable by others: private before it becomes this device's passcode
        {
            use ictl_fs::unixfs::PermissionsExt;
            // Windows syncs only a file open for writing
            let f = std::fs::OpenOptions::new().read(true).write(cfg!(windows)).open(dir.join(&mine))?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.sync_all()?;
        }
        let given = match std::fs::hard_link(dir.join(&mine), &target) {
            Ok(()) => true,
            // set for this device meanwhile: that one stays, and the old one, bound to it, goes
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e),
        };
        ictl_fs::sync_dir(&dir)?;
        ictl_fs::remove(&dir, &mine)?;
        Ok(given)
    }
    fn passcodes_lock(&self) -> std::io::Result<ictl_fs::FileLock> {
        let secrets = self.root.join("secrets");
        ictl_fs::create_dir_all_from(&self.root, &secrets)?;
        ictl_fs::FileLock::lock_exclusive(&secrets.join("passcodes.lock"))
    }
    /// Legacy single flag path (`logs/UNLOCK-DISABLED`) from 0.3.x / 0.4.1. No longer written or maintained; kept
    /// solely so [`Self::unlock_disabled`] can perform one-time upgrade migration and remove it.
    pub fn unlock_disabled_flag(&self) -> PathBuf {
        self.root.join("logs/UNLOCK-DISABLED")
    }
    /// Auto-unlock disabled after a failure, per device ([`ictl_unlock::DisableStore`]), shared by every instance
    pub fn unlock_disabled(&self) -> ictl_unlock::DisableStore {
        ictl_unlock::DisableStore::new(self.root.join("secrets/unlock-disabled"), self.unlock_disabled_flag())
    }
    pub fn state_file(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }
    /// A marker per phone with a HID session open (`crate::hidmark`): by device, so shared by every instance (the
    /// next instance to take the device clears what another left)
    pub fn hid_marker_dir(&self) -> PathBuf {
        self.root.join("hid-open")
    }
    /// Persistent daemon lifecycle marker and anti-storm alert state (`crate::watchdog`)
    pub fn run_state_file(&self) -> PathBuf {
        self.data_dir.join("run-state.json")
    }

    /// 建好数据目录并收紧权限：账号私钥、锁屏密码都在里面（配对记录归系统的 usbmuxd 管）
    pub fn prepare_dirs(&self) -> std::io::Result<()> {
        // first, before any plain create_dir_all: the data directory and every directory above it made now, then
        // secrets/ and logs/, each kept in its parent. Auto-unlock writes durably inside secrets/ (passcodes,
        // disabled records); a directory above them made by a plain call could be lost with a power cut,
        // taking them along ([`ictl_fs`])
        if self.root != self.data_dir {
            ictl_fs::create_tree(&self.root, &["secrets", "logs"])?;
        }
        ictl_fs::create_tree(&self.data_dir, &["secrets", "logs"])?;
        for d in ["wda", "ddi"] {
            std::fs::create_dir_all(self.data_dir.join(d))?;
        }
        std::fs::create_dir_all(self.account_dir())?;
        let private =
            [self.data_dir.clone(), self.data_dir.join("secrets"), self.root.clone(), self.root.join("secrets")];
        for d in private.iter().chain([&self.account_dir()]) {
            ictl_fs::restrict_dir(d)?;
        }
        Ok(())
    }
}

/// True when `a` and `b` refer to the exact same directory entry inode (`(dev, ino)`).
fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(a), Ok(b)) = (ictl_fs::unixfs::file_id(a), ictl_fs::unixfs::file_id(b)) else {
        return false;
    };
    a == b
}

#[cfg(test)]
mod tests {
    /// A named instance's daemon, its lifecycle lock taken, starts only from the registration as it is now: removed,
    /// or added again under the same name (another id), it doesn't
    #[test]
    fn a_daemon_starts_only_from_its_registration_as_it_is() {
        let _tmp = tempfile::tempdir().unwrap();
        let root = _tmp.path().to_path_buf();
        let data = root.join("instances/ipad");
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::for_test(&data);
        cfg.registry = root.join("registry");
        std::fs::create_dir_all(&cfg.registry).unwrap();
        (cfg.instance, cfg.instance_id) = (Some("ipad".into()), "3f2a".into());
        let reg = |id: &str| crate::instance::Registered {
            name: "ipad".into(),
            managed: crate::instance::Managed {
                socket: root.join("ipad.sock"),
                data_dir: data.clone(),
                udid: "AA".into(),
                port: 8203,
                id: id.into(),
            },
            settings: Vec::new(),
        };
        let file = cfg.registry.join("ipad.env");
        assert!(cfg.check_still_registered().is_err(), "removed");
        std::fs::write(&file, crate::instance::render(&reg("3f2a")).unwrap()).unwrap();
        cfg.check_still_registered().unwrap();
        std::fs::write(&file, crate::instance::render(&reg("77aa")).unwrap()).unwrap();
        assert!(cfg.check_still_registered().is_err(), "added again: another id");
    }

    use super::*;

    /// A first start where the data directory and the ones above it don't exist yet: everything is made, and a
    /// passcode can be written (the order of the syncs is tested in `ictl_fs`)
    #[test]
    fn a_first_start_makes_the_data_directory_and_above() {
        let _tmp = tempfile::tempdir().unwrap();
        let root = _tmp.path().to_path_buf();
        let data = root.join("new/share/iphone-control");
        let cfg = Config::for_test(&data);
        cfg.prepare_dirs().unwrap();
        for d in ["secrets", "logs", "account", "wda", "ddi"] {
            assert!(data.join(d).is_dir(), "{d}");
        }
        cfg.write_passcode("A", "123456").unwrap();
    }

    #[test]
    fn an_on_off_setting_is_on_only_when_switched_on() {
        for on in ["1", "true", " ON ", "yes"] {
            assert!(switched_on(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("off"), Some("no"), Some("2")] {
            assert!(!switched_on(off), "{off:?}");
        }
    }

    #[test]
    fn a_key_layout_is_us_or_de() {
        assert_eq!(KeyLayout::parse(Some(" DE ")), Some(KeyLayout::De));
        assert_eq!(KeyLayout::parse(Some("us")), Some(KeyLayout::Us));
        for none in [None, Some(""), Some("fr"), Some("1")] {
            assert_eq!(KeyLayout::parse(none), None, "{none:?}");
        }
        assert_eq!((KeyLayout::De.keys())('z'), Some((0x1C, None)));
        assert_eq!((KeyLayout::Us.keys())('z'), Some((0x1D, None)));
    }

    #[test]
    fn hid_idle_secs_defaults_and_clamps() {
        assert_eq!(parse_hid_idle_secs(None), crate::supervise::HID_IDLE);
        assert_eq!(parse_hid_idle_secs(Some("")), crate::supervise::HID_IDLE);
        assert_eq!(parse_hid_idle_secs(Some("not-a-number")), crate::supervise::HID_IDLE);
        assert_eq!(parse_hid_idle_secs(Some(" 45 ")), Duration::from_secs(45));
        assert_eq!(parse_hid_idle_secs(Some("30")), Duration::from_secs(30));
        assert_eq!(parse_hid_idle_secs(Some("0")), Duration::from_secs(MIN_HID_IDLE_SECS));
        assert_eq!(parse_hid_idle_secs(Some("5")), Duration::from_secs(MIN_HID_IDLE_SECS));
        assert_eq!(parse_hid_idle_secs(Some("99999")), Duration::from_secs(MAX_HID_IDLE_SECS));
    }

    #[test]
    fn ax_timeout_ms_defaults_and_clamps() {
        let default = ictl_ax::session::REQUEST_TIMEOUT;
        assert_eq!(default, Duration::from_secs(4));
        assert_eq!(parse_ax_timeout_ms(None), default);
        assert_eq!(parse_ax_timeout_ms(Some("")), default);
        assert_eq!(parse_ax_timeout_ms(Some("not-a-number")), default);
        assert_eq!(parse_ax_timeout_ms(Some(" 8500 ")), Duration::from_millis(8500));
        assert_eq!(parse_ax_timeout_ms(Some("0")), Duration::from_millis(MIN_AX_TIMEOUT_MS));
        assert_eq!(parse_ax_timeout_ms(Some("500")), Duration::from_millis(MIN_AX_TIMEOUT_MS));
        assert_eq!(parse_ax_timeout_ms(Some("120000")), Duration::from_millis(MAX_AX_TIMEOUT_MS));
    }

    #[test]
    fn confirm_timeout_secs_defaults_disables_and_clamps() {
        let default = Some(ictl_tasks::DEFAULT_CONFIRM_TIMEOUT);
        assert_eq!(default, Some(Duration::from_secs(120)));
        assert_eq!(parse_confirm_timeout_secs(None), default);
        assert_eq!(parse_confirm_timeout_secs(Some("")), default);
        assert_eq!(parse_confirm_timeout_secs(Some("   ")), default);
        assert_eq!(parse_confirm_timeout_secs(Some("abc")), default);
        assert_eq!(parse_confirm_timeout_secs(Some("-1")), default);
        assert_eq!(parse_confirm_timeout_secs(Some("0")), None);
        assert_eq!(parse_confirm_timeout_secs(Some(" 0 ")), None);
        assert_eq!(parse_confirm_timeout_secs(Some("10")), Some(Duration::from_secs(MIN_CONFIRM_TIMEOUT_SECS)));
        assert_eq!(parse_confirm_timeout_secs(Some("15")), Some(Duration::from_secs(15)));
        assert_eq!(parse_confirm_timeout_secs(Some(" 90 ")), Some(Duration::from_secs(90)));
        assert_eq!(parse_confirm_timeout_secs(Some("3600")), Some(Duration::from_secs(3600)));
        assert_eq!(parse_confirm_timeout_secs(Some("5000")), Some(Duration::from_secs(MAX_CONFIRM_TIMEOUT_SECS)));
    }

    #[test]
    fn env_duration_clamps_prevent_overflow() {
        assert_eq!(
            scaled_duration(u64::MAX, 86400, 0, MAX_RESIGN_MIN_DAYS),
            Duration::from_secs(MAX_RESIGN_MIN_DAYS * 86400)
        );
        assert_eq!(
            scaled_duration(u64::MAX, 3600, MIN_RESIGN_CHECK_HOURS, MAX_RESIGN_CHECK_HOURS),
            Duration::from_secs(MAX_RESIGN_CHECK_HOURS * 3600)
        );
        assert_eq!(
            scaled_duration(0, 3600, MIN_RESIGN_CHECK_HOURS, MAX_RESIGN_CHECK_HOURS),
            Duration::from_secs(MIN_RESIGN_CHECK_HOURS * 3600)
        );
        assert_eq!(
            scaled_duration(u64::MAX, 60, 0, MAX_OFFLINE_ALERT_MIN),
            Duration::from_secs(MAX_OFFLINE_ALERT_MIN * 60)
        );
        assert_eq!(scaled_duration(u64::MAX, 1, 0, MAX_WIFI_HANDOFF_SECS), Duration::from_secs(MAX_WIFI_HANDOFF_SECS));
        // Clamped upper bound must safely add to Instant::now() without overflowing.
        assert!(std::time::Instant::now().checked_add(Duration::from_secs(MAX_RESIGN_CHECK_HOURS * 3600)).is_some());
    }

    /// A passcode set again replaces the old one whole and stays private; the single passcode an older version
    /// saved is given to a device only if it has none, and never written over one set meanwhile
    #[test]
    fn passcodes_are_written_whole_and_an_old_one_never_replaces_a_new_one() {
        use ictl_fs::unixfs::PermissionsExt;
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let cfg = Config::for_test(&dir);
        cfg.write_passcode("A", "123456").unwrap();
        cfg.write_passcode("A", "2468").unwrap();
        let f = cfg.passcode_file_for("A");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "2468");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);

        std::fs::write(cfg.legacy_passcode_file(), "1111").unwrap();
        assert!(!cfg.adopt_legacy_passcode("A").unwrap(), "A has its own");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "2468");
        assert!(cfg.legacy_passcode_file().is_file(), "kept: nobody got it");
        assert!(cfg.adopt_legacy_passcode("B").unwrap());
        assert_eq!(std::fs::read_to_string(cfg.passcode_file_for("B")).unwrap(), "1111");
        assert!(!cfg.legacy_passcode_file().exists());
        let left: Vec<_> = std::fs::read_dir(cfg.passcodes_dir()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 2, "no temporary file left: {left:?}");

        // a copy a crash left while writing A's passcode goes with `passcode clear --device`
        let stray = cfg.passcodes_dir().join(".A.tmp-1-0");
        std::fs::write(&stray, "9999").unwrap();
        cfg.clear_passcode("A").unwrap();
        assert!(!stray.exists() && !cfg.passcode_file_for("A").exists());
        assert!(cfg.passcode_file_for("B").exists(), "B's stays");
    }

    /// An older version's flag goes once every device with a saved passcode is released from it, not while a
    /// passcode whose device isn't known is there; clearing the passcode of the one left also retires it
    #[test]
    fn an_older_versions_flag_goes_once_every_device_with_a_passcode_is_released() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let cfg = Config::for_test(&dir);
        cfg.prepare_dirs().unwrap();
        cfg.write_passcode("A", "1111").unwrap();
        cfg.write_passcode("B", "2222").unwrap();
        std::fs::write(cfg.unlock_disabled_flag(), "1700000000 x\n").unwrap();
        let store = cfg.unlock_disabled();
        store.migrate().unwrap();
        store.reset("A").unwrap();
        assert!(!cfg.retire_legacy_unlock_disabled().unwrap(), "B isn't released");
        store.reset("B").unwrap();
        std::fs::write(cfg.legacy_passcode_file(), "3333").unwrap();
        assert!(!cfg.retire_legacy_unlock_disabled().unwrap(), "an old passcode of an unknown device");
        std::fs::remove_file(cfg.legacy_passcode_file()).unwrap();
        std::fs::write(cfg.passcodes_dir().join(format!("{LEGACY_STAGED}C")), "3333").unwrap();
        assert!(!cfg.retire_legacy_unlock_disabled().unwrap(), "one set aside for C, not adopted yet");
        std::fs::remove_file(cfg.passcodes_dir().join(format!("{LEGACY_STAGED}C"))).unwrap();
        assert!(cfg.retire_legacy_unlock_disabled().unwrap());
        assert!(!store.legacy() && !cfg.unlock_disabled_flag().exists());

        // B left unreleased, then its passcode cleared: nothing holds the flag up any more
        std::fs::write(cfg.unlock_disabled_flag(), "1700000100 x\n").unwrap();
        store.migrate().unwrap();
        store.reset("A").unwrap();
        cfg.clear_passcode("B").unwrap();
        assert!(!store.legacy() && !cfg.unlock_disabled_flag().exists());
    }

    /// An adoption cut short binds the old passcode to the device it was for: whether it stopped before or after the
    /// link, another device connected alone later never gets it, and the first one finishes
    #[test]
    fn an_old_passcode_cut_short_goes_to_its_device_only() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().join("adopt-cut");
        let cfg = Config::for_test(&dir);
        let staged = |u: &str| cfg.passcodes_dir().join(format!("{LEGACY_STAGED}{u}"));
        // cut after the link, before the name set aside was removed
        cfg.ensure_passcodes_dir().unwrap();
        std::fs::write(staged("A"), "1111").unwrap();
        std::fs::hard_link(staged("A"), cfg.passcode_file_for("A")).unwrap();
        assert!(cfg.legacy_passcode_staged_for("A") && !cfg.legacy_passcode_staged_for("B"));
        assert!(!cfg.adopt_legacy_passcode("B").unwrap());
        assert!(!cfg.passcode_file_for("B").exists(), "never B's");
        assert!(!cfg.adopt_legacy_passcode("A").unwrap(), "A has it already");
        assert!(!staged("A").exists(), "finished");
        assert!(!cfg.adopt_legacy_passcode("B").unwrap(), "and gone for good");
        std::fs::remove_dir_all(&dir).unwrap();

        // cut after moving it aside, before the link
        let cfg = Config::for_test(&dir);
        cfg.ensure_passcodes_dir().unwrap();
        std::fs::write(staged("A"), "1111").unwrap();
        assert!(!cfg.adopt_legacy_passcode("B").unwrap());
        assert!(!cfg.passcode_file_for("B").exists());
        assert!(cfg.adopt_legacy_passcode("A").unwrap());
        assert_eq!(std::fs::read_to_string(cfg.passcode_file_for("A")).unwrap(), "1111");
        std::fs::remove_dir_all(&dir).unwrap();

        // cut short, then `passcode clear --device A`: the next round doesn't link it back
        let cfg = Config::for_test(&dir);
        cfg.ensure_passcodes_dir().unwrap();
        std::fs::write(staged("A"), "1111").unwrap();
        std::fs::hard_link(staged("A"), cfg.passcode_file_for("A")).unwrap();
        cfg.clear_passcode("A").unwrap();
        assert!(!staged("A").exists() && !cfg.passcode_file_for("A").exists());
        assert!(!cfg.adopt_legacy_passcode("A").unwrap() && !cfg.passcode_file_for("A").exists());
        std::fs::remove_dir_all(&dir).unwrap();

        // an old passcode left readable by others becomes the device's private one
        let cfg = Config::for_test(&dir);
        cfg.ensure_passcodes_dir().unwrap();
        std::fs::write(cfg.legacy_passcode_file(), "1111").unwrap();
        {
            use ictl_fs::unixfs::PermissionsExt;
            std::fs::set_permissions(cfg.legacy_passcode_file(), std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(cfg.adopt_legacy_passcode("A").unwrap());
            let mode = std::fs::metadata(cfg.passcode_file_for("A")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();

        // cleared meanwhile: nothing comes back
        let cfg = Config::for_test(&dir);
        cfg.ensure_passcodes_dir().unwrap();
        std::fs::write(cfg.legacy_passcode_file(), "1111").unwrap();
        std::fs::write(staged("A"), "1111").unwrap();
        cfg.clear_all_passcodes().unwrap();
        assert!(!cfg.adopt_legacy_passcode("A").unwrap() && !cfg.adopt_legacy_passcode("B").unwrap());
        assert!(!cfg.passcode_file_for("A").exists() && !cfg.passcode_file_for("B").exists());
    }

    #[test]
    fn explicitly_configured_unsigned_wda_at_the_cache_path_is_user_owned() {
        let dir = Path::new("/data/test-instance");
        let mut cfg = Config::for_test(dir);
        cfg.wda_unsigned = None;
        let (cache, may_download) = cfg.unsigned_wda_source();
        assert!(may_download);
        cfg.wda_unsigned = Some(cache.clone());
        assert_eq!(cfg.unsigned_wda_source(), (cache, false));
    }

    /// A debug print of the settings shows whether a key is set, never the key
    #[test]
    fn notification_keys_stay_out_of_debug_output() {
        let n = NotifyConfig {
            tg_bot_token: Some("123:secret-token".into()),
            tg_chat_id: Some("42".into()),
            bark_server: "https://api.day.app".into(),
            bark_key: Some("bark-secret".into()),
        };
        let s = format!("{n:?}");
        assert!(!s.contains("secret") && s.contains("<set>") && s.contains("api.day.app"), "{s}");
    }

    #[test]
    fn for_test_isolates_paths_and_defaults_from_host_environment() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let cfg = Config::for_test(&dir);
        assert_eq!(cfg.data_dir, dir);
        assert_eq!(cfg.root, dir);
        assert_eq!(cfg.socket, dir.join("daemon.sock"));
        assert_eq!(cfg.registry, dir.join("instances"));
        assert_eq!(cfg.maintenance_dir, Some(dir.join("maintenance")));
        assert!(cfg.udid.is_none());
        assert!(!cfg.notify.any());
        assert!(!cfg.own_wifi_discovery);
        assert!(!cfg.skip_keyboard_check);
        assert!(!cfg.allow_secret_handles);
        assert_eq!(cfg.ios_backend, IosBackend::Auto);
        let _lease = cfg.maintenance_shared().expect("isolated maintenance lock needs no writable HOME");
    }

    #[test]
    fn parse_allow_secret_handles_defaults_off_and_fails_closed() {
        assert!(!parse_allow_secret_handles(None));
        assert!(!parse_allow_secret_handles(Some("")));
        assert!(!parse_allow_secret_handles(Some("   ")));
        for on in ["1", "true", "TRUE", "On", "yes", "  YES "] {
            assert!(parse_allow_secret_handles(Some(on)), "expected true for {on:?}");
        }
        for off in ["0", "false", "OFF", "no", "invalid", "2", "enable", "true1"] {
            assert!(!parse_allow_secret_handles(Some(off)), "expected false for {off:?}");
        }
    }

    #[test]
    fn config_account_forwards_anisette_url_and_ca() {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let mut cfg = Config::for_test(&dir);

        let default_acct = cfg.account();
        assert_eq!(default_acct.dir, cfg.account_dir());
        assert_eq!(default_acct.anisette_url, None);
        assert_eq!(default_acct.anisette_ca, None);

        cfg.anisette_url = Some("https://ani.example.com".into());
        cfg.anisette_ca = Some(PathBuf::from("/etc/iphone-control/anisette-ca.pem"));
        let custom_acct = cfg.account();
        assert_eq!(custom_acct.dir, cfg.account_dir());
        assert_eq!(custom_acct.anisette_url.as_deref(), Some("https://ani.example.com"));
        assert_eq!(custom_acct.anisette_ca.as_deref(), Some(Path::new("/etc/iphone-control/anisette-ca.pem")));
    }

    /// Probes whether `dir` is on a case-sensitive filesystem by creating a lowercase file and checking whether its
    /// uppercase spelling resolves to the same entry. Uses runtime probing rather than `cfg(target_os)` because macOS
    /// volumes can be formatted case-sensitive and Linux ext4 directories can enable casefolding.
    fn dir_is_case_sensitive(dir: &Path) -> bool {
        let lower = dir.join(".case-probe-a");
        let upper = dir.join(".case-probe-A");
        let _ = std::fs::remove_file(&lower);
        let _ = std::fs::remove_file(&upper);
        std::fs::write(&lower, b"").unwrap();
        let sensitive = !upper.exists();
        let _ = std::fs::remove_file(&lower);
        sensitive
    }

    fn matching_passcode_entries(pdir: &Path, udid: &str) -> Vec<String> {
        std::fs::read_dir(pdir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.eq_ignore_ascii_case(udid))
            .collect()
    }

    /// B1-8(2): `passcode_name` normalizes UDIDs to uppercase, reads legacy lowercase passcode files written before
    /// normalization, and cleans up legacy case variants on write and clear.
    #[test]
    fn passcode_name_normalizes_case_and_reads_legacy_lowercase_file() {
        const LOWER: &str = "00008020-00aa00bb00cc00dd";
        const UPPER: &str = "00008020-00AA00BB00CC00DD";
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let cfg = Config::for_test(&dir);
        let pdir = cfg.ensure_passcodes_dir().unwrap();
        let case_sensitive = dir_is_case_sensitive(&pdir);
        let mode = if case_sensitive { "case-sensitive" } else { "case-insensitive" };
        eprintln!("[passcode_name_normalizes_case_and_reads_legacy_lowercase_file] fs probe: {mode}");

        // Pre-existing legacy lowercase file must still be found when queried with uppercase UDID.
        let legacy_path = pdir.join(LOWER);
        std::fs::write(&legacy_path, "123456").unwrap();
        let resolved = cfg.passcode_file_for(UPPER);
        assert_eq!(
            std::fs::read_to_string(&resolved).unwrap(),
            "123456",
            "[{mode}] legacy lowercase passcode file must be readable via uppercase UDID"
        );
        if case_sensitive {
            assert_eq!(resolved, legacy_path, "[{mode}] must fall back to legacy lowercase path");
        } else {
            assert!(
                resolved.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(UPPER)),
                "[{mode}] resolved path must match UDID case-insensitively: {resolved:?}"
            );
        }

        // Writing with lowercase UDID writes canonical uppercase and leaves exactly one entry readable by either case.
        cfg.write_passcode(LOWER, "654321").unwrap();
        let canonical_path = pdir.join(UPPER);
        assert!(canonical_path.is_file(), "[{mode}] canonical passcode file must exist after write");
        assert_eq!(
            std::fs::read_to_string(cfg.passcode_file_for(UPPER)).unwrap(),
            "654321",
            "[{mode}] newly written passcode must be readable via uppercase UDID"
        );
        assert_eq!(
            std::fs::read_to_string(cfg.passcode_file_for(LOWER)).unwrap(),
            "654321",
            "[{mode}] newly written passcode must be readable via lowercase UDID"
        );
        assert_eq!(
            matching_passcode_entries(&pdir, UPPER).len(),
            1,
            "[{mode}] exactly one case-insensitive matching passcode entry must remain after write"
        );
        if case_sensitive {
            assert!(
                !legacy_path.exists(),
                "[{mode}] legacy lowercase file must be removed once canonical uppercase is written"
            );
            assert_eq!(cfg.passcode_file_for(LOWER), canonical_path, "[{mode}] must resolve to canonical uppercase");
        }

        // Clearing with uppercase UDID removes both canonical and any pre-existing legacy lowercase file.
        std::fs::write(&legacy_path, "000000").unwrap();
        cfg.clear_passcode(UPPER).unwrap();
        assert!(!canonical_path.exists(), "[{mode}] canonical file must be gone after clear");
        assert!(!legacy_path.exists(), "[{mode}] legacy lowercase file must be gone after clear");
        assert!(
            matching_passcode_entries(&pdir, UPPER).is_empty(),
            "[{mode}] no case-insensitive matching passcode entries may remain after clear"
        );
    }

    /// B1-8(2): on case-insensitive filesystems (e.g. macOS APFS), a legacy lowercase directory entry can resolve to
    /// the exact same `(dev, ino)` as the newly written canonical uppercase file. On case-sensitive filesystems we
    /// simulate that aliasing with a hard link and also verify distinct-inode mixed-case leftovers are deleted; on
    /// case-insensitive filesystems we directly exercise legacy-lowercase -> canonical write/cleanup/clear invariants.
    #[test]
    fn write_passcode_keeps_canonical_file_when_legacy_case_name_is_same_inode() {
        const UPPER: &str = "00008020-00AA00BB00CC00DD";
        const LOWER: &str = "00008020-00aa00bb00cc00dd";
        const MIXED: &str = "00008020-00Aa00bb00CC00dd";
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let cfg = Config::for_test(&dir);
        let pdir = cfg.ensure_passcodes_dir().unwrap();
        let case_sensitive = dir_is_case_sensitive(&pdir);
        let mode = if case_sensitive { "case-sensitive" } else { "case-insensitive" };
        eprintln!("[write_passcode_keeps_canonical_file_when_legacy_case_name_is_same_inode] fs probe: {mode}");

        let canonical_path = pdir.join(UPPER);
        let same_inode_alias = pdir.join(LOWER);

        if case_sensitive {
            cfg.write_passcode(UPPER, "654321").unwrap();
            let distinct_legacy = pdir.join(MIXED);

            // Hard-link `LOWER` to `UPPER` so both names share `(dev, ino)` (simulating APFS preserving lowercase spelling).
            std::fs::hard_link(&canonical_path, &same_inode_alias).unwrap();
            // Distinct-inode mixed-case file simulates a real leftover duplicate on case-sensitive Linux.
            std::fs::write(&distinct_legacy, "111111").unwrap();

            cfg.cleanup_legacy_passcode_variants(&pdir, UPPER).unwrap();

            assert!(canonical_path.is_file(), "[{mode}] canonical passcode file must remain intact");
            assert_eq!(
                std::fs::read_to_string(&canonical_path).unwrap(),
                "654321",
                "[{mode}] canonical passcode contents must be preserved"
            );
            assert!(
                same_inode_alias.exists(),
                "[{mode}] same-inode legacy alias must not be unlinked (would delete canonical on case-insensitive APFS)"
            );
            assert!(!distinct_legacy.exists(), "[{mode}] distinct-inode legacy case variant must still be removed");

            // `clear_passcode` removes canonical first, then cleans up any remaining alias too.
            cfg.clear_passcode(UPPER).unwrap();
            assert!(!canonical_path.exists(), "[{mode}] canonical file must be removed by clear");
            assert!(!same_inode_alias.exists(), "[{mode}] remaining alias must be removed by clear");
        } else {
            // Hard-linking `UPPER` -> `LOWER` returns EEXIST on case-insensitive volumes (e.g. default macOS APFS);
            // the real filesystem itself already exercises the same-inode preservation path when a legacy lowercase
            // file is overwritten by `write_passcode` and scanned by `cleanup_legacy_passcode_variants`.
            eprintln!(
                "[write_passcode_keeps_canonical_file_when_legacy_case_name_is_same_inode] skipping hard_link simulation on {mode} filesystem (covered directly below)"
            );
            std::fs::write(&same_inode_alias, "111111").unwrap();

            cfg.write_passcode(UPPER, "654321").unwrap();
            assert!(
                canonical_path.is_file(),
                "[{mode}] newly written passcode must never be deleted by legacy cleanup"
            );
            assert_eq!(
                std::fs::read_to_string(cfg.passcode_file_for(UPPER)).unwrap(),
                "654321",
                "[{mode}] uppercase lookup must read the newly written passcode"
            );
            assert_eq!(
                std::fs::read_to_string(cfg.passcode_file_for(LOWER)).unwrap(),
                "654321",
                "[{mode}] lowercase lookup must read the newly written passcode"
            );
            assert_eq!(
                matching_passcode_entries(&pdir, UPPER).len(),
                1,
                "[{mode}] directory must contain exactly one case-insensitive matching passcode entry"
            );

            // Re-running legacy cleanup directly and rewriting via lowercase UDID must also preserve the passcode.
            cfg.cleanup_legacy_passcode_variants(&pdir, UPPER).unwrap();
            cfg.write_passcode(LOWER, "789012").unwrap();
            assert_eq!(
                std::fs::read_to_string(cfg.passcode_file_for(UPPER)).unwrap(),
                "789012",
                "[{mode}] uppercase lookup must read passcode rewritten via lowercase UDID"
            );
            assert_eq!(
                std::fs::read_to_string(cfg.passcode_file_for(LOWER)).unwrap(),
                "789012",
                "[{mode}] lowercase lookup must read passcode rewritten via lowercase UDID"
            );
            assert_eq!(
                matching_passcode_entries(&pdir, UPPER).len(),
                1,
                "[{mode}] directory must still contain exactly one matching entry after lowercase rewrite"
            );

            cfg.clear_passcode(UPPER).unwrap();
            assert!(
                matching_passcode_entries(&pdir, UPPER).is_empty(),
                "[{mode}] clear_passcode must leave zero matching entries"
            );
            assert!(!canonical_path.exists(), "[{mode}] canonical path must not exist after clear");
            assert!(!same_inode_alias.exists(), "[{mode}] lowercase path must not exist after clear");
        }
    }

    /// `Config::from_env` reads `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS`: enabled by default (unset / empty / truthy) and
    /// disabled for `0`, `false`, `no`, `off` (case-insensitive, trimmed). Uses a single-test child process so
    /// environment isolation never mutates global `environ` concurrently with sibling unit tests.
    #[test]
    fn unlock_merge_digits_from_env_defaults_on_and_disables_for_falsy_values() {
        const CHILD_FLAG: &str = "ICTL_TEST_CHECK_UNLOCK_MERGE_DIGITS";
        let dir = std::env::temp_dir().join("ictl-config-merge-digits-test");
        if let Ok(want) = std::env::var(CHILD_FLAG) {
            let expected = match want.as_str() {
                "true" => true,
                "false" => false,
                other => panic!("unexpected {CHILD_FLAG}={other}"),
            };
            assert_eq!(Config::from_env(&dir).unlock_merge_digits, expected);
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let run_case = |val: Option<&str>, expected: bool| {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--exact")
                .arg("config::tests::unlock_merge_digits_from_env_defaults_on_and_disables_for_falsy_values")
                .arg("--test-threads=1")
                .env(CHILD_FLAG, if expected { "true" } else { "false" });
            match val {
                Some(v) => {
                    cmd.env(crate::protocol::env::UNLOCK_MERGE_DIGITS, v);
                }
                None => {
                    cmd.env_remove(crate::protocol::env::UNLOCK_MERGE_DIGITS);
                }
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "Config::from_env unlock_merge_digits failed for val={val:?} expected={expected}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        };

        for on in [None, Some(""), Some("1"), Some("true"), Some("yes"), Some("on")] {
            run_case(on, true);
        }
        for off in ["0", "false", "no", "off", " FALSE ", "Off"] {
            run_case(Some(off), false);
        }
    }

    #[test]
    fn privacy_policy_from_env_parses_guard_protected_and_unprotect() {
        const CHILD_FLAG: &str = "ICTL_TEST_PRIVACY_POLICY_CHILD";
        let dir = std::env::temp_dir().join("ictl-config-privacy-policy-test");
        if let Ok(case) = std::env::var(CHILD_FLAG) {
            let cfg = Config::from_env(&dir);
            match case.as_str() {
                "default" => {
                    assert!(cfg.privacy_policy.enabled);
                    assert!(cfg.privacy_policy.match_bundle("com.apple.Passbook").is_some());
                    assert!(cfg.privacy_policy.match_bundle("com.mybank.app").is_none());
                }
                "custom" => {
                    assert!(cfg.privacy_policy.enabled);
                    assert!(cfg.privacy_policy.match_bundle("com.mybank.app").is_some());
                    assert!(cfg.privacy_policy.match_bundle("com.alipay.iphoneclient").is_none());
                    // Wildcard `*` in UNPROTECT_APPS must be rejected.
                    assert!(cfg.privacy_policy.match_bundle("com.apple.Passbook").is_some());
                }
                "off" => {
                    assert!(!cfg.privacy_policy.enabled);
                    assert!(cfg.privacy_policy.match_bundle("com.apple.Passbook").is_none());
                }
                other => panic!("unexpected {CHILD_FLAG}={other}"),
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        for (case, guard, prot, unprot) in [
            ("default", None, None, None),
            ("custom", Some("on"), Some("com.mybank.*"), Some("com.alipay.iphoneclient, *")),
            ("off", Some("off"), Some("com.mybank.*"), None),
        ] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--exact")
                .arg("config::tests::privacy_policy_from_env_parses_guard_protected_and_unprotect")
                .arg("--test-threads=1")
                .env(CHILD_FLAG, case);
            for (k, v) in [
                (crate::protocol::env::PRIVACY_GUARD, guard),
                (crate::protocol::env::PROTECTED_APPS, prot),
                (crate::protocol::env::UNPROTECT_APPS, unprot),
            ] {
                match v {
                    Some(v) => {
                        cmd.env(k, v);
                    }
                    None => {
                        cmd.env_remove(k);
                    }
                }
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "privacy_policy_from_env failed for case={case}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
    }

    #[test]
    fn call_guard_and_banner_guard_parsing() {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let cfg = Config::for_test(dir.path());
        assert!(cfg.call_guard, "call_guard defaults to on");
        assert_eq!(cfg.banner_guard, BannerGuardMode::Block, "banner_guard defaults to block");

        // CALL_GUARD uses switched_off (on by default).
        assert!(!switched_off(None));
        assert!(!switched_off(Some("1")));
        assert!(!switched_off(Some("on")));
        for off in ["0", "false", "NO", " Off "] {
            assert!(switched_off(Some(off)), "{off}");
        }

        // BANNER_GUARD parses off / block / dismiss and safely falls back to block on unknown values.
        assert_eq!(BannerGuardMode::parse(None), BannerGuardMode::Block);
        assert_eq!(BannerGuardMode::parse(Some("")), BannerGuardMode::Block);
        assert_eq!(BannerGuardMode::parse(Some("block")), BannerGuardMode::Block);
        assert_eq!(BannerGuardMode::parse(Some("ON")), BannerGuardMode::Block);
        assert_eq!(BannerGuardMode::parse(Some("dismiss")), BannerGuardMode::Dismiss);
        assert_eq!(BannerGuardMode::parse(Some(" DISMISS ")), BannerGuardMode::Dismiss);
        for off in ["off", "OFF", "0", "false", "no"] {
            assert_eq!(BannerGuardMode::parse(Some(off)), BannerGuardMode::Off, "{off}");
        }
        assert_eq!(BannerGuardMode::parse(Some("bogus-mode")), BannerGuardMode::Block);
        assert!(!crate::protocol::env::CALL_GUARD.is_empty());
        assert!(!crate::protocol::env::BANNER_GUARD.is_empty());
    }

    #[test]
    fn media_mode_env_parsing_and_defaults() {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let cfg = Config::for_test(dir.path());
        assert_eq!(cfg.media_mode, MediaMode::Full, "media_mode defaults to full");

        assert_eq!(MediaMode::parse(None), MediaMode::Full);
        assert_eq!(MediaMode::parse(Some("")), MediaMode::Full);
        assert_eq!(MediaMode::parse(Some("  ")), MediaMode::Full);
        assert_eq!(MediaMode::parse(Some("full")), MediaMode::Full);
        assert_eq!(MediaMode::parse(Some("FULL")), MediaMode::Full);
        assert_eq!(MediaMode::parse(Some("audio_only")), MediaMode::AudioOnly);
        assert_eq!(MediaMode::parse(Some(" AUDIO_ONLY ")), MediaMode::AudioOnly);
        assert_eq!(MediaMode::parse(Some("audio-only")), MediaMode::AudioOnly);
        assert_eq!(MediaMode::parse(Some("unknown-mode")), MediaMode::Full);
        assert!(!crate::protocol::env::MEDIA_MODE.is_empty());
    }
}
