//! CoreDevice HID 会话（iOS 27 起，由开发者镜像里的 `dtuhidd` 提供，免签名）。
//!
//! 坐标统一用点，内部换算成 0..=65535。会话持有显示媒体流：没有它，所有 HID 事件都会被系统静默丢弃，
//! 调用也不报错——只能用截图判断是否生效。
//! 按键表和 ASCII→HID 键码表来自 idevice v0.1.68 `tools/src/hid.rs`（MIT，Copyright Jackson Coxson）。

use std::time::Duration;

use idevice::{
    ReadWrite, RsdService,
    core_device::hid::{
        ButtonState, DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, HidSurface, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT,
        TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient, build_touchscreen_report,
    },
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};

use crate::{DeviceError, Result, Rotation, ScreenSize, limit, media::ScreenMediaStream};

pub const HID_MAX: f64 = 65535.0;

/// HID 硬件按键
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
}

impl Button {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "home" => Self::Home,
            "lock" => Self::Lock,
            "volume_up" | "volume-up" => Self::VolumeUp,
            "volume_down" | "volume-down" => Self::VolumeDown,
            _ => return None,
        })
    }

    /// (usage page, usage code, 按住毫秒)
    fn usage(self) -> (u64, u64, u64) {
        match self {
            Self::Home => (0x0C, 0x40, 80),
            Self::Lock => (0x0C, 0x30, 200),
            Self::VolumeUp => (0x0C, 0xE9, 80),
            Self::VolumeDown => (0x0C, 0xEA, 80),
        }
    }
}

/// 手势时长的上限：再长的按住、拖动都是给错了数
const MAX_GESTURE: f64 = 60.0;

/// 手势的一段时长：负数当 0，超过 [`MAX_GESTURE`] 截到上限；不是有限数（`NaN`、无穷）的不做，
/// `Duration::from_secs_f64` 遇到它会 panic
fn gesture_time(seconds: f64) -> Result<Duration> {
    if !seconds.is_finite() {
        return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
            "手势时长不是有效的数：{seconds}",
            "The gesture's duration isn't a valid number: {seconds}"
        )));
    }
    Ok(Duration::from_secs_f64(seconds.clamp(0.0, MAX_GESTURE)))
}

/// 界面上的点 → HID 归一化坐标。不是有限数的坐标、量不出的屏幕尺寸不换算：`NaN` 会悄悄变成 (0,0)，点到左上角
fn map_point(p: (f64, f64), screen: ScreenSize, rotation: Rotation) -> Result<(u16, u16)> {
    if !(p.0.is_finite() && p.1.is_finite()) {
        return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
            "坐标不是有效的数：({}, {})",
            "The point isn't a valid number: ({}, {})",
            p.0,
            p.1
        )));
    }
    if !(screen.width.is_finite() && screen.height.is_finite() && screen.width > 0.0 && screen.height > 0.0) {
        return Err(DeviceError::InvalidInput(ictl_l10n::text!(
            "屏幕尺寸未知，没法换算坐标",
            "The screen size is unknown, so the point can't be mapped"
        )));
    }
    let (x, y) = rotation.to_portrait(p, screen);
    Ok(to_hid(x, y, screen))
}

/// 点 → HID 归一化坐标
pub fn to_hid(x: f64, y: f64, screen: ScreenSize) -> (u16, u16) {
    let n = |v: f64, max: f64| (v / max * HID_MAX).round().clamp(0.0, HID_MAX) as u16;
    (n(x, screen.width), n(y, screen.height))
}

/// ASCII 字符 → (HID 键盘 usage, 是否要 Shift)，美式布局
pub fn ascii_to_usage(c: char) -> Option<(u64, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u64 - 'a' as u64), false),
        'A'..='Z' => (0x04 + (c as u64 - 'A' as u64), true),
        '1'..='9' => (0x1E + (c as u64 - '1' as u64), false),
        '0' => (0x27, false),
        '\n' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}

/// A character → (usage, modifier) on a German keyboard (QWERTZ, Apple's), for a phone whose hardware keyboard
/// language is German: keys arrive as a hardware keyboard's and are read by that layout. What one key gives alone,
/// under Shift or under Option. Not the dead keys (`^`, `´`, `~`), nor what takes two modifiers (the backslash), nor
/// quotes, which the phone turns into typographic ones
pub fn german_to_usage(c: char) -> Option<(u64, Option<u64>)> {
    const SHIFT: Option<u64> = Some(KEY_LEFT_SHIFT);
    const OPTION: Option<u64> = Some(KEY_LEFT_ALT);
    Some(match c {
        'y' => (0x1D, None),
        'Y' => (0x1D, SHIFT),
        'z' => (0x1C, None),
        'Z' => (0x1C, SHIFT),
        'a'..='z' | 'A'..='Z' | '0'..='9' | ' ' => return us_to_usage(c),
        '!' => (0x1E, SHIFT),
        '§' => (0x20, SHIFT),
        '$' => (0x21, SHIFT),
        '%' => (0x22, SHIFT),
        '&' => (0x23, SHIFT),
        '/' => (0x24, SHIFT),
        '(' => (0x25, SHIFT),
        ')' => (0x26, SHIFT),
        '=' => (0x27, SHIFT),
        'ß' => (0x2D, None),
        '?' => (0x2D, SHIFT),
        'ü' => (0x2F, None),
        'Ü' => (0x2F, SHIFT),
        '+' => (0x30, None),
        '*' => (0x30, SHIFT),
        '#' => (0x31, None),
        'ö' => (0x33, None),
        'Ö' => (0x33, SHIFT),
        'ä' => (0x34, None),
        'Ä' => (0x34, SHIFT),
        ',' => (0x36, None),
        ';' => (0x36, SHIFT),
        '.' => (0x37, None),
        ':' => (0x37, SHIFT),
        '-' => (0x38, None),
        '_' => (0x38, SHIFT),
        // as iOS reads them: `<` is on the key left of 1, `^` on the one beside the left Shift
        '<' => (0x35, None),
        '>' => (0x35, SHIFT),
        '°' => (0x64, SHIFT),
        '@' => (0x0F, OPTION),
        '€' => (0x08, OPTION),
        '[' => (0x22, OPTION),
        ']' => (0x23, OPTION),
        '|' => (0x24, OPTION),
        '{' => (0x25, OPTION),
        '}' => (0x26, OPTION),
        _ => return None,
    })
}

/// [`ascii_to_usage`] as (usage, modifier), without control characters or straight quotes: control characters in a
/// text are text rather than keys to act on, and iOS's Smart Punctuation (on by default) turns `'` and `"` into
/// typographic quotes, which would fail read-back
pub fn us_to_usage(c: char) -> Option<(u64, Option<u64>)> {
    if c.is_control() || matches!(c, '\'' | '"') {
        return None;
    }
    let (usage, shift) = ascii_to_usage(c)?;
    Some((usage, shift.then_some(KEY_LEFT_SHIFT)))
}

/// A keyboard layout: the key a character is on (usage) and the modifier it needs there, if any
pub type Layout = fn(char) -> Option<(u64, Option<u64>)>;

/// Backspace: deletes the character before the cursor
pub const KEY_BACKSPACE: u64 = 0x2A;

const KEY_LEFT_SHIFT: u64 = 0xE1;
const KEY_LEFT_ALT: u64 = 0xE2;
/// 左 Command（HID usage Left GUI）
const KEY_LEFT_GUI: u64 = 0xE3;
const KEY_V: u64 = 0x19;
const KEY_A: u64 = 0x04;

/// How long after the phone has the Indigo client's handshake ([`keys_ready_at`]) the first Indigo HID event waits
/// before sending.
///
/// `RemoteXpcClient::do_handshake` is one-way (no server reply), and `IndigoHidClient` is connected
/// last in [`HidSession::open`]. Sending [`Button::Lock`] right after `connect_rsd` is silently dropped
/// even after waiting 1000 ms post-`media::start` (iPhone16,2, iOS 27.2.1, USB: 0/8 at 0 ms, 0/3 at
/// 5 ms, 0/6 at 10 ms, 0/3 at 15 ms, 3/6 at 20 ms, 5/5 at 50 ms, 3/3 at 100 ms, 20/20 cold at 200 ms,
/// both after daemon restart and after HID idle-close). Applied lazily before the first Indigo event only,
/// so cold touch taps (e.g. 6× per auto-unlock) don't wait for it.
///
/// Counted from when the handshake was *sent*, a link that stalled for longer delivered it together with the
/// key, which was lost: with everything sent to the phone held back from the handshake on (USB), locking
/// worked 9 of 9 times at up to 190 ms and 0 of 3 at 300 ms. Wi-Fi stalls like that now and then (8/10 cold).
const INDIGO_SETTLE: Duration = Duration::from_millis(200);

/// Remaining settle wait before the first Indigo event on a cold session, consuming `ready_at`.
fn take_indigo_wait(ready_at: &mut Option<tokio::time::Instant>, now: tokio::time::Instant) -> Option<Duration> {
    ready_at.take()?.checked_duration_since(now).filter(|d| !d.is_zero())
}

