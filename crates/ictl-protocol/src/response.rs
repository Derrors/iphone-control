//! Control protocol response, outcome, structured data, task metadata, and screen stream frame types.

pub use ictl_types::{ImageGeometry, ImageRegion};
use serde::{Deserialize, Serialize};

#[cfg(doc)]
use crate::BACKGROUND;
use crate::Request;

/// One event of a task, as the daemon streams it and the control page shows it: `step`, `confirm`, `state`, `done`
/// (and `task`, the first one, with the task's [`TaskInfo`])
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskEvent {
    pub event: String,
    pub data: serde_json::Value,
}

/// A task as [`Request::TaskList`] lists it
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub title: String,
    pub owner: String,
    pub udid: String,
    /// `running` / `paused` / `takeover` / `waiting`, or how it ended: `completed` / `failed` / `cancelled` /
    /// `rejected` / `abandoned` / `interrupted`
    pub state: String,
    /// Unix milliseconds
    pub started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
    /// Steps so far
    #[serde(default)]
    pub steps: u64,
    /// Bundle IDs the task may act in (empty: no limit), including those the user let it into
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<String>,
    /// Progressive safety control mode (`drive` default, omitted on the wire when `drive`).
    #[serde(default, skip_serializing_if = "crate::ControlMode::is_drive")]
    pub mode: crate::ControlMode,
}

impl TaskInfo {
    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "running" | "paused" | "takeover" | "waiting")
    }
}

/// The device that answered a [`Response`], attached by the daemon so MCP sessions can track the controlled device
/// without an extra `Request::Daemon` round-trip. Older daemons omit it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseDevice {
    pub udid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Text {
        text: String,
        /// What the text reports, as fields, so clients don't have to read the text (which depends on the
        /// language). Daemons before this field existed don't send it; their text is always Chinese
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Box<Outcome>>,
        /// The same facts as data, for programs such as the control page ([`Data`]): the text is worded for people
        /// and agents, in their language, and may change. Only some requests have it
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Data>,
        /// Which device answered this request, when one is controlled (omitted by older daemons)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<Box<ResponseDevice>>,
    },
    /// JPEG base64 + 说明文字（尺寸、放大倍数、坐标换算式）+ 结构化几何元数据
    Image {
        jpeg_base64: String,
        caption: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<Box<ImageGeometry>>,
        /// Which device answered this request, when one is controlled (omitted by older daemons)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<Box<ResponseDevice>>,
        /// Daemon screen observation generation at the time this image was captured (omitted by older daemons)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screen_gen: Option<u64>,
    },
    Error {
        message: String,
        /// The touch Down could not open a HID session and sent no contact report.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retry_as_gesture: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<ActionFailure>,
    },
}

/// Delivery of the requested input. Acknowledging the input does not verify its effect on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    NotSent,
    Sent,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Preflight,
    Connect,
    Send,
    Reply,
    Readback,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionFailure {
    pub delivery: Delivery,
    pub stage: FailureStage,
    /// True when the daemon rejected the request in preflight because `expect_screen_gen` did not match the live screen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale_screen: bool,
    /// Current daemon `screen_gen` attached on `stale_screen` rejections (omitted otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_gen: Option<u64>,
}

impl ActionFailure {
    /// Creates a plain [`ActionFailure`] with no stale-screen metadata.
    pub const fn new(delivery: Delivery, stage: FailureStage) -> Self {
        Self { delivery, stage, stale_screen: false, screen_gen: None }
    }

    /// Creates a preflight `stale_screen` rejection carrying the live daemon `screen_gen`.
    pub const fn stale_screen(current_screen_gen: u64) -> Self {
        Self {
            delivery: Delivery::NotSent,
            stage: FailureStage::Preflight,
            stale_screen: true,
            screen_gen: Some(current_screen_gen),
        }
    }
}

