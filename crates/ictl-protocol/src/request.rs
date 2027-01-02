//! Control protocol request types, bounds, and classification helpers.

use serde::{Deserialize, Serialize};

#[cfg(doc)]
use crate::{
    Response, SCREEN_KEYFRAME, ScreenMsg, TASK, TASK_STEP, TaskEvent, TaskInfo, open_mjpeg_stream, open_screen_stream,
    open_task,
};

/// [`Request::TapElement`] 屏幕上找不到时边滑边找：`down` 看下面的内容（手指往上滑），否则看上面的；最多滑 `max` 次
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollSearch {
    pub down: bool,
    pub max: u32,
}

/// A device step of `setup` the instance holding the device does for it ([`Request::SetupStep`])
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStepKind {
    /// Whether the phone is paired: answers `paired` or `unpaired`
    PairStatus,
    /// Pair with the phone: answers `paired`, or `pending` while the phone waits for "Trust" and the passcode
    Pair,
    /// Show the Developer Mode switch in the phone's settings: answers `revealed`
    DevModeReveal,
    /// Whether Developer Mode is on: answers `on` or `off`
    DevModeStatus,
}

/// How `text` is matched in [`ElementSelector`]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// Exact label/name first, falling back to case-insensitive substring match (default)
    #[default]
    Auto,
    /// Exact label or name match only
    Exact,
    /// Case-insensitive substring match in label, name, or value
    Contains,
}

impl MatchMode {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// How [`Request::TapElement`] activates the matched UI element.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TapMethod {
    /// Default: coordinate HID tap on iOS 27+ Native, W3C coordinate tap on WDA.
    #[default]
    Auto,
    /// Explicit coordinate HID (Native) or W3C (WDA) tap.
    Hid,
    /// Explicit accessibility perform-press action (`AXPTranslatorRequest` type 7 / action 5) on iOS 27+ Native.
    Ax,
}

impl TapMethod {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Optional structural, matching, and container-scoping constraints for [`Request::TapElement`],
/// [`Request::WaitFor`], and [`Request::WaitForDisappearance`]. Omitted from JSON when empty so
/// older daemons accept plain requests unchanged
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementSelector {
    /// Element type (e.g. `Button`, `TextField`, `SearchField`), case-insensitive
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Accessibility identifier (`name`), exact match
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// How `text` is matched (`auto`, `exact`, or `contains`)
    #[serde(default, skip_serializing_if = "MatchMode::is_auto")]
    pub mode: MatchMode,
    /// Restrict matches to elements inside a container or row matching this text/identifier
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "scope_text")]
    pub within: Option<String>,
    /// Restrict matches to elements inside a container of this type (e.g. `Alert`, `Cell`, `TabBar`)
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "scope_text")]
    pub within_kind: Option<String>,
}

fn scope_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let raw = String::deserialize(d)?;
    let s = raw.trim();
    if s.is_empty() {
        return Err(serde::de::Error::custom("scope must be non-empty"));
    }
    Ok(Some(s.to_owned()))
}

impl ElementSelector {
    pub fn has_scope(&self) -> bool {
        self.within.is_some() || self.within_kind.is_some()
    }

    /// An explicitly supplied scope must never turn into a global search.
    pub fn scope_arg(key: &str, raw: Option<&serde_json::Value>) -> Result<Option<String>, String> {
        raw.map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| ictl_l10n::trf!("参数 {key} 要是非空文字", "parameter {key} must be non-empty text"))
        })
        .transpose()
    }

    pub fn is_empty(&self) -> bool {
        self.kind.is_none() && self.id.is_none() && self.mode.is_auto() && !self.has_scope()
    }

    pub fn has_structure(&self) -> bool {
        self.kind.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.id.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
}

/// [`ScrollSearch::max`] 的上限：每次慢滑加等列表停下约 2.5 秒，滑满 15 次也就半分钟出头
pub const MAX_SEARCH_SCROLLS: u32 = 15;
pub const MAX_SCROLL_ROWS: usize = 150;