/// How long the phone may take to answer [`reached_phone`]; past it the wait is counted from then on, as it would be
/// without an answer
const REACH_WAIT: Duration = Duration::from_secs(2);

/// Waits until the phone has received everything sent to it so far. HID events and the clients' handshakes get no
/// reply, so when they were sent says nothing about when they arrived; this asks for the list of HID services, which
/// does. All connections of a tunnel share one ordered stream, so the answer covers the Indigo client's too.
/// False when no answer came in [`REACH_WAIT`]
async fn reached_phone<R: ReadWrite>(touch: &mut UniversalHidServiceClient<R>) -> bool {
    match tokio::time::timeout(REACH_WAIT, touch.list_connected_services()).await {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::debug!("HID services not listed: {e}");
            false
        }
        Err(_) => {
            tracing::debug!("HID services not listed within {REACH_WAIT:?}");
            false
        }
    }
}

/// When the first Indigo event may be sent: [`INDIGO_SETTLE`] after the phone has the handshakes sent just now. Also
/// whether the phone answered
async fn keys_ready_at<R: ReadWrite>(touch: &mut UniversalHidServiceClient<R>) -> (tokio::time::Instant, bool) {
    let answered = reached_phone(touch).await;
    (tokio::time::Instant::now() + INDIGO_SETTLE, answered)
}

/// The touchscreen surface touches go to and [`keys_ready_at`], on a new touch client.
///
/// Each display has its own touchscreen surface, `CoreDevice touchscreen(<unique ID>)` (a foldable: 257 for the cover,
/// 258 for the inner display); the fixed 257 reaches the primary display only. The surfaces are listed only when a
/// display was chosen (`display`): a phone with one display keeps 257 and asks nothing new beyond [`keys_ready_at`].
/// Because the surface listing runs on the same ordered tunnel stream after the Indigo client's handshake, a successful
/// reply also proves the phone has received both handshakes, avoiding a second round trip. For a non-primary display
/// (`!primary && id != DEFAULT_HID_DISPLAY`), a failed, timed-out, or missing surface listing returns an error rather
/// than silently sending touches to the primary touchscreen (257). For the primary display, when the listing isn't
/// answered in [`REACH_WAIT`], its answer may still be on its way: the reach check would take it for its own and every
/// later `wait_arrived` would return one answer early, so the phone is then treated as one that doesn't answer
async fn surface_and_keys_ready<R: ReadWrite>(
    client: &mut UniversalHidServiceClient<R>,
    display: Option<&crate::display::DeviceDisplay>,
) -> Result<(u64, (tokio::time::Instant, bool))> {
    let Some(target) = display else {
        return Ok((DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, keys_ready_at(client).await));
    };
    let secondary = !target.primary && target.id != crate::display::DEFAULT_HID_DISPLAY;
    let listed = match tokio::time::timeout(REACH_WAIT, client.list_connected_services()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            if secondary {
                return Err(DeviceError::Idevice(format!(
                    "HID surfaces for display {} ({}) not listed: {e}",
                    target.id, target.unique_id
                )));
            }
            tracing::warn!("HID surfaces not listed, touching the main touchscreen: {e}");
            return Ok((DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, (tokio::time::Instant::now() + INDIGO_SETTLE, false)));
        }
        Err(_) => {
            if secondary {
                return Err(DeviceError::Idevice(format!(
                    "HID surfaces for display {} ({}) not listed within {REACH_WAIT:?}",
                    target.id, target.unique_id
                )));
            }
            tracing::warn!("HID surfaces not listed within {REACH_WAIT:?}, touching the main touchscreen");
            return Ok((DIGITIZER_SURFACE_MAIN_TOUCHSCREEN, (tokio::time::Instant::now() + INDIGO_SETTLE, false)));
        }
    };
    let ready = (tokio::time::Instant::now() + INDIGO_SETTLE, true);
    let avail = listed
        .iter()
        .map(|x| format!("{} {}", x.service_id, x.product.as_deref().unwrap_or("?")))
        .collect::<Vec<_>>()
        .join("; ");
    let surface = match find_touch_surface(&listed, &target.unique_id) {
        Some(surface) => {
            tracing::info!("HID session for display {}: touchscreen surface {surface} (of {avail})", target.id);
            surface
        }
        None if secondary => {
            tracing::warn!(
                "HID touchscreen surface for display {} ({}) not found (available: {avail})",
                target.id,
                target.unique_id
            );
            return Err(DeviceError::Idevice(format!(
                "HID touchscreen surface for display {} ({}) not found",
                target.id, target.unique_id
            )));
        }
        None => {
            tracing::warn!(
                "HID touchscreen surface for primary display {} ({}) not found (of {avail}), touching the main touchscreen",
                target.id,
                target.unique_id
            );
            DIGITIZER_SURFACE_MAIN_TOUCHSCREEN
        }
    };
    Ok((surface, ready))
}

/// Tracks confirmed vs. tentative finger contact and any held modifier key on an active [`HidSession`].
///
/// - `contact`: last coordinate whose `CONTACT` packet definitely completed (used BOTH for `close()`'s RELEASE and
///   exposed via [`HidSession::contact`] -> `lost_contact` -> `finish_at` CONTACT+RELEASE on the next session).
/// - `tentative_contact`: start coordinate recorded right before awaiting sample 0 of a `drag` when no finger is down
///   yet; ONLY used by `close()` to send a harmless RELEASE if sample 0 was cancelled mid-write, and NEVER exposed via
///   [`HidSession::contact`] so a stalled/timed-out tunnel cannot trigger a phantom tap (`finish_at`) at the drag
///   start on the next session.
/// - `held_modifier`: modifiers (in the order they were pressed) currently held down or potentially left down by a
///   cancelled or failed keyboard call; released in reverse before the next keyboard call and on [`HidSession::close`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct InputRecovery {
    contact: Option<(u16, u16)>,
    tentative_contact: Option<(u16, u16)>,
    held_modifier: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    ReleaseModifier(u64),
    LiftFinger(u16, u16),
}

impl InputRecovery {
    /// Confirmed finger-down coordinate exposed to `Tunnel::hid_contact()` -> `lost_contact` -> `finish_at`.
    /// Intentionally excludes `tentative_contact` so an unconfirmed sample-0 cancellation cannot cause a phantom tap.
    fn confirmed_contact(&self) -> Option<(u16, u16)> {
        self.contact
    }

    /// Consumes tracked recovery state into the ordered compensating events [`HidSession::close`] sends before stopping
    /// the media stream: modifier Up first, then a harmless finger RELEASE for either a confirmed or tentative contact.
    fn take_close_actions(&mut self) -> Vec<CloseAction> {
        let mut actions: Vec<_> = self.held_modifier.drain(..).rev().map(CloseAction::ReleaseModifier).collect();
        let lift = self.contact.take().or(self.tentative_contact.take());
        self.tentative_contact = None;
        if let Some((x, y)) = lift {
            actions.push(CloseAction::LiftFinger(x, y));
        }
        actions
    }
}

pub struct HidSession {
    /// The display the gate's screen stream is for ([`crate::display`])
    display_id: i64,
    /// 设备竖放时的尺寸：HID 触摸坐标按竖放归一化
    pub screen: ScreenSize,
    /// 界面现在转了多少；点击、拖动的坐标是界面上的，发出去前按它换算回竖放（调用方每次操作前设）
    pub rotation: Rotation,
    recovery: InputRecovery,
    stream: Option<ScreenMediaStream>,
    /// The screen video's bitrate cap, set when it started ([`crate::media::FULL_BITRATE`])
    max_bitrate: u32,
    touch: Touch,
    indigo: IndigoHidClient<Box<dyn ReadWrite>>,
    /// Deadline before the first Indigo event on this session (`None` once waited or elapsed).
    indigo_ready_at: Option<tokio::time::Instant>,
    /// The phone answers [`reached_phone`]. Not asked again once it didn't: a late answer would be taken for the next
    /// one's
    answers: bool,
}

impl HidSession {
    pub(crate) async fn open(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
        screen: ScreenSize,
        max_bitrate: u32,
        display: Option<crate::display::DeviceDisplay>,
    ) -> Result<Self> {
        let display_id = display.as_ref().map_or(crate::display::DEFAULT_HID_DISPLAY, |d| d.id);
        // The HID gate: touches reach only the display this stream is for (a foldable's inner one is display 2)
        let stream = crate::media::start(adapter, handshake, display_id, max_bitrate).await?;
        // 时限加在这里而不是外层：外层取消会直接丢掉媒体流，走不到下面的 stop
        let clients =
            limit(ictl_l10n::text!("连接 HID 服务", "connect to the HID service"), Duration::from_secs(20), async {
                // backboardd 要一点时间把 HID 设备和刚授权的媒体流对上
                tokio::time::sleep(Duration::from_millis(300)).await;
                let mut client = UniversalHidServiceClient::connect_rsd(adapter, handshake).await?;
                let indigo = IndigoHidClient::connect_rsd(adapter, handshake).await?;
                let (surface, ready) = surface_and_keys_ready(&mut client, display.as_ref()).await?;
                let touch = Touch { client, surface };
                Ok::<_, DeviceError>((touch, indigo, ready))
            })
            .await;
        match clients {
            Ok((touch, indigo, (indigo_ready_at, answers))) => Ok(Self {
                display_id,
                screen: screen.portrait(),
                rotation: Rotation::Portrait,
                recovery: InputRecovery::default(),
                stream: Some(stream),
                max_bitrate,
                touch,
                indigo,
                indigo_ready_at: Some(indigo_ready_at),
                answers,
            }),
            Err(e) => {
                // 媒体流已经起来了：不停掉的话手机端会一直挂着它
                stream.stop().await;
                Err(e)
            }
        }
    }