/// Facts about a [`Response::Text`] that clients act on
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// `iphone_tap_element` tapped nothing: no match, index out of range, or the element is covered
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tapped_nothing: bool,
    /// The text already reports a system alert blocking the screen
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alert_reported: bool,
    /// The daemon already completed a post-action system-alert check with full overlay coverage and found no alert,
    /// so MCP can skip a redundant `Request::AlertCheck` round trip
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alert_checked: bool,
    /// An explicit app-switching action (`LaunchApp`, `OpenUrl`, `PressButton(home)`, `TerminateApp` sent with
    /// `expect_app`) did not confirm reaching its destination (e.g. blocked by an alert, timed out as slow, or the
    /// previous app is still in front)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_switch_unconfirmed: bool,
    /// The app now in front: what `ForegroundApp` read, or the confirmed destination of an app-switching action
    /// (`LaunchApp`, `OpenUrl`, `PressButton(home)`, and `TerminateApp` sent with `expect_app`). Omitted when `None`
    /// for wire compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_app: Option<String>,
    /// Non-empty text input: whether a subsequent field read saw the requested text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_verified: Option<bool>,
    /// A replacement can verify the desired value without sending any input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// Under `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`, HID `Cmd+V` paste was sent without confirming or tapping iOS's
    /// “Allow Paste” prompt; the pasteboard stays preserved until `PASTE_RESTORE_AFTER` and Return was not pressed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paste_prompt_unconfirmed: bool,
    /// Daemon screen observation generation at the time this response was produced (omitted by older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_gen: Option<u64>,
    /// True when the action was rehearsed in `dry_run` control mode without touching the device (`Delivery::NotSent`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// What [`Request::Status`], [`Request::ListElements`], [`Request::ListApps`] and [`Request::AlertCheck`] report, as