/// Bounds and matching rules for a standalone list scan. Unknown fields are ignored, as in every other request: keys
/// that apply to all requests (`lang`, `watched`, `cancel_on_close`…) sit beside these, and one a newer client adds
/// would otherwise make an older daemon refuse this request alone
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollCollect {
    pub down: bool,
    pub max_scrolls: u32,
    pub filter: String,
    pub until: String,
    pub limit: usize,
    /// Where to swipe across, in points from the left; the middle of the screen if not given. An iPad split view
    /// scrolls the column swiped in: the sidebar needs an x inside it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

pub(crate) fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// [`Request::Tap`] 一次最多连点几下
pub const MAX_TAP_COUNT: u32 = 10;

fn one() -> u32 {
    1
}

fn is_one(n: &u32) -> bool {
    *n == 1
}
/// [`Request::TapSequence`] 一个手势最多点几个点（同 `iphone_batch` 最多几步）
pub const MAX_SEQUENCE_POINTS: usize = 20;

/// [`Request::Keys`]: most chords in one request, so a batch can't hold the device for long
pub const MAX_KEYS: usize = 64;

/// Longest a hold, swipe or long press may last, in seconds: HID drags are sampled by time, so without a bound one
/// request could hold the device for a long while
pub const MAX_GESTURE_SECONDS: f64 = 10.0;

/// A hardware button name: what `ictl_device::hid::Button::parse` takes, hyphenated spellings included
fn is_button_name(button: &str) -> bool {
    matches!(button, "home" | "lock" | "volume_up" | "volume-up" | "volume_down" | "volume-down")
}

fn check_gesture_seconds(seconds: f64) -> Result<(), String> {
    if !seconds.is_finite() || !(0.0..=MAX_GESTURE_SECONDS).contains(&seconds) {
        return Err(ictl_l10n::trf!(
            "seconds 要在 0 到 {MAX_GESTURE_SECONDS} 之间",
            "seconds must be between 0 and {MAX_GESTURE_SECONDS}"
        ));
    }
    Ok(())
}

/// One key press of [`Request::Keys`], as usages of the HID Keyboard/Keypad page (0x07): the modifiers go down in
/// order, the key down and up, the modifiers up in reverse. Always the whole chord, never a separate down or up: a
/// client that crashes or loses focus can't leave a key held
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyChord {
    pub key: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<u64>,
}

impl KeyChord {
    /// Left Control (0xE0) to right Command (0xE7)
    const MODIFIERS: std::ops::RangeInclusive<u64> = 0xE0..=0xE7;

    /// Whether the usages name keys (below 0x04 are error codes, above 0xE7 is reserved) and no key is there twice
    pub fn is_valid(&self) -> bool {
        (0x04..=0xE7).contains(&self.key)
            && self
                .modifiers
                .iter()
                .enumerate()
                .all(|(i, m)| Self::MODIFIERS.contains(m) && *m != self.key && !self.modifiers[..i].contains(m))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Prepare,
    Down,
    Move,
    Up,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// MCP 的 iphone_status：与 toolkit 相同的文字
    Status,
    /// The phone's own screen video (CoreDevice screen media stream, HEVC, iOS 27 and later) for the control page.
    /// Streaming: the daemon answers one line ([`Response::Text`] when it streams, [`Response::Error`] when it
    /// can't), then sends [`ScreenMsg`] messages on the same connection until either side closes it. The client may
    /// write [`SCREEN_KEYFRAME`] to ask for a keyframe. Use [`open_screen_stream`]
    ScreenStream,
    /// WDA's MJPEG stream (the phone's port 9100) for the control page on iOS 17–26, so the viewer doesn't reach for the
    /// phone itself (D2). Streaming: the daemon answers one line ([`Response::Text`] when it streams,
    /// [`Response::Error`] when it can't), then passes on WDA's HTTP answer, headers and multipart frames as they come,
    /// until either side closes. Use [`open_mjpeg_stream`]
    MjpegStream,
    /// 区域单位为点；None 表示整屏
    Screenshot {
        region: Option<(f64, f64, f64, f64)>,
        /// 守护进程缓存的原始截图不超过这么旧就直接用，不再重新从手机拉取（0 = 总是重截）。
        /// 用于「等界面稳定」之后紧接着截图：`settle_visually` 刚拉过最后一帧。
        /// 为 0 时不写进请求，旧版本守护进程照常认（旧守护进程遇到该字段也会忽略并重截）
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        max_age_ms: u64,
        /// 在截图画幅内部叠加半透明点坐标网格和边缘 `pt` 刻度数字，不改变输出像素尺寸与坐标映射公式。
        /// 为 false 时不写进请求，旧版本守护进程照常认
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        grid: bool,
        /// 在截图上标注本会话最近一次成功坐标点击/长按落点（空心红十字，保留中心像素原色）。
        /// 为 false 时不写进请求，旧版本守护进程照常认
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mark_last_tap: bool,
    },
    ListElements {
        filter: String,
        limit: usize,
        /// 守护进程缓存的元素树不超过这么旧就直接用，不再读（0 = 总是重读）。
        /// 用于「等界面稳定」之后紧接着列元素：Settle 刚读过
        #[serde(default)]
        max_age_ms: u64,
        /// 手机锁着时不自动解锁，直接报错（控制台的只读令牌：只能看，不能让守护进程输入锁屏密码）
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_locked: bool,
    },
    /// Element on top at screen point `(x, y)` in points: a single native hit-test RPC on iOS 27+ (no full tree walk),
    /// or bounding-box lookup on the current element tree under WDA and on the home screen when the hit test names an
    /// element that isn't at the point.
    ElementAt {
        x: f64,
        y: f64,
    },
    /// Instant (zero-poll) element lookup on the current (or `max_age_ms` cached) accessibility tree,
    /// returning `Data::Element { element, absence_unverified }` and `Outcome { screen_gen }`.
    QueryElement {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "is_zero_usize")]
        index: usize,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        max_age_ms: u64,
        #[serde(flatten)]
        selector: ElementSelector,
    },
    /// Inspect successive visible viewports, leaving a matching element on screen.
    ScrollCollect(ScrollCollect),
    Tap {
        x: f64,
        y: f64,
        /// 在这一点连点几下（一个手势），1 = 普通点击。旧版本客户端不带，按 1；为 1 时不写进请求，旧版本守护进程照常认
        #[serde(default = "one", skip_serializing_if = "is_one")]
        count: u32,
    },
    /// 依次点几个点，一个手势（`iphone_batch` 的 `one_gesture`）：同一个键盘上连按。旧版本守护进程不认识，报错，不会只点一部分
    TapSequence {
        points: Vec<(f64, f64)>,
    },
    TapElement {
        text: String,
        index: usize,
        /// 同 ListElements。调用方声明这一串点击不改变界面布局（例如在同一个键盘上连按）时才给
        #[serde(default)]
        max_age_ms: u64,
        /// 屏幕上没有时边滑边找。旧版本守护进程不认识这个字段，只在当前屏幕上找
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll: Option<ScrollSearch>,
        /// Optional type/id/match constraints; omitted when empty for compatibility with older daemons
        #[serde(default, skip_serializing_if = "ElementSelector::is_empty")]
        selector: ElementSelector,
        /// Activation method (`auto` default, `hid`, or `ax`); omitted when `auto` for legacy wire compatibility.
        /// Non-auto values are wrapped in [`crate::TAP_METHOD_GUARDED`] so older daemons fail closed at parse time.
        #[serde(default, skip_serializing_if = "TapMethod::is_auto")]
        method: TapMethod,
    },
    LongPress {
        x: f64,
        y: f64,
        seconds: f64,
    },
    /// `hold`：先在起点按住几秒再移动（拖动图标、列表排序），0 是普通滑动。旧版本守护进程不认识这个字段，当普通滑动做
    Swipe {
        from: (f64, f64),
        to: (f64, f64),
        seconds: f64,
        #[serde(default, skip_serializing_if = "is_zero")]
        hold: f64,
    },
    /// Two-finger zoom/rotation gesture centered at `(x, y)` in logical screen points.
    Pinch {
        x: f64,
        y: f64,
        /// Zoom factor (`0.1..=10.0`; `> 1.0` spreads fingers apart to zoom in, `< 1.0` pinches together to zoom out).
        scale: f64,
        /// Clockwise rotation in degrees (`-360.0..=360.0`, default `0.0`).
        #[serde(default, skip_serializing_if = "is_zero")]
        rotation_deg: f64,
        /// Gesture duration in milliseconds (`100..=10_000`, default `350`).
        duration_ms: u64,
    },
    TypeText {
        text: String,
        submit: bool,
    },
    /// A separate operation so an older daemon cannot silently insert the text instead.
    ReplaceText {
        text: String,
        submit: bool,
    },
    /// Fill a verified `SecureTextField` using an opaque secret handle (`env://ICTL_SECRET_<NAME>`) resolved locally
    /// by the daemon; plaintext never crosses the wire, MCP, or task logs (`1C`).
    FillSecret {
        handle: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        submit: bool,
    },
    PressButton {
        button: String,
    },
    /// A finger that follows the pointer in the web viewer: `down` touches at the point, `move` drags it there, `up`
    /// lifts it there; `prepare` only opens the HID session, so the first touch doesn't wait for it. Over CoreDevice
    /// HID (iOS 27 and later), one report each, so the screen moves while the pointer does
    Touch {
        phase: TouchPhase,
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
    },
    /// Keys pressed one after another as on a hardware keyboard, 1 to [`MAX_KEYS`]. Nothing is pasted or read back, so
    /// it is as fast as [`Self::Touch`]; like it, over CoreDevice HID (iOS 27 and later)
    Keys {
        keys: Vec<KeyChord>,
    },
    ListApps {
        include_system: bool,
    },
    LaunchApp {
        app: String,
    },
    TerminateApp {
        app: String,
    },
    OpenUrl {
        url: String,
    },
    /// 等界面稳定：连续两次读到的元素一样，最多等 `max_ms`。操作后顺带返回界面时先调它
    Settle {
        max_ms: u64,
    },
    /// 查屏幕上有没有挡着的系统弹窗：有就返回提醒文字，没有返回空文字。不带 then 的操作做完后调
    AlertCheck,
    /// 查当前前台 App 的 Bundle ID（在 [`crate::Outcome::foreground_app`] 里），供批量防漂移护栏使用。
    /// `keep_locked`：手机锁着也不解锁（批量中途核对用）；为 false 时不写进请求
    ForegroundApp {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_locked: bool,
    },
    /// 等包含 `text`（或满足 `selector`）的元素出现，最多等 `timeout_ms`（代替 agent 反复截图轮询）
    WaitFor {
        text: String,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "ElementSelector::is_empty")]
        selector: ElementSelector,
    },
    WaitForDisappearance {
        text: String,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "ElementSelector::is_empty")]
        selector: ElementSelector,
    },
    /// Pause automation and notify a human to complete an interactive authentication step (Face ID, Touch ID, 2FA,
    /// login, CAPTCHA) directly on the phone, polling without holding the device lock until auth finishes or times out
    WaitAuth {
        reason: String,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_text: Option<String>,
    },
    /// 运维：守护进程和设备的状态快照（JSON 文本）
    Daemon,
    /// 运维：逐层诊断，返回多行文字
    Doctor,
    Resign {
        force: bool,
    },
    /// What clients of 0.3.2 and earlier send for `unlock-reset`. Answered as [`Request::UnlockResetDevice`] for
    /// the device being controlled: auto-unlock is disabled per device now, and this re-enables that one only
    UnlockReset,
    /// Re-enables auto-unlock for `udid` (a device connected now), or for the device being controlled when it isn't
    /// given; the other devices stay disabled. A UDID only, never a name: names change while devices stay connected,
    /// and the daemon's list of them isn't read again once complete, so a name could pick the wrong device. A request
    /// of its own, not a field on [`Request::UnlockReset`]: a daemon of 0.3.2 or earlier would drop the field and
    /// re-enable every device, while an unknown request is refused
    UnlockResetDevice {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udid: Option<String>,
    },
    /// `setup`'s pairing and Developer Mode steps, done by the instance that holds `udid` (docs/dev/multi-instance-plan.md
    /// 4.5): refused unless it holds that device and no task is active or being opened
    SetupStep {
        udid: String,
        step: SetupStepKind,
    },
    /// `instance add`, to the default instance (docs/dev/multi-instance-plan.md 4.4): select `udid` for good,
    /// only if it is the device controlled or selected now and `expect_token` (the boot id and selection generation
    /// `Request::Daemon` reported, `<boot id>:<generation>`) is still current. Answers the new token. Refused while a
    /// switch is under way
    PinCurrent {
        /// Not `expect_udid`: that name every request may carry is taken off before the request is read
        udid: String,
        expect_token: String,
    },
    /// `wda-bridge`: one connection to WDA's port on the device being controlled, relayed both ways once the answer
    /// line says `streaming`. Refused while a task is active; ended when a task is opened or the device switched
    WdaForward {
        udid: String,
    },
    /// 列出 USB 或 Wi-Fi 连接的设备，标出正在控制哪台
    ListDevices {
        /// Older clients cannot decode Data::Devices. Only send it when requested.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        links: bool,
    },
    Wifi {
        udid: Option<String>,
        on: bool,
    },
    WifiList,
    /// 改为控制另一台设备：`device` 是 UDID、设备名或 `auto`（取消选定，改回自动选）
    SelectDevice {
        device: String,
        /// 发起方（`cli` / `mcp` / `viewer`），仅用于守护进程事件日志；旧客户端不带，旧守护进程忽略
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Developer tools: the phone's unified log. `process` is an app (name or bundle ID) or a process name, empty for
    /// all; `grep` matches message or subsystem; only lines from the last `since_secs` seconds (or all buffered lines
    /// strictly after `after_seq` when `after_seq` is set and `since_secs == 0`)
    AppLogs {
        #[serde(default)]
        process: String,
        #[serde(default)]
        grep: String,
        since_secs: u64,
        limit: usize,
        #[serde(default)]
        errors_only: bool,
        /// Only return entries with `seq > after_seq`, paginated oldest-first with `cursor`/`more`/`dropped`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
    },
    /// Developer tools: list crash reports (filtered by `filter`), or return the one called `name`
    CrashReports {
        #[serde(default)]
        filter: String,
        #[serde(default)]
        name: String,
    },
    /// Developer tools: install a signed .ipa or .app from a path on the daemon's machine
    InstallApp {
        path: String,
    },
    /// Developer tools: remove an app (never the WebDriverAgent runner)
    UninstallApp {
        app: String,
    },
    /// Developer tools: inspectable pages and WebViews (Web Inspector)
    WebTargets,
    /// Developer tools: evaluate JavaScript in a page. `target` is an id from `WebTargets`, or text in its URL or title
    WebEval {
        #[serde(default)]
        target: String,
        expression: String,
        timeout_ms: u64,
    },
    /// Controlled AFC pull: stream a single regular file (`<= 256 MiB`) from the phone's Media directory into the
    /// daemon's `<data_dir>/files/` sandbox.
    AfcPull {
        remote_path: String,
        /// Relative path inside `<data_dir>/files/`; omitted defaults to `pull/<basename>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_rel_path: Option<String>,
    },
    /// Controlled AFC push: stream a single regular file (`<= 256 MiB`) from the daemon's `<data_dir>/files/` sandbox
    /// into an allowlisted device directory (`/Downloads/`, `/PublicStaging/`, `/DCIM/`, `/Books/`, `/Documents/`,
    /// `/Recordings/`).
    AfcPush {
        local_rel_path: String,
        remote_path: String,
    },
    /// Broadcasts a temporary visual overlay annotation (`box` / `point` / `arrow` / `clear`) to connected web viewers
    /// without sending any touch/input to the phone (`2E`). Allowed in `drive`, `dry_run`, and `guide`; refused in
    /// `read_only`.
    Annotate(crate::AnnotationSpec),
    /// Streaming subscription to realtime [`crate::AnnotationEvent`] lines broadcast by the daemon for the controlled
    /// device (`2E`). Answers with a single `Response::Text("streaming")` line followed by newline-delimited JSON
    /// [`crate::AnnotationEvent`] records.
    AnnotationEvents,
    /// Tasks (docs/task-control.md): opens a task bound to the controlled device. Streaming: the daemon answers one
    /// line ([`Response::Text`] whose text is `{"id","token"}`, or [`Response::Error`]), then sends the task's
    /// events (one JSON [`TaskEvent`] per line) until it ends. The connection is the task's lease: when it closes
    /// before the task ended, the task is abandoned. Use [`open_task`]
    TaskOpen {
        title: String,
        /// Who runs it, shown on the control page (`claude`, `codex`, the name of an external platform…)
        #[serde(default)]
        owner: String,
        /// Apps (names or bundle IDs) the task may act in; outside them each action waits for the user. Empty: no
        /// limit
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        apps: Vec<String>,
        /// Progressive safety control mode (`drive` default, `dry_run`, `guide`, `read_only`). Omitted when `drive`
        /// for wire compatibility with older daemons.
        #[serde(default, skip_serializing_if = "crate::ControlMode::is_drive")]
        mode: crate::ControlMode,
        /// The device the opening page shows: the daemon refuses the open when it now controls a different device
        /// (compared under its selection latch). Older daemons ignore the extra key
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udid: Option<String>,
    },
    /// Streaming like [`Request::TaskOpen`]: the task's events so far, then new ones, until it ends
    TaskEvents {
        id: String,
    },
    /// Recent tasks, newest last, as a JSON array of [`TaskInfo`]
    TaskList,
    /// `pause` / `resume` / `takeover` / `handback` / `stop` / `confirm` (with `approve` and the waiting `step`), `say`
    /// (with `text`: a message for the agent, given with its next step, docs/task-control.md 5.7).
    /// The user's: refused with a task's token, or from the task's agent ([`Request::TaskAgent`]), for everything but
    /// `stop`. A daemon older than `say` refuses it as an action it can't do now, and ignores `text`
    TaskControl {
        id: String,
        action: String,
        #[serde(default)]
        step: Option<u64>,
        #[serde(default)]
        approve: bool,
        /// Who asks, for the task's log: `viewer`, `cli`, `owner`…
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// The process the request comes from when it is passed on (the page's API: the local client that called
        /// it); checked like the connection's own process
        #[serde(default, skip_serializing_if = "Option::is_none")]
        for_pid: Option<u32>,
        /// `say`'s message
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// From the process that opened the task, with its token, before it starts the agent: every process it starts
    /// from now on (and the ones those start) is the task's agent, whose control requests are refused
    /// ([`Request::TaskControl`])
    TaskAgent,
    /// With a task's token: the task's id while it is active, an error once it ended or for a token nobody knows.
    /// The viewer lets an agent on another machine use `/mcp` by its task's token alone (docs/task-control.md 7.6)
    TaskCheck,
    /// With the task's token ([`TASK`]): a tool call starts. Waits while the task isn't running, then records the
    /// step; the text is the step number. The calls the tool makes carry it ([`TASK_STEP`]).
    /// Messages the user sent meanwhile (`say`) refuse a tool that acts, their text in the error; with a tool that only
    /// looks they go along when `steer` is set: the text is then [`TaskStepGo`] as JSON (see [`TaskStepGo::parse`])
    TaskStep {
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
        /// The client puts the user's messages in front of the tool's result. Older daemons ignore it and answer the
        /// step number alone; without it a newer daemon keeps the messages for the next tool that acts
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    /// With the task's token: the tool call's result, shown on the page. With `steer`, what the user said while the
    /// tool ran goes back with its result: the text is then [`TaskStepGo`] as JSON instead of `ok`
    TaskStepDone {
        step: u64,
        ok: bool,
        #[serde(default)]
        ms: u64,
        #[serde(default)]
        text: String,
        /// The client puts the user's messages in front of the tool's result (as for [`Request::TaskStep`]). Older
        /// daemons ignore it and answer `ok`; without it a newer daemon keeps the messages for the next step
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    /// With the task's token: waits until the user approves (text) or rejects (error) a sensitive action
    TaskConfirm {
        action: String,
        #[serde(default)]
        detail: String,
    },
    /// With the task's token: what the agent says it is doing, shown with the next step
    TaskNote {
        text: String,
    },
    /// With the task's token: the task ended on its own
    TaskFinish {
        ok: bool,
        #[serde(default)]
        summary: String,
    },
}

/// Longest message the user may give a running task (`say`), in characters
pub const MAX_SAY_CHARS: usize = 2000;
/// Most messages waiting for the agent at once
pub const MAX_SAY_PENDING: usize = 20;

/// What [`Request::TaskStep`] answers: the step, and the user's messages to show the agent first
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStepGo {
    pub step: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub said: Vec<String>,
}

impl TaskStepGo {
    /// The answer's text: the step number alone (as older daemons give it), or this as JSON
    pub fn parse(text: &str) -> Self {
        let t = text.trim();
        if t.starts_with('{') {
            return serde_json::from_str(t).unwrap_or_default();
        }
        Self { step: t.parse().unwrap_or(0), said: Vec::new() }
    }

    /// The text to answer with: the plain step number when there is nothing to say
    pub fn text(&self) -> String {
        if self.said.is_empty() { self.step.to_string() } else { serde_json::to_string(self).unwrap_or_default() }
    }
}

/// Maximum character length of [`Request::WaitAuth::reason`].
pub const MAX_WAIT_AUTH_REASON_CHARS: usize = 200;
/// Minimum allowed [`Request::WaitAuth::timeout_ms`] (10 seconds).
pub const MIN_WAIT_AUTH_TIMEOUT_MS: u64 = 10_000;
/// Maximum allowed [`Request::WaitAuth::timeout_ms`] (10 minutes).
pub const MAX_WAIT_AUTH_TIMEOUT_MS: u64 = 600_000;
/// Default [`Request::WaitAuth::timeout_ms`] (2 minutes).
pub const DEFAULT_WAIT_AUTH_TIMEOUT_MS: u64 = 120_000;

impl Request {
    /// Leave time for the daemon to finish a wireless upload (20 min), re-sign (30 min), or human-in-the-loop
    /// authentication wait (`timeout_ms + 30 s`) and deliver its result. Other requests keep the calling client's
    /// usual deadline.
    pub fn client_timeout(&self, usual: std::time::Duration) -> std::time::Duration {
        match self {
            Self::InstallApp { .. } => std::time::Duration::from_secs(21 * 60),
            Self::Resign { .. } => std::time::Duration::from_secs(31 * 60),
            Self::AfcPull { .. } | Self::AfcPush { .. } => std::time::Duration::from_secs(15 * 60),
            Self::WaitAuth { timeout_ms, .. } => {
                std::time::Duration::from_millis(*timeout_ms).saturating_add(std::time::Duration::from_secs(30))
            }
            _ => usual,
        }
    }

    /// Inputs whose normal reply acknowledges sending the requested gesture or text.
    pub fn reports_delivery(&self) -> bool {
        matches!(
            self,
            Self::Tap { .. }
                | Self::TapSequence { .. }
                | Self::TapElement { .. }
                | Self::TypeText { .. }
                | Self::ReplaceText { .. }
                | Self::FillSecret { .. }
                | Self::Swipe { .. }
                | Self::Pinch { .. }
                | Self::LongPress { .. }
        )
    }

    pub(crate) fn uses_explicit_tap_method(&self) -> bool {
        matches!(self, Self::TapElement { method, .. } if !method.is_auto())
    }

    pub(crate) fn element_selector(&self) -> Option<&ElementSelector> {
        match self {
            Self::TapElement { selector, .. }
            | Self::QueryElement { selector, .. }
            | Self::WaitFor { selector, .. }
            | Self::WaitForDisappearance { selector, .. } => Some(selector),
            _ => None,
        }
    }

    /// Shared by the daemon and the MCP batch preflight, before any earlier steps run.
    pub fn check_required_text(&self) -> Result<(), String> {
        if let Some(sel) = self.element_selector()
            && [sel.within.as_deref(), sel.within_kind.as_deref()].into_iter().flatten().any(|v| v.trim().is_empty())
        {
            return Err(ictl_l10n::tr!("作用域不能为空", "scope must be non-empty").into());
        }
        match self {
            // an empty ReplaceText empties the field
            Self::WaitFor { text, selector, .. } | Self::WaitForDisappearance { text, selector, .. }
                if text.is_empty() && !selector.has_structure() =>
            {
                Err(ictl_l10n::tr!("text 不能为空", "text can't be empty").into())
            }
            Self::TapElement { text, selector, .. } if text.is_empty() && !selector.has_structure() => Err(
                ictl_l10n::tr!("text 不能为空(或指定 kind / id)", "text can't be empty (unless kind or id is given)")
                    .into(),
            ),
            Self::QueryElement { text, selector, .. } if text.trim().is_empty() && !selector.has_structure() => Err(
                ictl_l10n::tr!("text 不能为空(或指定 kind / id)", "text can't be empty (unless kind or id is given)")
                    .into(),
            ),
            Self::WaitAuth { reason, expect_text, .. } => {
                let trimmed = reason.trim();
                if trimmed.is_empty() {
                    return Err(ictl_l10n::tr!("reason 不能为空", "reason can't be empty").into());
                }
                if trimmed.chars().count() > MAX_WAIT_AUTH_REASON_CHARS {
                    return Err(ictl_l10n::trf!(
                        "reason 最多 {MAX_WAIT_AUTH_REASON_CHARS} 个字符",
                        "reason must be at most {MAX_WAIT_AUTH_REASON_CHARS} characters"
                    ));
                }
                if expect_text.as_deref().is_some_and(|t| t.trim().is_empty()) {
                    return Err(ictl_l10n::tr!("expect_text 不能为空", "expect_text can't be empty").into());
                }
                Ok(())
            }
            Self::Pinch { x, y, scale, rotation_deg, duration_ms } => {
                ictl_types::validate_pinch_params(*x, *y, *scale, *rotation_deg, *duration_ms)
                    .map_err(|e| e.to_string())
            }
            Self::AfcPull { remote_path, local_rel_path } => {
                if remote_path.trim().is_empty() || remote_path.contains('\0') {
                    return Err(ictl_l10n::tr!(
                        "remote_path 不能为空且不能包含空字节",
                        "remote_path must be non-empty without NUL bytes"
                    )
                    .into());
                }
                if local_rel_path.as_deref().is_some_and(|p| p.trim().is_empty() || p.contains('\0')) {
                    return Err(ictl_l10n::tr!(
                        "local_rel_path 不能为空且不能包含空字节",
                        "local_rel_path must be non-empty without NUL bytes"
                    )
                    .into());
                }
                Ok(())
            }
            Self::AfcPush { local_rel_path, remote_path } => {
                if local_rel_path.trim().is_empty() || local_rel_path.contains('\0') {
                    return Err(ictl_l10n::tr!(
                        "local_rel_path 不能为空且不能包含空字节",
                        "local_rel_path must be non-empty without NUL bytes"
                    )
                    .into());
                }
                if remote_path.trim().is_empty() || remote_path.contains('\0') {
                    return Err(ictl_l10n::tr!(
                        "remote_path 不能为空且不能包含空字节",
                        "remote_path must be non-empty without NUL bytes"
                    )
                    .into());
                }
                Ok(())
            }
            Self::PressButton { button } if !is_button_name(button) => Err(ictl_l10n::tr!(
                "button 只能是 home / volume_up / volume_down / lock",
                "button must be home / volume_up / volume_down / lock"
            )
            .into()),
            Self::Swipe { seconds, hold, .. } => {
                if !hold.is_finite() || *hold < 0.0 {
                    return Err(ictl_l10n::trf!(
                        "hold 要是不小于 0 的秒数",
                        "hold must be a number of seconds, 0 or more"
                    ));
                }
                // 按住加移动一共多久：HID 两段都要逐个发采样。seconds 自己的范围下面照常查，负数不能靠 hold 凑过去
                if seconds.is_finite() && *seconds >= 0.0 && seconds + hold > MAX_GESTURE_SECONDS {
                    return Err(ictl_l10n::trf!(
                        "seconds 加 hold 不能超过 {MAX_GESTURE_SECONDS} 秒",
                        "seconds plus hold must be at most {MAX_GESTURE_SECONDS} s"
                    ));
                }
                check_gesture_seconds(*seconds)
            }
            Self::LongPress { seconds, .. } => check_gesture_seconds(*seconds),
            Self::Annotate(spec) => spec.validate().map_err(|e| e.to_string()),
            Self::FillSecret { handle, .. } => {
                crate::validate_secret_handle(handle).map(|_| ()).map_err(|e| e.to_string())
            }
            _ => Ok(()),
        }
    }

    /// 会改变手机状态的操作。守护进程忙时排队太久就放弃，免得点击落到已经变了的屏幕上
    /// Every variant is listed (no `_`), so a new request type has to be classified here
    pub fn is_device_action(&self) -> bool {
        match self {
            // only opens the HID session ahead of the finger: nothing on the screen changes
            Self::Touch { phase: TouchPhase::Prepare, .. } => false,
            Self::Tap { .. }
            | Self::ScrollCollect(_)
            | Self::TapElement { .. }
            | Self::TapSequence { .. }
            | Self::LongPress { .. }
            | Self::Swipe { .. }
            | Self::Pinch { .. }
            | Self::TypeText { .. }
            | Self::ReplaceText { .. }
            | Self::FillSecret { .. }
            | Self::PressButton { .. }
            | Self::Touch { .. }
            | Self::Keys { .. }
            | Self::LaunchApp { .. }
            | Self::TerminateApp { .. }
            | Self::OpenUrl { .. }
            | Self::Wifi { .. }
            | Self::SelectDevice { .. }
            | Self::InstallApp { .. }
            | Self::UninstallApp { .. }
            | Self::WebEval { .. }
            | Self::AfcPush { .. } => true,
            Self::Status
            | Self::ScreenStream
            | Self::MjpegStream
            | Self::Screenshot { .. }
            | Self::ListElements { .. }
            | Self::ElementAt { .. }
            | Self::QueryElement { .. }
            | Self::ListApps { .. }
            | Self::Settle { .. }
            | Self::AlertCheck
            | Self::ForegroundApp { .. }
            | Self::WaitFor { .. }
            | Self::WaitForDisappearance { .. }
            | Self::WaitAuth { .. }
            | Self::Daemon
            | Self::Doctor
            | Self::Resign { .. }
            | Self::UnlockReset
            | Self::UnlockResetDevice { .. }
            | Self::SetupStep { .. }
            | Self::WdaForward { .. }
            | Self::PinCurrent { .. }
            | Self::ListDevices { .. }
            | Self::WifiList
            | Self::AppLogs { .. }
            | Self::CrashReports { .. }
            | Self::WebTargets
            | Self::AfcPull { .. }
            | Self::Annotate(_)
            | Self::AnnotationEvents
            | Self::TaskOpen { .. }
            | Self::TaskEvents { .. }
            | Self::TaskList
            | Self::TaskControl { .. }
            | Self::TaskAgent
            | Self::TaskCheck
            | Self::TaskStep { .. }
            | Self::TaskStepDone { .. }
            | Self::TaskConfirm { .. }
            | Self::TaskNote { .. }
            | Self::TaskFinish { .. } => false,
        }
    }
}