    /// Waits out [`INDIGO_SETTLE`] once before the first Indigo event on a newly opened session.
    async fn wait_indigo_ready(&mut self) {
        if let Some(wait) = take_indigo_wait(&mut self.indigo_ready_at, tokio::time::Instant::now()) {
            tokio::time::sleep(wait).await;
        }
    }

    /// The display this session's touches go to
    pub fn display_id(&self) -> i64 {
        self.display_id
    }

    /// Waits until the phone has received the events sent so far, for a limited time
    pub async fn wait_arrived(&mut self) {
        if self.answers {
            // cancelled halfway, the answer is still to come: not asked again either
            self.answers = false;
            self.answers = reached_phone(&mut self.touch.client).await;
        }
    }

    /// 界面上的点 → HID 归一化坐标（先按 [`Self::rotation`] 换算回竖放），见 [`map_point`]
    fn hid_point(&self, p: (f64, f64)) -> Result<(u16, u16)> {
        map_point(p, self.screen, self.rotation)
    }

    pub async fn tap(&mut self, x: f64, y: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        limit(ictl_l10n::text!("HID 点击", "HID tap"), Duration::from_secs(10), async {
            Ok(self.touch.tap(hx, hy).await?)
        })
        .await
    }

    /// 拖动：按时长换算采样数（每 20ms 一个点，至少 10 个），太快会被识别成点击。
    /// 在本层循环发采样点并实时记录最后落点 `self.recovery`，中途报错、超时或取消时 `close()` / 恢复逻辑能按真实位置抬指
    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), seconds: f64) -> Result<()> {
        let (x1, y1) = self.hid_point(from)?;
        let (x2, y2) = self.hid_point(to)?;
        let moving = gesture_time(seconds)?;
        let steps = ((moving.as_secs_f64() * 1000.0 / 20.0).round() as u32).max(10);
        let d = moving + Duration::from_secs(10);
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 拖动", "HID drag"), d, async {
            send_drag_samples(recovery, (x1, y1), (x2, y2), steps, Duration::from_millis(20), touch).await
        })
        .await
    }

    /// 按住再拖：按下后在起点按住 `hold` 秒（和 [`Self::long_press`] 一样每 100 毫秒重报一次位置），不抬起，接着
    /// 像 [`Self::drag`] 一样移到终点抬起并全程追踪 `self.recovery`。拖动主屏幕图标、列表排序这类要先长按才能拖的
    pub async fn held_drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        let (x1, y1) = self.hid_point(from)?;
        let (x2, y2) = self.hid_point(to)?;
        let held = gesture_time(hold)?;
        let moving = gesture_time(seconds)?;
        let steps = ((moving.as_secs_f64() * 1000.0 / 20.0).round() as u32).max(10);
        let d = held + moving + Duration::from_secs(10);
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 按住拖动", "HID held drag"), d, async {
            let end = tokio::time::Instant::now() + held;
            touch.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x1, y1, None).await?;
            // the finger is down: if this fails or times out from here on, closing the session lifts it
            recovery.tentative_contact = None;
            recovery.contact = Some((x1, y1));
            while tokio::time::Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(100).min(end - tokio::time::Instant::now())).await;
                touch.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x1, y1, None).await?;
            }
            // Start dragging from (x1, y1) with the finger still down, advancing `contact` at every sample.
            send_drag_samples(recovery, (x1, y1), (x2, y2), steps, Duration::from_millis(20), touch).await
        })
        .await
    }

    /// One sample of a finger that follows the user's pointer (the web viewer): `contact` true puts the finger at the
    /// point (the first one touches down, later ones move it), false lifts it there. iOS works out taps, long presses
    /// and the speed of a swipe from these samples and their timing, the same way as from a real finger
    pub async fn touch(&mut self, contact: bool, x: f64, y: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        let state = if contact { TOUCHSCREEN_STATE_CONTACT } else { TOUCHSCREEN_STATE_RELEASE };
        limit(ictl_l10n::text!("HID 触摸", "HID touch"), Duration::from_secs(5), async {
            self.touch.send_touchscreen(state, hx, hy, None).await?;
            self.recovery.tentative_contact = None;
            self.recovery.contact = contact.then_some((hx, hy));
            Ok(())
        })
        .await
    }

    /// Where a finger is confirmed down (HID coordinates), if one is (excludes tentative sample-0 contact)
    pub fn contact(&self) -> Option<(u16, u16)> {
        self.recovery.confirmed_contact()
    }

    /// Ends the gesture a session lost with its connection left with a finger down at `(x, y)` (HID coordinates): a
    /// touch and a release there. Until a whole touch arrives through the new session the phone keeps the old finger
    /// and the next gesture is lost (iPhone19,7, iOS 27.2.1: the first drag after unplugging during a viewer drag
    /// didn't turn the page, 6 of 6, up to 14 s later; the second always did). A release alone doesn't end it
    pub async fn finish_at(&mut self, (x, y): (u16, u16)) -> Result<()> {
        limit(ictl_l10n::text!("HID 触摸", "HID touch"), Duration::from_secs(5), async {
            self.touch.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(self.touch.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None).await?)
        })
        .await
    }

    /// 长按：按下，按住 `seconds` 秒，抬起。按住时每 100 毫秒重报一次位置：只报一次的话，有的 App（微信）
    /// 会当成轻点（iCTRL 的做法）
    pub async fn long_press(&mut self, x: f64, y: f64, seconds: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        let held = gesture_time(seconds)?;
        limit(ictl_l10n::text!("HID 长按", "HID long press"), held + Duration::from_secs(10), async {
            let end = tokio::time::Instant::now() + held;
            self.touch.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, hx, hy, None).await?;
            self.recovery.tentative_contact = None;
            self.recovery.contact = Some((hx, hy));
            while tokio::time::Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(100).min(end - tokio::time::Instant::now())).await;
                self.touch.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, hx, hy, None).await?;
            }
            self.touch.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, hx, hy, None).await?;
            self.recovery.contact = None;
            Ok(())
        })
        .await
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        let (page, code, hold) = button.usage();
        limit(ictl_l10n::text!("HID 按键", "HID key press"), Duration::from_secs(10), async {
            self.wait_indigo_ready().await;
            self.indigo.send_button(page, code, ButtonState::Down).await?;
            // held from when the phone has it: released in the same instant, as a stalled link delivers the two, the
            // press does nothing (power key held back 400 ms over USB: 0 of 4)
            self.wait_arrived().await;
            tokio::time::sleep(Duration::from_millis(hold)).await;
            Ok(self.indigo.send_button(page, code, ButtonState::Up).await?)
        })
        .await
    }

    /// 只能输入美式键盘直接按得出的 ASCII；有不支持的字符时一个都不输
    pub async fn type_ascii(&mut self, text: &str) -> Result<()> {
        let keys: Vec<_> = text
            .chars()
            .map(|c| {
                ascii_to_usage(c).ok_or_else(|| {
                    DeviceError::InvalidInput(ictl_l10n::textf!(
                        "HID 不能输入字符 {c:?}",
                        "HID can't type the character {c:?}"
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let d = Duration::from_secs(10) + Duration::from_millis(50 * keys.len() as u64);
        limit(ictl_l10n::text!("HID 输入", "HID typing"), d, self.send_keys(keys)).await
    }

    /// 按 Cmd-V（硬件键盘的粘贴）：按住 Cmd，按一下 V，松开 Cmd。手机不确认收到，粘没粘上只能看屏幕
    /// （iPhone16,2 / iOS 27.2.1 实测会触发粘贴，见 [`crate::Tunnel::paste_text`]）
    pub async fn paste_shortcut(&mut self) -> Result<()> {
        self.command_shortcut(KEY_V, ictl_l10n::tr!("HID 粘贴", "HID paste")).await
    }

    pub async fn select_all(&mut self) -> Result<()> {
        self.command_shortcut(KEY_A, ictl_l10n::tr!("HID 全选", "HID select all")).await
    }

    /// Delete (Backspace): with text selected, deletes it
    pub async fn delete_backward(&mut self) -> Result<()> {
        const DELETE: u64 = 0x2a;
        limit("HID Delete", Duration::from_secs(10), self.send_keys(vec![(DELETE, false)])).await
    }

    pub async fn collapse_selection(&mut self) -> Result<()> {
        const RIGHT_ARROW: u64 = 0x4f;
        limit("HID Right Arrow", Duration::from_secs(10), self.send_keys(vec![(RIGHT_ARROW, false)])).await
    }

    async fn command_shortcut(&mut self, key: u64, name: &str) -> Result<()> {
        limit(name.to_owned(), Duration::from_secs(10), async {
            self.wait_indigo_ready().await;
            send_command_shortcut_with(&mut self.recovery.held_modifier, key, &mut self.indigo).await
        })
        .await
    }

    /// Keys by usage, each with the modifiers it is pressed under (at most one from a [`Layout`], any number from the
    /// user's own keyboard), `gap` between them: for a layout other than the US one of [`Self::type_ascii`]
    pub async fn type_usages<M>(&mut self, keys: Vec<(u64, M)>, gap: Duration) -> Result<()>
    where
        M: IntoIterator<Item = u64> + Send,
    {
        let d = Duration::from_secs(10) + Duration::from_millis(50 * keys.len() as u64);
        limit(ictl_l10n::text!("HID 输入", "HID typing"), d, async {
            if keys.is_empty() && self.recovery.held_modifier.is_empty() {
                return Ok(());
            }
            self.wait_indigo_ready().await;
            send_chords_with(&mut self.recovery.held_modifier, keys, gap, &mut self.indigo).await
        })
        .await
    }

    async fn send_keys(&mut self, keys: Vec<(u64, bool)>) -> Result<()> {
        if keys.is_empty() && self.recovery.held_modifier.is_empty() {
            return Ok(());
        }
        self.wait_indigo_ready().await;
        send_keys_with(&mut self.recovery.held_modifier, keys, Duration::from_millis(12), &mut self.indigo).await
    }

    /// 屏幕媒体流的画面（控制台用）；流已经停了时为 None
    /// The screen video's bitrate cap (bit/s): to change it, close the session and open another
    pub fn max_bitrate(&self) -> u32 {
        self.max_bitrate
    }

    pub fn screen_feed(&self) -> Option<crate::ScreenFeed> {
        self.stream.as_ref().map(|s| s.feed())
    }

    /// 停止屏幕媒体流。必须调用：直接丢掉的话手机端一直挂着这个会话（见 [`crate::Tunnel`]）
    pub async fn close(mut self) -> bool {
        let mut indigo_dead = false;
        for action in self.recovery.take_close_actions() {
            match action {
                // one wait for a dead stream, not one per modifier: the caller holds the device lock
                CloseAction::ReleaseModifier(_) if indigo_dead => {}
                CloseAction::ReleaseModifier(usage) => {
                    let up = tokio::time::timeout(
                        Duration::from_millis(500),
                        self.indigo.send_keyboard(usage, ButtonState::Up),
                    )
                    .await;
                    indigo_dead = !matches!(up, Ok(Ok(())));
                }
                CloseAction::LiftFinger(x, y) => {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(500),
                        self.touch.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None),
                    )
                    .await;
                }
            }
        }
        if let Some(s) = self.stream.take() {
            return s.stop().await;
        }
        false
    }
}

/// The touch client and the touchscreen surface its reports go to ([`find_touch_surface`])
struct Touch {
    client: UniversalHidServiceClient<Box<dyn ReadWrite>>,
    surface: u64,
}

impl Touch {
    async fn send_touchscreen(
        &mut self,
        state: u8,
        x: u16,
        y: u16,
        timestamp: Option<u64>,
    ) -> std::result::Result<(), idevice::IdeviceError> {
        self.client.send_report(self.surface, build_touchscreen_report(state, x, y, timestamp)).await
    }

    /// As `UniversalHidServiceClient::tap`: a contact, a 50 ms hold, a release
    async fn tap(&mut self, x: u16, y: u16) -> std::result::Result<(), idevice::IdeviceError> {
        self.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None).await
    }
}

impl TouchSender for Touch {
    async fn send_touch(&mut self, state: u8, x: u16, y: u16) -> Result<()> {
        Ok(self.send_touchscreen(state, x, y, None).await?)
    }
}

/// The touchscreen surface of the display with `unique_id`: the one whose product is
/// `CoreDevice touchscreen(<unique_id>)`, if listed among the device's HID surfaces
fn find_touch_surface(surfaces: &[HidSurface], unique_id: &str) -> Option<u64> {
    let want = format!("touchscreen({unique_id})");
    surfaces
        .iter()
        .find(|s| s.product.as_deref().is_some_and(|p| p.to_ascii_lowercase().ends_with(&want.to_ascii_lowercase())))
        .map(|s| s.service_id)
}

/// `CoreDevice touchscreen(<unique_id>)`; the main touchscreen (257) when there is no display or no such surface
#[cfg(test)]
fn touch_surface(surfaces: &[HidSurface], unique_id: Option<&str>) -> u64 {
    unique_id.and_then(|u| find_touch_surface(surfaces, u)).unwrap_or(DIGITIZER_SURFACE_MAIN_TOUCHSCREEN)
}

trait TouchSender: Send {
    fn send_touch(&mut self, state: u8, x: u16, y: u16) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl<R: ReadWrite> TouchSender for UniversalHidServiceClient<R> {
    async fn send_touch(&mut self, state: u8, x: u16, y: u16) -> Result<()> {
        Ok(self.send_touchscreen(state, x, y, None).await?)
    }
}

trait KeySender: Send {
    fn send_key(&mut self, usage: u64, state: ButtonState) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl<R: ReadWrite> KeySender for IndigoHidClient<R> {
    async fn send_key(&mut self, usage: u64, state: ButtonState) -> Result<()> {
        Ok(self.send_keyboard(usage, state).await?)
    }
}

/// Sends `steps` linearly interpolated touchscreen contact samples from `(x1, y1)` to `(x2, y2)`, a final contact at
/// `(x2, y2)`, and a release, updating `recovery.contact` after every completed sample so a mid-drag error, timeout, or
/// cancellation still knows the exact last touched coordinate for finger-lift recovery.
///
/// On `i == 0` when no finger is down yet (`drag`), the start coordinate is staged in `recovery.tentative_contact`
/// before awaiting so cancelling mid-write lets `close()` send a harmless `RELEASE` without promoting it to confirmed
/// `recovery.contact` (preventing a stalled tunnel from triggering a phantom tap via `lost_contact` / `finish_at` on
/// the next session).
async fn send_drag_samples<S: TouchSender>(
    recovery: &mut InputRecovery,
    (x1, y1): (u16, u16),
    (x2, y2): (u16, u16),
    steps: u32,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    let steps = steps.max(1);
    for i in 0..steps {
        let t = f64::from(i) / f64::from(steps);
        let x = (f64::from(x1) + (f64::from(x2) - f64::from(x1)) * t).round() as u16;
        let y = (f64::from(y1) + (f64::from(y2) - f64::from(y1)) * t).round() as u16;
        if i == 0 && recovery.contact.is_none() {
            recovery.tentative_contact = Some((x, y));
            let res = sender.send_touch(TOUCHSCREEN_STATE_CONTACT, x, y).await;
            recovery.tentative_contact = None;
            res?;
            recovery.contact = Some((x, y));
        } else {
            sender.send_touch(TOUCHSCREEN_STATE_CONTACT, x, y).await?;
            recovery.tentative_contact = None;
            recovery.contact = Some((x, y));
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
    sender.send_touch(TOUCHSCREEN_STATE_CONTACT, x2, y2).await?;
    recovery.contact = Some((x2, y2));
    sender.send_touch(TOUCHSCREEN_STATE_RELEASE, x2, y2).await?;
    recovery.contact = None;
    recovery.tentative_contact = None;
    Ok(())
}

/// Releases the modifiers recorded in `held_modifier`, last pressed first. Each one is tried even if another fails;
/// those that failed stay recorded for the next keyboard call or [`HidSession::close`].
async fn release_held_modifier<S: KeySender>(held_modifier: &mut Vec<u64>, sender: &mut S) -> Result<()> {
    let mut result = Ok(());
    for i in (0..held_modifier.len()).rev() {
        match sender.send_key(held_modifier[i], ButtonState::Up).await {
            Ok(()) => {
                held_modifier.remove(i);
            }
            Err(e) => result = result.and(Err(e)),
        }
    }
    result
}

/// Sends a Command (`KEY_LEFT_GUI`) shortcut as one chord ([`send_chords_with`]).
async fn send_command_shortcut_with<S: KeySender>(
    held_modifier: &mut Vec<u64>,
    key: u64,
    sender: &mut S,
) -> Result<()> {
    send_chords_with(held_modifier, vec![(key, [KEY_LEFT_GUI])], Duration::ZERO, sender).await
}

/// [`send_chords_with`] for keys that are pressed alone or under Shift.
async fn send_keys_with<S: KeySender>(
    held_modifier: &mut Vec<u64>,
    keys: Vec<(u64, bool)>,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    let keys = keys.into_iter().map(|(usage, shift)| (usage, shift.then_some(KEY_LEFT_SHIFT))).collect();
    send_chords_with(held_modifier, keys, delay, sender).await
}

/// Sends each key as an atomic chord: its modifiers down in order, the key down and up, the modifiers up in reverse;
/// `delay` between chords. Modifiers left over from an earlier call are released first, and those of the current chord
/// are in `held_modifier` from before their Down until their Up, so neither an error nor a cancellation leaves one
/// stuck down on the device.
async fn send_chords_with<S: KeySender, M: IntoIterator<Item = u64>>(
    held_modifier: &mut Vec<u64>,
    keys: Vec<(u64, M)>,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    release_held_modifier(held_modifier, sender).await?;
    // collected first: the caller's iterators needn't live across an await
    let keys: Vec<(u64, Vec<u64>)> = keys.into_iter().map(|(usage, m)| (usage, m.into_iter().collect())).collect();
    for (i, (usage, modifiers)) in keys.into_iter().enumerate() {
        if i > 0 && !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let sent = async {
            for modifier in modifiers {
                held_modifier.push(modifier);
                sender.send_key(modifier, ButtonState::Down).await?;
            }
            // a modifier pressed as the key itself: let go of below with the others, so it can't stay down either
            if (0xE0..=0xE7).contains(&usage) {
                held_modifier.push(usage);
                return sender.send_key(usage, ButtonState::Down).await;
            }
            sender.send_key(usage, ButtonState::Down).await?;
            sender.send_key(usage, ButtonState::Up).await
        }
        .await;
        let released = release_held_modifier(held_modifier, sender).await;
        sent?;
        released?;
    }
    Ok(())
}

impl Drop for HidSession {
    fn drop(&mut self) {
        if self.stream.is_some() {
            tracing::warn!(
                "{}",
                ictl_l10n::log_tr!(
                    "HID 会话没有 close() 就被丢掉，手机端的屏幕媒体流会一直挂着（不自动锁屏），需拔插或重开一次 HID 清掉",
                    "HID session dropped without close(): the phone keeps its screen media stream open (no auto-lock); replug or open HID once more to clear it"
                )
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(id: u64, product: &str) -> HidSurface {
        HidSurface {
            service_id: id,
            product: Some(product.into()),
            primary_usage: Some(4),
            primary_usage_page: Some(13),
        }
    }

    #[test]
    fn touches_go_to_the_surface_of_the_chosen_display() {
        // as the iPhone Duo (iPhone19,4, iOS 27.2.1) lists them, unfolded
        let list = [
            surface(257, "CoreDevice touchscreen(987-654-321)"),
            surface(258, "CoreDevice touchscreen(123-456-789)"),
            surface(512, "CoreDevice keyboard"),
        ];
        assert_eq!(touch_surface(&list, Some("123-456-789")), 258);
        assert_eq!(touch_surface(&list, Some("987-654-321")), 257);
        assert_eq!(touch_surface(&list, None), DIGITIZER_SURFACE_MAIN_TOUCHSCREEN);
        assert_eq!(touch_surface(&list, Some("unknown")), DIGITIZER_SURFACE_MAIN_TOUCHSCREEN);
        assert_eq!(touch_surface(&[], Some("123-456-789")), DIGITIZER_SURFACE_MAIN_TOUCHSCREEN);
    }

    const SCREEN: ScreenSize = ScreenSize { width: 430.0, height: 932.0 };

    /// `NaN` or an infinity used to panic in `Duration::from_secs_f64`, or tap the top left corner (`NaN as u16` is 0)
    #[test]
    fn only_finite_points_and_durations_reach_the_phone() {
        let p = |x, y| map_point((x, y), SCREEN, Rotation::Portrait);
        assert_eq!(p(0.0, 0.0).unwrap(), (0, 0));
        assert_eq!(p(430.0, 932.0).unwrap(), (65535, 65535));
        for (x, y) in [(f64::NAN, 1.0), (1.0, f64::INFINITY), (f64::NEG_INFINITY, 1.0)] {
            assert!(matches!(p(x, y), Err(DeviceError::InvalidInput(_))), "({x}, {y})");
        }
        for screen in [ScreenSize { width: 0.0, height: 932.0 }, ScreenSize { width: f64::NAN, height: 932.0 }] {
            assert!(matches!(map_point((1.0, 1.0), screen, Rotation::Portrait), Err(DeviceError::InvalidInput(_))));
        }
        assert_eq!(gesture_time(0.5).unwrap(), Duration::from_millis(500));
        assert_eq!(gesture_time(-3.0).unwrap(), Duration::ZERO);
        assert_eq!(gesture_time(1e9).unwrap(), Duration::from_secs(60), "capped");
        for s in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(gesture_time(s), Err(DeviceError::InvalidInput(_))), "{s}");
        }
    }

    #[test]
    fn hid_norm_corners_center_and_clamp() {
        assert_eq!(to_hid(0.0, 0.0, SCREEN), (0, 0));
        assert_eq!(to_hid(430.0, 932.0, SCREEN), (65535, 65535));
        assert_eq!(to_hid(215.0, 466.0, SCREEN), (32768, 32768));
        assert_eq!(to_hid(-5.0, 2000.0, SCREEN), (0, 65535));
    }

    #[test]
    fn ascii_usage_covers_letters_digits_and_shifted_symbols() {
        assert_eq!(ascii_to_usage('a'), Some((0x04, false)));
        assert_eq!(ascii_to_usage('Z'), Some((0x1D, true)));
        assert_eq!(ascii_to_usage('0'), Some((0x27, false)));
        assert_eq!(ascii_to_usage('?'), Some((0x38, true)));
        assert_eq!(ascii_to_usage('设'), None);
    }

    #[test]
    fn button_names_match_toolkit() {
        assert_eq!(Button::parse("volume_up"), Some(Button::VolumeUp));
        assert_eq!(Button::parse("home"), Some(Button::Home));
        assert_eq!(Button::parse("foo"), None);
    }

    /// A touch client and a phone that answers its request for the HID services `after` it arrived (with `surfaces`), or never
    async fn touch_client_with(
        after: Option<Duration>,
        surfaces: Vec<(u64, &'static str)>,
    ) -> UniversalHidServiceClient<Box<dyn ReadWrite>> {
        use idevice::xpc::{Dictionary, XPCMessage, XPCObject};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (ours, mut theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            loop {
                let n = theirs.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                got.extend_from_slice(&buf[..n]);
                if let Some(after) = after
                    && got.windows(17).any(|w| w.eq_ignore_ascii_case(b"connectedServices"))
                {
                    got.clear();
                    tokio::time::sleep(after).await;
                    let entries = surfaces
                        .iter()
                        .map(|&(id, product)| {
                            let mut s = Dictionary::new();
                            s.insert("_ServiceID".into(), XPCObject::UInt64(id));
                            s.insert("Product".into(), XPCObject::String(product.into()));
                            XPCObject::Dictionary(s)
                        })
                        .collect();
                    let mut d = Dictionary::new();
                    d.insert("connectedServices".into(), XPCObject::Array(entries));
                    let body = XPCMessage::new(None, Some(XPCObject::Dictionary(d)), None).encode(1).unwrap();
                    // an HTTP/2 DATA frame on the reply channel (stream 3)
                    let mut frame = (body.len() as u32).to_be_bytes()[1..].to_vec();
                    frame.extend([0, 0, 0, 0, 0, 3]);
                    frame.extend(body);
                    theirs.write_all(&frame).await.unwrap();
                }
            }
        });
        UniversalHidServiceClient::from_stream(Box::new(ours)).await.unwrap()
    }

    async fn touch_client(after: Option<Duration>) -> UniversalHidServiceClient<Box<dyn ReadWrite>> {
        touch_client_with(after, Vec::new()).await
    }

    fn test_display(id: i64, unique: &str, primary: bool) -> crate::display::DeviceDisplay {
        crate::display::DeviceDisplay {
            id,
            unique_id: unique.into(),
            active: true,
            primary,
            name: None,
            integrated: Some(true),
            points: None,
        }
    }

    /// #335: the wait before the first key was counted from when the handshake was sent. A link that held it back for
    /// longer delivered both at once, and the phone dropped the key
    #[tokio::test(start_paused = true)]
    async fn the_first_key_waits_from_when_the_phone_has_the_handshake() {
        for stall in [Duration::ZERO, Duration::from_millis(300), Duration::from_millis(1500)] {
            let mut touch = touch_client(Some(stall)).await;
            let sent = tokio::time::Instant::now();
            let (ready, answered) = keys_ready_at(&mut touch).await;
            assert!(answered, "{stall:?}");
            assert!(ready - sent >= stall + INDIGO_SETTLE, "{stall:?}: {:?}", ready - sent);
            assert!(reached_phone(&mut touch).await, "asked again on the same connection");
        }
    }

    /// A phone with one display (no display chosen) lists no surfaces: one request, the reach check's, and 257
    #[tokio::test(start_paused = true)]
    async fn one_display_lists_no_touch_surfaces() {
        let mut touch = touch_client(Some(Duration::from_millis(100))).await;
        let sent = tokio::time::Instant::now();
        let (surface, (_, answered)) = surface_and_keys_ready(&mut touch, None).await.unwrap();
        assert_eq!(surface, DIGITIZER_SURFACE_MAIN_TOUCHSCREEN);
        assert!(answered);
        // one request answered (100 ms), not a listing and then the reach check (200 ms)
        assert!(sent.elapsed() < Duration::from_millis(200), "{:?}", sent.elapsed());
        // nothing left unread: the next request gets its own answer at once (after the fake's 100 ms)
        let t = tokio::time::Instant::now();
        assert!(reached_phone(&mut touch).await);
        assert!(t.elapsed() < Duration::from_millis(200));
    }

    /// A surface listing answered too late on the primary display must not be taken for the reach check's answer:
    /// the session doesn't count on answers then, and the main touchscreen is used
    #[tokio::test(start_paused = true)]
    async fn a_late_surface_listing_is_not_taken_for_the_reach_answer() {
        let mut touch = touch_client(Some(REACH_WAIT + Duration::from_millis(500))).await;
        let sent = tokio::time::Instant::now();
        let cover = test_display(1, "987-654-321", true);
        let (surface, (ready, answered)) = surface_and_keys_ready(&mut touch, Some(&cover)).await.unwrap();
        assert_eq!(surface, DIGITIZER_SURFACE_MAIN_TOUCHSCREEN);
        assert!(!answered, "the late listing's answer is still on its way");
        let waited = ready - sent;
        assert!(waited >= REACH_WAIT + INDIGO_SETTLE && waited < REACH_WAIT * 2, "one REACH_WAIT, not two: {waited:?}");
    }

    /// A foldable's secondary display resolves its surface in a single round trip (no duplicate reach check) and
    /// refuses to fall back to the main touchscreen when the surface is missing or listing times out
    #[tokio::test(start_paused = true)]
    async fn secondary_display_uses_one_round_trip_and_refuses_missing_surface() {
        let inner = test_display(2, "123-456-789", false);
        let both = vec![(257, "CoreDevice touchscreen(987-654-321)"), (258, "CoreDevice touchscreen(123-456-789)")];
        let mut touch = touch_client_with(Some(Duration::from_millis(100)), both).await;
        let sent = tokio::time::Instant::now();
        let (surface, (ready, answered)) = surface_and_keys_ready(&mut touch, Some(&inner)).await.unwrap();
        assert_eq!(surface, 258);
        assert!(answered);
        assert!(sent.elapsed() < Duration::from_millis(200), "single RTT, not two: {:?}", sent.elapsed());
        assert!(ready - sent >= Duration::from_millis(100) + INDIGO_SETTLE);
        let t = tokio::time::Instant::now();
        assert!(reached_phone(&mut touch).await);
        assert!(t.elapsed() < Duration::from_millis(200));

        // Secondary display missing from listed surfaces: error instead of silently tapping surface 257.
        let cover_only = vec![(257, "CoreDevice touchscreen(987-654-321)")];
        let mut touch = touch_client_with(Some(Duration::from_millis(50)), cover_only).await;
        assert!(surface_and_keys_ready(&mut touch, Some(&inner)).await.is_err());

        // Listing timeout on secondary display: error instead of silently tapping surface 257.
        let mut touch = touch_client(Some(REACH_WAIT + Duration::from_millis(500))).await;
        let sent = tokio::time::Instant::now();
        assert!(surface_and_keys_ready(&mut touch, Some(&inner)).await.is_err());
        assert!(sent.elapsed() >= REACH_WAIT && sent.elapsed() < REACH_WAIT * 2);
    }

    /// A phone that doesn't answer costs [`REACH_WAIT`], not the session
    #[tokio::test(start_paused = true)]
    async fn a_phone_that_does_not_answer_is_waited_for_only_so_long() {
        let mut touch = touch_client(None).await;
        let sent = tokio::time::Instant::now();
        let (ready, answered) = keys_ready_at(&mut touch).await;
        assert!(!answered);
        let waited = ready - sent;
        assert!(waited >= REACH_WAIT + INDIGO_SETTLE && waited < REACH_WAIT * 2, "{waited:?}");
    }

    #[test]
    fn take_indigo_wait_consumes_deadline_and_skips_elapsed() {
        assert!(INDIGO_SETTLE >= Duration::from_millis(100));
        let base = tokio::time::Instant::now();
        // Cold Indigo call right after open: returns remaining INDIGO_SETTLE and consumes the slot.
        let mut ready = Some(base + INDIGO_SETTLE);
        assert_eq!(take_indigo_wait(&mut ready, base), Some(INDIGO_SETTLE));
        assert!(ready.is_none());
        // Second (warm) call on the same session: no wait.
        assert_eq!(take_indigo_wait(&mut ready, base), None);

        // Partial elapsed time (e.g. a fast touch tap happened 60 ms earlier): waits only the remainder.
        let mut ready = Some(base + INDIGO_SETTLE);
        let at_60ms = base + Duration::from_millis(60);
        assert_eq!(take_indigo_wait(&mut ready, at_60ms), Some(INDIGO_SETTLE - Duration::from_millis(60)));
        assert!(ready.is_none());

        // Exact deadline boundary: zero wait and consumes the slot.
        let mut ready = Some(base + INDIGO_SETTLE);
        assert_eq!(take_indigo_wait(&mut ready, base + INDIGO_SETTLE), None);
        assert!(ready.is_none());

        // Past deadline (e.g. session already warmed by earlier touch calls): zero wait and consumes the slot.
        let mut ready = Some(base + INDIGO_SETTLE);
        assert_eq!(take_indigo_wait(&mut ready, base + INDIGO_SETTLE + Duration::from_millis(50)), None);
        assert!(ready.is_none());
    }

    struct FnTouch<F>(F);
    impl<F: FnMut(u8, u16, u16) -> Result<()> + Send> TouchSender for FnTouch<F> {
        fn send_touch(&mut self, state: u8, x: u16, y: u16) -> impl std::future::Future<Output = Result<()>> + Send {
            let res = (self.0)(state, x, y);
            async move { res }
        }
    }

    struct FnKey<F>(F);
    impl<F: FnMut(u64, ButtonState) -> Result<()> + Send> KeySender for FnKey<F> {
        fn send_key(&mut self, usage: u64, state: ButtonState) -> impl std::future::Future<Output = Result<()>> + Send {
            let res = (self.0)(usage, state);
            async move { res }
        }
    }

    /// B1-18: `send_drag_samples` updates `recovery.contact` at every completed sample, clears it after release,
    /// leaves the exact last delivered coordinate when an error or cancellation aborts mid-gesture, and stages sample 0
    /// in `tentative_contact` (used ONLY by `close()` RELEASE, never `confirmed_contact()` / `lost_contact`).
    #[tokio::test]
    async fn drag_tracks_real_last_contact_on_failure_and_cancellation() {
        // 1. Happy path: sends `steps` samples + final contact + release and ends with both contact fields None.
        let mut rec = InputRecovery::default();
        let mut log = Vec::new();
        let mut sender = FnTouch(|state, x, y| {
            log.push((state, x, y));
            Ok(())
        });
        send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut sender).await.unwrap();
        assert_eq!(rec.confirmed_contact(), None);
        assert_eq!(rec.tentative_contact, None);
        assert_eq!(log.len(), 6);
        assert_eq!(log[0], (TOUCHSCREEN_STATE_CONTACT, 100, 200));
        assert_eq!(log[4], (TOUCHSCREEN_STATE_CONTACT, 500, 600));
        assert_eq!(log[5], (TOUCHSCREEN_STATE_RELEASE, 500, 600));

        // 2. Failure on sample #3 (after sample #2 succeeded at (300, 400)): confirmed `contact` retains (300, 400).
        let mut rec = InputRecovery::default();
        let mut count = 0usize;
        let mut sender = FnTouch(|_s, _x, _y| {
            count += 1;
            if count == 4 {
                return Err(DeviceError::Idevice("link dropped mid-drag".into()));
            }
            Ok(())
        });
        let err =
            send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut sender).await.unwrap_err();
        assert!(err.to_string().contains("link dropped mid-drag"));
        assert_eq!(
            rec.confirmed_contact(),
            Some((300, 400)),
            "must record exact last delivered point, not None or start"
        );
        assert_eq!(rec.tentative_contact, None);

        // 3. Failure on the final RELEASE after final CONTACT at (500, 600): confirmed `contact` retains (500, 600).
        let mut rec = InputRecovery::default();
        let mut sender = FnTouch(|state, _x, _y| {
            if state == TOUCHSCREEN_STATE_RELEASE {
                return Err(DeviceError::Idevice("release failed".into()));
            }
            Ok(())
        });
        let err =
            send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut sender).await.unwrap_err();
        assert!(err.to_string().contains("release failed"));
        assert_eq!(rec.confirmed_contact(), Some((500, 600)));

        // 4. Mid-drag future cancellation during sleep between samples leaves the exact last delivered coordinate.
        let mut rec = InputRecovery::default();
        {
            let mut sent = 0usize;
            let mut sender = FnTouch(|_s, _x, _y| {
                sent += 1;
                Ok(())
            });
            let fut = send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::from_secs(10), &mut sender);
            let res = tokio::time::timeout(Duration::from_millis(20), fut).await;
            assert!(res.is_err(), "drag should be cancelled during inter-sample sleep");
            assert_eq!(sent, 1);
        }
        assert_eq!(rec.confirmed_contact(), Some((100, 200)), "confirmed sample 0 stays in contact for recovery");
        assert_eq!(rec.tentative_contact, None);

        // 5. Cancellation while sample 0 itself is mid-await: `contact` / `confirmed_contact()` MUST remain `None`
        //    (so a stalled tunnel never causes a phantom `finish_at` tap on the next session), while `tentative_contact`
        //    holds the start point so `close()` still sends a harmless RELEASE.
        struct PendingTouch;
        impl TouchSender for PendingTouch {
            async fn send_touch(&mut self, _state: u8, _x: u16, _y: u16) -> Result<()> {
                std::future::pending::<()>().await;
                Ok(())
            }
        }
        let mut rec = InputRecovery::default();
        {
            let mut sender = PendingTouch;
            let fut = send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut sender);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(rec.contact, None, "unconfirmed sample 0 must NOT promote into confirmed contact");
        assert_eq!(rec.confirmed_contact(), None, "hid_contact() / lost_contact must NOT return tentative sample 0");
        assert_eq!(rec.tentative_contact, Some((100, 200)), "sample 0 cancellation stages start in tentative_contact");
        assert_eq!(
            rec.take_close_actions(),
            vec![CloseAction::LiftFinger(100, 200)],
            "close() must still lift tentative contact with a harmless RELEASE"
        );
        assert!(rec.take_close_actions().is_empty());

        // 6. Immediate error on sample 0 leaves both `contact` and `tentative_contact` as `None`.
        let mut rec = InputRecovery::default();
        let mut err_sender = FnTouch(|_s, _x, _y| Err(DeviceError::Idevice("sample 0 failed".into())));
        assert!(send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut err_sender).await.is_err());
        assert_eq!(rec.confirmed_contact(), None);
        assert_eq!(rec.tentative_contact, None);
        assert!(rec.take_close_actions().is_empty());
    }

    /// B1-18: `InputRecovery::take_close_actions` releases any held modifier before lifting a finger, uses
    /// `contact.or(tentative_contact)` for `close()`, and keeps `confirmed_contact()` strictly separate from
    /// `tentative_contact` so `lost_contact` / `finish_at` cannot phantom-tap an unconfirmed drag start.
    #[test]
    fn close_cleanup_releases_held_modifier_and_distinguishes_confirmed_vs_tentative_contact() {
        let mut tentative_only =
            InputRecovery { contact: None, tentative_contact: Some((120, 340)), held_modifier: vec![KEY_LEFT_SHIFT] };
        assert_eq!(tentative_only.confirmed_contact(), None, "lost_contact must ignore tentative_contact");
        assert_eq!(
            tentative_only.take_close_actions(),
            vec![CloseAction::ReleaseModifier(KEY_LEFT_SHIFT), CloseAction::LiftFinger(120, 340)]
        );
        assert_eq!(tentative_only, InputRecovery::default());

        let mut both = InputRecovery {
            contact: Some((500, 600)),
            tentative_contact: Some((120, 340)),
            held_modifier: vec![KEY_LEFT_SHIFT, KEY_LEFT_GUI],
        };
        assert_eq!(both.confirmed_contact(), Some((500, 600)));
        assert_eq!(
            both.take_close_actions(),
            vec![
                CloseAction::ReleaseModifier(KEY_LEFT_GUI),
                CloseAction::ReleaseModifier(KEY_LEFT_SHIFT),
                CloseAction::LiftFinger(500, 600)
            ]
        );
        assert_eq!(both, InputRecovery::default());
    }

    #[test]
    fn a_german_keyboard_has_its_own_keys() {
        // y and z swap places, umlauts and ß have keys of their own, @ and € are under Option
        assert_eq!(german_to_usage('z'), Some((0x1C, None)));
        assert_eq!(german_to_usage('Y'), Some((0x1D, Some(KEY_LEFT_SHIFT))));
        assert_eq!(german_to_usage('ä'), Some((0x34, None)));
        assert_eq!(german_to_usage('ß'), Some((0x2D, None)));
        assert_eq!(german_to_usage('?'), Some((0x2D, Some(KEY_LEFT_SHIFT))));
        assert_eq!(german_to_usage('@'), Some((0x0F, Some(KEY_LEFT_ALT))));
        assert_eq!(german_to_usage('-'), Some((0x38, None)));
        // the rest of the letters, the digits and the space are where the US keyboard has them
        assert_eq!(german_to_usage('a'), us_to_usage('a'));
        assert_eq!(german_to_usage('7'), us_to_usage('7'));
        // quotes (made typographic), dead keys and what isn't on the keyboard: not typed as keys
        for c in ['"', '\'', '^', '~', '\\', '😀', '中', '\n'] {
            assert_eq!(german_to_usage(c), None, "{c:?}");
        }
    }

    #[test]
    fn the_us_layout_types_no_control_characters() {
        assert_eq!(us_to_usage('A'), Some((0x04, Some(KEY_LEFT_SHIFT))));
        assert_eq!(us_to_usage('@'), Some((0x1F, Some(KEY_LEFT_SHIFT))));
        for c in ['\n', '\t', '\'', '"', 'ä'] {
            assert_eq!(us_to_usage(c), None, "{c:?}");
        }
    }

    /// A key under Option goes like one under Shift: the modifier down, the key, the modifier up, tracked in
    /// `held_modifier` meanwhile and let go after a failure
    #[tokio::test]
    async fn a_key_under_option_holds_option_only_around_it() {
        const KEY_Q: u64 = 0x14;
        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            Ok(())
        });
        send_chords_with(&mut held, vec![(KEY_Q, Some(KEY_LEFT_ALT)), (KEY_Q, None)], Duration::ZERO, &mut sender)
            .await
            .unwrap();
        assert!(held.is_empty());
        let down = |events: &[(u64, ButtonState)]| -> Vec<(u64, bool)> {
            events.iter().map(|(u, s)| (*u, matches!(s, ButtonState::Down))).collect()
        };
        assert_eq!(
            down(&events),
            [(KEY_LEFT_ALT, true), (KEY_Q, true), (KEY_Q, false), (KEY_LEFT_ALT, false), (KEY_Q, true), (KEY_Q, false)]
        );

        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            if usage == KEY_Q && matches!(state, ButtonState::Down) {
                return Err(DeviceError::Idevice("key down failed".into()));
            }
            Ok(())
        });
        assert!(
            send_chords_with(&mut held, vec![(KEY_Q, Some(KEY_LEFT_ALT))], Duration::ZERO, &mut sender).await.is_err()
        );
        assert!(held.is_empty(), "Option was let go after the failed key");
        assert_eq!(down(&events).last(), Some(&(KEY_LEFT_ALT, false)));
    }

    /// B1-18: `send_keys_with` and `send_command_shortcut_with` send a compensating modifier Up whenever a shifted or
    /// Command-modified key fails on Down/Up, AND recover via `held_modifier` when a future is dropped/cancelled
    /// between modifier Down and modifier Up.
    #[tokio::test]
    async fn send_keys_releases_shift_when_shifted_key_fails_mid_sequence() {
        const KEY_A: u64 = 0x04;
        const KEY_B: u64 = 0x05;

        // Case 1: failure on shifted key Down -> must still send KEY_LEFT_SHIFT Up and clear held_modifier.
        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            if usage == KEY_A && matches!(state, ButtonState::Down) {
                return Err(DeviceError::Idevice("key down failed".into()));
            }
            Ok(())
        });
        let err = send_keys_with(&mut held, vec![(KEY_A, true)], Duration::ZERO, &mut sender).await.unwrap_err();
        assert!(err.to_string().contains("key down failed"));
        assert!(held.is_empty(), "successful compensating Shift Up clears held_modifier");
        assert!(
            matches!(
                events.as_slice(),
                [(KEY_LEFT_SHIFT, ButtonState::Down), (KEY_A, ButtonState::Down), (KEY_LEFT_SHIFT, ButtonState::Up)]
            ),
            "unexpected event sequence: {events:?}"
        );

        // Case 2: failure on shifted key Up -> must still send KEY_LEFT_SHIFT Up and clear held_modifier.
        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            if usage == KEY_A && matches!(state, ButtonState::Up) {
                return Err(DeviceError::Idevice("key up failed".into()));
            }
            Ok(())
        });
        let err = send_keys_with(&mut held, vec![(KEY_A, true)], Duration::ZERO, &mut sender).await.unwrap_err();
        assert!(err.to_string().contains("key up failed"));
        assert!(held.is_empty());
        assert!(
            matches!(
                events.as_slice(),
                [
                    (KEY_LEFT_SHIFT, ButtonState::Down),
                    (KEY_A, ButtonState::Down),
                    (KEY_A, ButtonState::Up),
                    (KEY_LEFT_SHIFT, ButtonState::Up)
                ]
            ),
            "unexpected event sequence: {events:?}"
        );

        // Case 3: future cancelled while awaiting `KEY_A Down` after `KEY_LEFT_SHIFT Down` -> `held_modifier` stays
        // `Some(KEY_LEFT_SHIFT)` and the next `send_keys_with` emits `KEY_LEFT_SHIFT Up` BEFORE typing `KEY_B`.
        struct PendOn {
            target_usage: u64,
            events: Vec<(u64, ButtonState)>,
        }
        impl KeySender for PendOn {
            async fn send_key(&mut self, usage: u64, state: ButtonState) -> Result<()> {
                self.events.push((usage, state));
                if usage == self.target_usage && matches!(state, ButtonState::Down) {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let mut held = Vec::new();
        let mut pend = PendOn { target_usage: KEY_A, events: Vec::new() };
        {
            let fut = send_keys_with(&mut held, vec![(KEY_A, true)], Duration::ZERO, &mut pend);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [KEY_LEFT_SHIFT], "cancelled shifted key must leave KEY_LEFT_SHIFT in held_modifier");
        assert!(matches!(pend.events.as_slice(), [(KEY_LEFT_SHIFT, ButtonState::Down), (KEY_A, ButtonState::Down)]));

        let mut follow = Vec::new();
        let mut next_sender = FnKey(|usage, state| {
            follow.push((usage, state));
            Ok(())
        });
        send_keys_with(&mut held, vec![(KEY_B, false)], Duration::ZERO, &mut next_sender).await.unwrap();
        assert!(held.is_empty());
        assert!(
            matches!(
                follow.as_slice(),
                [(KEY_LEFT_SHIFT, ButtonState::Up), (KEY_B, ButtonState::Down), (KEY_B, ButtonState::Up)]
            ),
            "next send_keys must release leftover Shift first: {follow:?}"
        );

        // Case 4: future cancelled during `command_shortcut` after `KEY_LEFT_GUI Down` -> next call releases Cmd first.
        let mut held = Vec::new();
        let mut pend_cmd = PendOn { target_usage: KEY_V, events: Vec::new() };
        {
            let fut = send_command_shortcut_with(&mut held, KEY_V, &mut pend_cmd);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [KEY_LEFT_GUI], "cancelled command shortcut must leave KEY_LEFT_GUI in held_modifier");

        let mut follow_cmd = Vec::new();
        let mut next_sender = FnKey(|usage, state| {
            follow_cmd.push((usage, state));
            Ok(())
        });
        send_keys_with(&mut held, vec![(KEY_B, false)], Duration::ZERO, &mut next_sender).await.unwrap();
        assert!(held.is_empty());
        assert!(
            matches!(
                follow_cmd.as_slice(),
                [(KEY_LEFT_GUI, ButtonState::Up), (KEY_B, ButtonState::Down), (KEY_B, ButtonState::Up)]
            ),
            "next send_keys must release leftover Cmd first: {follow_cmd:?}"
        );
    }

    /// Cmd+Shift+Z and the like: modifiers down in order and up in reverse, `delay` only between chords. An error lets
    /// go of all of them at once; what couldn't be let go, or was cancelled, goes up with the next call or the close
    #[tokio::test(start_paused = true)]
    async fn a_chord_holds_all_its_modifiers_and_lets_go_of_them() {
        const KEY_Z: u64 = 0x1D;
        const GAP: Duration = Duration::from_millis(4);
        let down = |events: &[(u64, ButtonState)]| -> Vec<(u64, bool)> {
            events.iter().map(|(u, s)| (*u, matches!(s, ButtonState::Down))).collect()
        };
        let chord = || (KEY_Z, vec![KEY_LEFT_GUI, KEY_LEFT_SHIFT]);

        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            Ok(())
        });
        let started = tokio::time::Instant::now();
        send_chords_with(&mut held, vec![chord()], GAP, &mut sender).await.unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO, "no wait after the last chord");
        send_chords_with(&mut held, vec![(KEY_Z, vec![]); 3], GAP, &mut sender).await.unwrap();
        assert_eq!(started.elapsed(), 2 * GAP);
        assert!(held.is_empty());
        assert_eq!(
            down(&events)[..6],
            [
                (KEY_LEFT_GUI, true),
                (KEY_LEFT_SHIFT, true),
                (KEY_Z, true),
                (KEY_Z, false),
                (KEY_LEFT_SHIFT, false),
                (KEY_LEFT_GUI, false)
            ]
        );

        // the key fails, and so does letting go of Shift: Command is let go all the same, Shift stays recorded
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            match (usage, state) {
                (KEY_Z, ButtonState::Down) => Err(DeviceError::Idevice("key down failed".into())),
                (KEY_LEFT_SHIFT, ButtonState::Up) => Err(DeviceError::Idevice("shift up failed".into())),
                _ => Ok(()),
            }
        });
        let err = send_chords_with(&mut held, vec![chord()], GAP, &mut sender).await.unwrap_err();
        assert!(err.to_string().contains("key down failed"), "{err}");
        assert_eq!(down(&events)[3..], [(KEY_LEFT_SHIFT, false), (KEY_LEFT_GUI, false)]);
        assert_eq!(held, [KEY_LEFT_SHIFT]);

        // cancelled with both down: the close lets go of them in reverse
        struct Stuck;
        impl KeySender for Stuck {
            async fn send_key(&mut self, usage: u64, _state: ButtonState) -> Result<()> {
                if usage == KEY_Z {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let mut rec = InputRecovery::default();
        let mut stuck = Stuck;
        let sending = send_chords_with(&mut rec.held_modifier, vec![chord()], GAP, &mut stuck);
        assert!(tokio::time::timeout(Duration::from_millis(20), sending).await.is_err());
        assert_eq!(
            rec.take_close_actions(),
            [CloseAction::ReleaseModifier(KEY_LEFT_SHIFT), CloseAction::ReleaseModifier(KEY_LEFT_GUI)]
        );
        assert_eq!(rec, InputRecovery::default());
    }

    /// A modifier as the key itself (alone, or under another one) goes down and up once like any key, and is let go of
    /// later if its Up failed or was cancelled
    #[tokio::test]
    async fn a_modifier_pressed_as_the_key_does_not_stay_down() {
        const KEY_RIGHT_GUI: u64 = 0xE7;
        let down = |events: &[(u64, ButtonState)]| -> Vec<(u64, bool)> {
            events.iter().map(|(u, s)| (*u, matches!(s, ButtonState::Down))).collect()
        };

        let mut held = Vec::new();
        let mut events = Vec::new();
        let mut sender = FnKey(|usage, state| {
            events.push((usage, state));
            Ok(())
        });
        let keys = vec![(KEY_RIGHT_GUI, vec![]), (KEY_LEFT_SHIFT, vec![KEY_LEFT_GUI])];
        send_chords_with(&mut held, keys, Duration::ZERO, &mut sender).await.unwrap();
        assert!(held.is_empty());
        assert_eq!(
            down(&events),
            [
                (KEY_RIGHT_GUI, true),
                (KEY_RIGHT_GUI, false),
                (KEY_LEFT_GUI, true),
                (KEY_LEFT_SHIFT, true),
                (KEY_LEFT_SHIFT, false),
                (KEY_LEFT_GUI, false)
            ]
        );

        // its Up fails: it stays recorded, the modifier it was under is let go of
        let mut sender = FnKey(|usage, state| match (usage, state) {
            (KEY_LEFT_SHIFT, ButtonState::Up) => Err(DeviceError::Idevice("shift up failed".into())),
            _ => Ok(()),
        });
        let keys = vec![(KEY_LEFT_SHIFT, vec![KEY_LEFT_GUI])];
        assert!(send_chords_with(&mut held, keys, Duration::ZERO, &mut sender).await.is_err());
        assert_eq!(held, [KEY_LEFT_SHIFT]);

        // cancelled between its Down and its Up: the close lets go of it
        struct StuckUp;
        impl KeySender for StuckUp {
            async fn send_key(&mut self, _usage: u64, state: ButtonState) -> Result<()> {
                if matches!(state, ButtonState::Up) {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let mut rec = InputRecovery::default();
        let mut stuck = StuckUp;
        let keys = vec![(KEY_RIGHT_GUI, vec![])];
        let sending = send_chords_with(&mut rec.held_modifier, keys, Duration::ZERO, &mut stuck);
        assert!(tokio::time::timeout(Duration::from_millis(20), sending).await.is_err());
        assert_eq!(rec.take_close_actions(), [CloseAction::ReleaseModifier(KEY_RIGHT_GUI)]);
    }
}