/// data ([`Response::Text`]'s `data`). Unknown future `"type"` tags deserialize losslessly into [`Data::Unknown`] so
/// older clients can keep reading responses from newer daemons.
#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Status(StatusData),
    Devices {
        devices: Vec<ListedDevice>,
    },
    Elements {
        elements: Vec<ElementData>,
        /// Matches in the observed tree before the caller's limit. Older daemons do not report this.
        matched_count: Option<usize>,
        truncated: Option<bool>,
        /// True when the underlying accessibility read stopped before reaching the end of the tree.
        incomplete: Option<bool>,
        /// Machine-readable reason when `incomplete` is true (e.g. `element_limit`, `timeout`).
        incomplete_reason: Option<String>,
        /// True when the complete, unfiltered accessibility tree has almost no granular UI controls
        /// (typical of games, maps, WebGL/Canvas views, or custom-drawn surfaces). Omitted when false/unknown.
        sparse_tree: Option<bool>,
    },
    /// Single element hit-tested at a screen point ([`Request::ElementAt`]) or matched on the current accessibility
    /// tree ([`Request::QueryElement`]), or `None` when nothing matched.
    Element {
        element: Option<Box<HitElementData>>,
        /// True when `element` is `None` on a read that cannot prove absence (incomplete tree, empty tree, or
        /// ambiguous flat-tree row scope). Omitted on the wire when `false`.
        absence_unverified: bool,
    },
    ScrollCollection {
        stop_reason: ScrollStop,
        scrolls: u32,
        rows: Vec<ScrollRow>,
        matched: Option<Box<ScrollMatch>>,
    },
    Apps {
        apps: Vec<AppData>,
    },
    /// A system alert in front (its text), or none
    Alert {
        text: Option<String>,
    },
    /// Structured diagnostic report ([`Request::Doctor`]); boxed to keep [`Response`] small.
    Doctor(Box<DoctorReport>),
    /// Structured unified log page with monotonic cursor metadata ([`Request::AppLogs`]); boxed to keep [`Response`] small.
    AppLogs(Box<AppLogsData>),
    /// Structured AFC file transfer summary ([`Request::AfcPull`] / [`Request::AfcPush`]); boxed to keep [`Response`] small.
    AfcTransfer(Box<AfcTransferData>),
    /// Nothing was read: a [`BACKGROUND`] request gave way to an action
    Busy,
    /// A future `Data` variant whose `"type"` tag is not known to this client; preserves the raw JSON object.
    Unknown(serde_json::Value),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum KnownData {
    Status(StatusData),
    Devices {
        devices: Vec<ListedDevice>,
    },
    Elements {
        elements: Vec<ElementData>,
        #[serde(default)]
        matched_count: Option<usize>,
        #[serde(default)]
        truncated: Option<bool>,
        #[serde(default)]
        incomplete: Option<bool>,
        #[serde(default)]
        incomplete_reason: Option<String>,
        #[serde(default)]
        sparse_tree: Option<bool>,
    },
    Element {
        #[serde(default)]
        element: Option<Box<HitElementData>>,
        #[serde(default)]
        absence_unverified: bool,
    },
    ScrollCollection {
        stop_reason: ScrollStop,
        scrolls: u32,
        rows: Vec<ScrollRow>,
        matched: Option<Box<ScrollMatch>>,
    },
    Apps {
        apps: Vec<AppData>,
    },
    Alert {
        text: Option<String>,
    },
    Doctor(Box<DoctorReport>),
    AppLogs(Box<AppLogsData>),
    AfcTransfer(Box<AfcTransferData>),
    Busy,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum KnownDataRef<'a> {
    Status(&'a StatusData),
    Devices {
        devices: &'a [ListedDevice],
    },
    Elements {
        elements: &'a [ElementData],
        #[serde(skip_serializing_if = "Option::is_none")]
        matched_count: &'a Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        truncated: &'a Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        incomplete: &'a Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        incomplete_reason: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sparse_tree: Option<bool>,
    },
    Element {
        element: &'a Option<Box<HitElementData>>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        absence_unverified: bool,
    },
    ScrollCollection {
        stop_reason: &'a ScrollStop,
        scrolls: &'a u32,
        rows: &'a [ScrollRow],
        matched: &'a Option<Box<ScrollMatch>>,
    },
    Apps {
        apps: &'a [AppData],
    },
    Alert {
        text: &'a Option<String>,
    },
    Doctor(&'a DoctorReport),
    AppLogs(&'a AppLogsData),
    AfcTransfer(&'a AfcTransferData),
    Busy,
}

impl Serialize for Data {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Status(s) => KnownDataRef::Status(s).serialize(serializer),
            Self::Devices { devices } => KnownDataRef::Devices { devices }.serialize(serializer),
            Self::Elements { elements, matched_count, truncated, incomplete, incomplete_reason, sparse_tree } => {
                KnownDataRef::Elements {
                    elements,
                    matched_count,
                    truncated,
                    incomplete,
                    incomplete_reason,
                    sparse_tree: sparse_tree.filter(|&v| v),
                }
                .serialize(serializer)
            }
            Self::Element { element, absence_unverified } => {
                KnownDataRef::Element { element, absence_unverified: *absence_unverified }.serialize(serializer)
            }
            Self::ScrollCollection { stop_reason, scrolls, rows, matched } => {
                KnownDataRef::ScrollCollection { stop_reason, scrolls, rows, matched }.serialize(serializer)
            }
            Self::Apps { apps } => KnownDataRef::Apps { apps }.serialize(serializer),
            Self::Alert { text } => KnownDataRef::Alert { text }.serialize(serializer),
            Self::Doctor(report) => KnownDataRef::Doctor(report).serialize(serializer),
            Self::AppLogs(logs) => KnownDataRef::AppLogs(logs).serialize(serializer),
            Self::AfcTransfer(xfer) => KnownDataRef::AfcTransfer(xfer).serialize(serializer),
            Self::Busy => KnownDataRef::Busy.serialize(serializer),
            Self::Unknown(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Data {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(tag) = raw.get("type").and_then(serde_json::Value::as_str) else {
            return Err(serde::de::Error::missing_field("type"));
        };
        match tag {
            "status" | "devices" | "elements" | "element" | "scroll_collection" | "apps" | "alert" | "doctor"
            | "app_logs" | "afc_transfer" | "busy" => {
                let known = KnownData::deserialize(raw).map_err(serde::de::Error::custom)?;
                Ok(match known {
                    KnownData::Status(s) => Self::Status(s),
                    KnownData::Devices { devices } => Self::Devices { devices },
                    KnownData::Elements {
                        elements,
                        matched_count,
                        truncated,
                        incomplete,
                        incomplete_reason,
                        sparse_tree,
                    } => Self::Elements {
                        elements,
                        matched_count,
                        truncated,
                        incomplete,
                        incomplete_reason,
                        sparse_tree: sparse_tree.filter(|&v| v),
                    },
                    KnownData::Element { element, absence_unverified } => Self::Element { element, absence_unverified },
                    KnownData::ScrollCollection { stop_reason, scrolls, rows, matched } => {
                        Self::ScrollCollection { stop_reason, scrolls, rows, matched }
                    }
                    KnownData::Apps { apps } => Self::Apps { apps },
                    KnownData::Alert { text } => Self::Alert { text },
                    KnownData::Doctor(report) => Self::Doctor(report),
                    KnownData::AppLogs(logs) => Self::AppLogs(logs),
                    KnownData::AfcTransfer(xfer) => Self::AfcTransfer(xfer),
                    KnownData::Busy => Self::Busy,
                })
            }
            _ => Ok(Self::Unknown(raw)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ListedDevice {
    pub udid: String,
    pub name: String,
    pub links: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusData {
    pub wda_ready: bool,
    /// `None` when WDA couldn't say (it isn't running)
    pub locked: Option<bool>,
    /// Looks like the lock screen though WDA says unlocked (`locked` is then true too)
    pub possibly_locked: bool,
    /// The foreground app's bundle ID
    pub foreground: Option<String>,
    /// The screen in points, as it is turned now
    pub width: Option<f64>,
    pub height: Option<f64>,
    /// Driven natively (iOS 27 and later without WDA: remoteAXService, HID, CoreDevice)
    #[serde(default)]
    pub native: bool,
}

/// An element on screen: its type, the text it shows, and its box in points (top left, size)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementData {
    #[serde(rename = "type")]
    pub kind: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Detailed metadata for a single hit-tested element ([`Request::ElementAt`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HitElementData {
    #[serde(flatten)]
    pub element: ElementData,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// The names are stable across daemon and MCP languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollStop {
    Interrupted,
    Found,
    End,
    MaxScrolls,
    Limit,
    #[serde(other)]
    Unknown,
}

/// The matched element's visible bounds and an uncovered point in the final viewport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollMatch {
    #[serde(flatten)]
    pub element: ElementData,
    pub point: (f64, f64),
}

/// A row observed along the way. Its original screen coordinates can already be stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollRow {
    #[serde(rename = "type")]
    pub kind: String,
    pub label: String,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppData {
    pub name: String,
    pub bundle_id: String,
}

/// Direction of an AFC file transfer ([`Data::AfcTransfer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfcDirection {
    Pull,
    Push,
}

/// Structured result metadata for [`Request::AfcPull`] and [`Request::AfcPush`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfcTransferData {
    pub direction: AfcDirection,
    pub remote_path: String,
    pub local_rel_path: String,
    pub host_path: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Severity of one diagnostic check inside [`DoctorReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorSeverity {
    Ok,
    Info,
    Warn,
    Fail,
    /// Plain supplementary line with no leading emoji (e.g. `   State: Ready`, `Connected over Wi-Fi`).
    Note,
}

/// One structured check entry inside a [`DoctorSection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Stable machine-readable check key (language-independent).
    pub id: String,
    pub severity: DoctorSeverity,
    /// Localized summary text (without leading emoji or `     → ` hint lines).
    pub message: String,
    /// Optional remediation hints (each rendered on its own `     → ` line).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

/// One logical section of a [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSection {
    /// Stable section key: `connection` | `signing` | `native` | `wda` | `instances` | `extras` | `legacy`.
    pub id: String,
    /// Localized section heading (without leading `== `).
    pub title: String,
    /// When `true`, the section is informational only (e.g. `signing` in native iOS 27+ mode); neither its `Fail` nor
    /// `Warn` checks count toward [`DoctorSummary::failures`] / [`DoctorSummary::warnings`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reference_only: bool,
    pub checks: Vec<DoctorCheck>,
}

/// Connected/target device summary carried by [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorDevice {
    pub udid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ios_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub state: String,
    pub native: bool,
}

/// Aggregate health summary for [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSummary {
    /// `true` iff `failures == 0 && !reconnecting`.
    pub ok: bool,
    pub failures: u32,
    pub warnings: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconnecting: bool,
}

/// Structured single-source diagnostic report returned by [`Request::Doctor`] via [`Data::Doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema_version: u32,
    pub version: String,
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DoctorDevice>,
    pub sections: Vec<DoctorSection>,
    pub summary: DoctorSummary,
    /// Whether the report has been redacted (`false` from daemon; `true` after CLI/diagnose redaction).
    #[serde(default)]
    pub redacted: bool,
}

impl DoctorReport {
    /// Current schema version for [`DoctorReport`].
    pub const SCHEMA_VERSION: u32 = 1;

    /// Computes [`DoctorSummary`] from `sections` and `reconnecting`, ignoring both `Fail` and `Warn` inside
    /// `reference_only` sections.
    pub fn compute_summary(sections: &[DoctorSection], reconnecting: bool) -> DoctorSummary {
        let mut failures = 0u32;
        let mut warnings = 0u32;
        for section in sections {
            if section.reference_only {
                continue;
            }
            for check in &section.checks {
                match check.severity {
                    DoctorSeverity::Fail => failures += 1,
                    DoctorSeverity::Warn => warnings += 1,
                    DoctorSeverity::Ok | DoctorSeverity::Info | DoctorSeverity::Note => {}
                }
            }
        }
        DoctorSummary { ok: failures == 0 && !reconnecting, failures, warnings, reconnecting }
    }

    /// Renders this structured report to the standard localized CLI text output.
    pub fn render_text(&self) -> String {
        let mut out: Vec<String> = Vec::new();
        for section in &self.sections {
            out.push(format!("== {}", section.title));
            for check in &section.checks {
                let mut line = match check.severity {
                    DoctorSeverity::Ok => format!("✅ {}", check.message),
                    DoctorSeverity::Info => format!("ℹ️ {}", check.message),
                    DoctorSeverity::Warn => format!("⚠️ {}", check.message),
                    DoctorSeverity::Fail => format!("❌ {}", check.message),
                    DoctorSeverity::Note => check.message.clone(),
                };
                for hint in &check.hints {
                    line.push_str("\n     → ");
                    line.push_str(hint);
                }
                out.push(line);
            }
        }
        if !self.summary.reconnecting {
            out.push(String::new());
            out.push(if self.summary.failures == 0 {
                ictl_l10n::tr!("全部正常", "All good").into()
            } else {
                ictl_l10n::trf!("{} 项需要处理", "{} item(s) need attention", self.summary.failures)
            });
        }
        out.join("\n")
    }

    /// Recursively applies a redaction function `f` to every text field in this report, sets `redacted = true`, and
    /// returns `true` iff at least one field was modified.
    pub fn redact_with(&mut self, mut f: impl FnMut(&str) -> (String, bool)) -> bool {
        self.redact_with_counted(|s| {
            let (out, changed) = f(s);
            (out, usize::from(changed))
        }) > 0
    }

    /// Recursively applies a counting redaction function `f` to every text field in this report, sets `redacted = true`,
    /// and returns the total redaction count across all fields.
    pub fn redact_with_counted(&mut self, mut f: impl FnMut(&str) -> (String, usize)) -> usize {
        let mut total = 0usize;
        let mut apply = |s: &mut String| {
            let (out, n) = f(s);
            if n > 0 {
                *s = out;
                total += n;
            }
        };
        if let Some(inst) = &mut self.instance {
            apply(inst);
        }
        if let Some(dev) = &mut self.device {
            apply(&mut dev.udid);
            apply(&mut dev.state);
        }
        for section in &mut self.sections {
            apply(&mut section.title);
            for check in &mut section.checks {
                apply(&mut check.message);
                for hint in &mut check.hints {
                    apply(hint);
                }
            }
        }
        self.redacted = true;
        total
    }

    /// Wraps legacy text-only `doctor` output (from an older daemon that omitted `Data::Doctor`) into a valid
    /// single-section [`DoctorReport`].
    pub fn from_legacy_text(text: &str) -> Self {
        let mut checks = Vec::new();
        let mut reconnecting = false;
        let lines: Vec<&str> = text.lines().collect();
        let last_non_empty = lines.iter().rev().find(|l| !l.trim().is_empty()).copied().unwrap_or_default();
        let has_summary_footer = last_non_empty == "全部正常"
            || last_non_empty == "All good"
            || last_non_empty.ends_with("项需要处理")
            || last_non_empty.ends_with("item(s) need attention");

        for (idx, &line) in lines.iter().enumerate() {
            if line.is_empty() && idx + 1 == lines.len().saturating_sub(1) && has_summary_footer {
                continue;
            }
            if has_summary_footer && idx + 1 == lines.len() {
                continue;
            }
            if line == "正在等待手机重新连接" || line == "Waiting for the phone to reconnect" {
                reconnecting = true;
            }
            let (severity, msg) = if let Some(rest) = line.strip_prefix("✅ ") {
                (DoctorSeverity::Ok, rest)
            } else if let Some(rest) = line.strip_prefix("❌ ") {
                (DoctorSeverity::Fail, rest)
            } else if let Some(rest) = line.strip_prefix("⚠️") {
                (DoctorSeverity::Warn, rest.trim_start())
            } else if let Some(rest) = line.strip_prefix("ℹ️") {
                (DoctorSeverity::Info, rest.trim_start())
            } else {
                (DoctorSeverity::Note, line)
            };
            checks.push(DoctorCheck { id: "legacy_line".into(), severity, message: msg.into(), hints: Vec::new() });
        }
        let sections = vec![DoctorSection {
            id: "legacy".into(),
            title: ictl_l10n::tr!("诊断输出（旧版守护进程）", "Diagnostic output (legacy daemon)").into(),
            reference_only: false,
            checks,
        }];
        let summary = Self::compute_summary(&sections, reconnecting);
        Self {
            schema_version: Self::SCHEMA_VERSION,
            version: String::new(),
            os: String::new(),
            arch: String::new(),
            instance: None,
            device: None,
            sections,
            summary,
            redacted: false,
        }
    }
}

/// One structured unified-log entry returned by [`Request::AppLogs`] via [`Data::AppLogs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLogLine {
    pub seq: u64,
    pub age_secs: u64,
    pub process: String,
    pub pid: i64,
    pub level: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<String>,
    pub message: String,
}

/// Structured page of phone unified logs with monotonic cursor pagination metadata ([`Data::AppLogs`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLogsData {
    pub cursor: u64,
    pub dropped: u64,
    pub more: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cursor_reset: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub started_now: bool,
    pub lines: Vec<AppLogLine>,
}

/// Six-stage latency breakdown (milliseconds) for one AI task step (`2A-1`), attached as `data.timings_ms` on the
/// closing `"step"` event in `tasks/<id>.jsonl`.
///
/// `admit` includes any interactive wait for human pause, takeover, or confirmation; `human_wait` reports that human
/// wait separately (omitted on the wire when `0`) so replay and benchmarks can compute pure automation latency
/// (`total - human_wait`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTimingsMs {
    /// Task admission, scope/privacy/sensitive gate checks, and pause/takeover/confirmation wait (includes `human_wait`)
    #[serde(default)]
    pub admit: u64,
    /// Interactive human wait time (confirm prompts, pause, takeover); omitted when zero
    #[serde(default, skip_serializing_if = "crate::request::is_zero_u64")]
    pub human_wait: u64,
    /// Time spent queued waiting for daemon device/lane mutexes (`self.inner`, `self.web`, `self.install`)
    #[serde(default)]
    pub lock_wait: u64,
    /// Device observation time: AX tree reads, screenshots, pre-dispatch security reads, alert checks, app lists
    #[serde(default)]
    pub observe: u64,
    /// Action execution time: HID/WDA touches & text input, app launch/terminate, URL open, install/uninstall, WebEval, logs
    #[serde(default)]
    pub dispatch: u64,
    /// UI settle wait time (`Request::Settle`)
    #[serde(default)]
    pub settle: u64,
    /// Total step wall-clock duration in milliseconds (aligned with the closing `"step"` event's `ms`)
    #[serde(default)]
    pub total: u64,
}

impl StepTimingsMs {
    /// Sum of the five mutually exclusive execution stages (`admit + lock_wait + observe + dispatch + settle`).
    pub fn stage_sum(self) -> u64 {
        self.admit
            .saturating_add(self.lock_wait)
            .saturating_add(self.observe)
            .saturating_add(self.dispatch)
            .saturating_add(self.settle)
    }

    /// Pure automation time with interactive human wait excluded (`total.saturating_sub(human_wait)`).
    pub fn auto_ms(self) -> u64 {
        self.total.saturating_sub(self.human_wait)
    }

    /// Saturating element-wise sum of two [`StepTimingsMs`] breakdowns.
    pub fn saturating_add(self, rhs: Self) -> Self {
        Self {
            admit: self.admit.saturating_add(rhs.admit),
            human_wait: self.human_wait.saturating_add(rhs.human_wait),
            lock_wait: self.lock_wait.saturating_add(rhs.lock_wait),
            observe: self.observe.saturating_add(rhs.observe),
            dispatch: self.dispatch.saturating_add(rhs.dispatch),
            settle: self.settle.saturating_add(rhs.settle),
            total: self.total.saturating_add(rhs.total),
        }
    }
}

impl Response {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text { text: s.into(), outcome: None, data: None, device: None }
    }
    /// Text with its [`Outcome`] (the daemon answers every text request this way)
    pub fn text_with(s: impl Into<String>, outcome: Outcome) -> Self {
        Self::Text { text: s.into(), outcome: Some(Box::new(outcome)), data: None, device: None }
    }
    /// Text with its [`Outcome`] and the same facts as [`Data`]
    pub fn text_data(s: impl Into<String>, outcome: Outcome, data: Option<Data>) -> Self {
        Self::Text { text: s.into(), outcome: Some(Box::new(outcome)), data, device: None }
    }
    pub fn image(jpeg_base64: String, caption: String, geometry: Option<ImageGeometry>) -> Self {
        Self::Image { jpeg_base64, caption, geometry: geometry.map(Box::new), device: None, screen_gen: None }
    }
    pub fn error(s: impl Into<String>) -> Self {
        Self::Error { message: s.into(), retry_as_gesture: false, failure: None }
    }
    pub fn with_device(mut self, dev: Option<ResponseDevice>) -> Self {
        match &mut self {
            Self::Text { device, .. } | Self::Image { device, .. } => *device = dev.map(Box::new),
            Self::Error { .. } => {}
        }
        self
    }
    pub fn device(&self) -> Option<&ResponseDevice> {
        match self {
            Self::Text { device, .. } | Self::Image { device, .. } => device.as_deref(),
            Self::Error { .. } => None,
        }
    }
    /// Attaches the daemon's current screen observation generation to a [`Response::Text`] or [`Response::Image`].
    pub fn with_screen_gen(mut self, generation: u64) -> Self {
        match &mut self {
            Self::Text { outcome, .. } => {
                outcome.get_or_insert_with(|| Box::new(Outcome::default())).screen_gen = Some(generation);
            }
            Self::Image { screen_gen, .. } => *screen_gen = Some(generation),
            Self::Error { .. } => {}
        }
        self
    }
    /// Returns the daemon screen observation generation carried by this response, if any.
    pub fn screen_gen(&self) -> Option<u64> {
        match self {
            Self::Text { outcome: Some(o), .. } => o.screen_gen,
            Self::Image { screen_gen, .. } => *screen_gen,
            Self::Error { failure: Some(f), .. } => f.screen_gen,
            _ => None,
        }
    }
    /// Returns true when the daemon rejected this request in preflight because `expect_screen_gen` was stale.
    pub fn is_stale_screen(&self) -> bool {
        matches!(self, Self::Error { failure: Some(f), .. } if f.stale_screen)
    }
    pub fn with_failure(mut self, delivery: Delivery, stage: FailureStage) -> Self {
        if let Self::Error { failure, .. } = &mut self {
            let prev = *failure;
            let mut next = ActionFailure::new(delivery, stage);
            if let Some(p) = prev
                && p.stale_screen
                && delivery == Delivery::NotSent
                && stage == FailureStage::Preflight
            {
                next.stale_screen = true;
                next.screen_gen = p.screen_gen;
            }
            *failure = Some(next);
        }
        self
    }
    /// Marks a [`Response::Error`] as a preflight `stale_screen` rejection carrying the live daemon `screen_gen`.
    pub fn with_stale_screen(mut self, current_screen_gen: u64) -> Self {
        if let Self::Error { failure, .. } = &mut self {
            *failure = Some(ActionFailure::stale_screen(current_screen_gen));
        }
        self
    }

    pub fn failure_stage(&self) -> Option<FailureStage> {
        match self {
            Self::Error { failure, .. } => failure.map(|f| f.stage),
            _ => None,
        }
    }

    pub fn field_readback(&self, req: &Request) -> Option<&'static str> {
        if !matches!(req, Request::ReplaceText { .. } | Request::FillSecret { .. })
            && !matches!(req, Request::TypeText { text, .. } if !text.is_empty())
        {
            return None;
        }
        match self {
            Self::Text { outcome: Some(o), .. } => o.field_verified.map(|v| if v { "verified" } else { "unverified" }),
            Self::Error { failure: Some(f), .. } if f.stage == FailureStage::Readback => Some("failed"),
            _ => None,
        }
    }

    pub fn paste_prompt_unconfirmed(&self) -> bool {
        matches!(self, Self::Text { outcome: Some(o), .. } if o.paste_prompt_unconfirmed)
    }

    /// Returns `true` when this response came from a `dry_run` rehearsal with zero device side effects.
    pub fn is_dry_run(&self) -> bool {
        matches!(self, Self::Text { outcome: Some(o), .. } if o.dry_run)
    }

    /// For callers reporting a device action. Older daemons have no error classification.
    pub fn delivery(&self, req: &Request) -> Delivery {
        match self {
            Self::Text { outcome: Some(o), .. } if o.dry_run => Delivery::NotSent,
            Self::Text { outcome: Some(o), .. } if matches!(req, Request::TapElement { .. }) && o.tapped_nothing => {
                Delivery::NotSent
            }
            Self::Text { .. } if matches!(req, Request::TypeText { text, submit: false } if text.is_empty()) => {
                Delivery::NotSent
            }
            Self::Text { outcome, .. } if matches!(req, Request::ReplaceText { .. }) => {
                outcome.as_ref().and_then(|o| o.delivery).unwrap_or(Delivery::Unknown)
            }
            Self::Text { .. } if req.reports_delivery() => Delivery::Sent,
            Self::Error { failure: Some(f), .. } => f.delivery,
            _ => Delivery::Unknown,
        }
    }
}

/// Messages after a [`Request::ScreenStream`] answer: one type byte, a 4-byte big-endian length, the payload
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScreenMsg {
    /// JSON: `codec` (WebCodecs string), before the first frame and whenever it changes
    Config = 0,
    /// A keyframe, Annex-B, with its parameter sets
    Key = 1,
    /// Any other frame, Annex-B
    Delta = 2,
    /// JSON: `rotation` in degrees (0, 90, 180, 270: how far the portrait top edge has turned clockwise), when it
    /// becomes known or changes. The video itself is always portrait
    Info = 3,
}

impl ScreenMsg {
    pub fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Config,
            1 => Self::Key,
            2 => Self::Delta,
            3 => Self::Info,
            _ => return None,
        })
    }

    /// The message with its header
    pub fn frame(self, payload: &[u8]) -> Vec<u8> {
        let mut m = Vec::with_capacity(5 + payload.len());
        m.push(self as u8);
        m.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        m.extend_from_slice(payload);
        m
    }
}

/// The byte a [`Request::ScreenStream`] client writes to ask for a keyframe
pub const SCREEN_KEYFRAME: u8 = b'K';
