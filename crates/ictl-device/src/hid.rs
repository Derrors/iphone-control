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
        TOUCHSCREEN_STATE_RELEASE, TouchscreenContact, UniversalHidServiceClient, build_multitouch_report,
        build_touchscreen_report,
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

/// Tracks confirmed vs. tentative finger contacts (up to 2 simultaneous identities for single-touch and two-finger
/// pinch/rotation), any held keyboard key (modifiers and regular keys), and any held hardware button on an active
/// [`HidSession`].
///
/// - `contacts`: per-identity last coordinate whose contact packet definitely completed (used BOTH for `close()`'s
///   release and exposed via [`HidSession::contact`] / [`HidSession::contacts`] -> `lost_contacts` ->
///   `finish_at`/`finish_contacts` on the next session).
/// - `tentative_contacts`: per-identity coordinate recorded right before awaiting a first contact packet when that
///   finger is not down yet (`tap`, `drag`, `held_drag`, `long_press`, `touch(true)`, `finish_at`, `pinch`,
///   `finish_contacts`); ONLY used by `close()` to send a harmless release if that write was cancelled mid-await, and
///   NEVER exposed via [`HidSession::contact`] / [`HidSession::contacts`] so a stalled/timed-out tunnel cannot trigger
///   a phantom tap on the next session.
/// - `held_key`: keyboard keys — both modifiers and regular usages (`0x04..=0xE7`), in the order they were pressed —
///   currently held down or potentially left down by a cancelled or failed keyboard call; released in reverse before
///   the next keyboard call and on [`HidSession::close`] (preventing stuck modifiers and iOS auto-repeat).
/// - `held_button`: hardware buttons `(usage_page, usage_code)` (in the order they were pressed) currently held down or
///   potentially left down by a cancelled or failed [`HidSession::press`]; released in reverse before the next
///   [`HidSession::press`] and on [`HidSession::close`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct InputRecovery {
    contacts: [Option<(u16, u16)>; 2],
    tentative_contacts: [Option<(u16, u16)>; 2],
    held_key: Vec<u64>,
    held_button: Vec<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CloseAction {
    ReleaseButton(u64, u64),
    ReleaseKey(u64),
    LiftFinger(u16, u16),
    LiftFingers(Vec<(u8, u16, u16)>),
}

impl InputRecovery {
    /// Confirmed primary finger-down coordinate exposed to `Tunnel::hid_contact()` -> `finish_at`.
    /// Intentionally excludes `tentative_contacts` so an unconfirmed first-contact cancellation cannot cause a phantom
    /// tap.
    fn confirmed_contact(&self) -> Option<(u16, u16)> {
        self.contacts[0].or(self.contacts[1])
    }

    /// All confirmed finger-down contacts `(identity, x, y)` exposed to `Tunnel::hid_contacts()` -> `finish_contacts`.
    /// Intentionally excludes `tentative_contacts`.
    fn confirmed_contacts(&self) -> Vec<(u8, u16, u16)> {
        self.contacts.iter().enumerate().filter_map(|(id, p)| p.map(|(x, y)| (id as u8, x, y))).collect()
    }

    /// Consumes tracked recovery state into the ordered compensating events [`HidSession::close`] sends before stopping
    /// the media stream: held hardware buttons (reverse), held keyboard keys (reverse), then a harmless finger release
    /// (single-finger or multi-touch) for every confirmed or tentative contact.
    fn take_close_actions(&mut self) -> Vec<CloseAction> {
        let mut actions: Vec<_> =
            self.held_button.drain(..).rev().map(|(page, code)| CloseAction::ReleaseButton(page, code)).collect();
        actions.extend(self.held_key.drain(..).rev().map(CloseAction::ReleaseKey));
        let mut lifts = Vec::with_capacity(2);
        for id in 0..2 {
            let p = self.contacts[id].take().or(self.tentative_contacts[id].take());
            self.tentative_contacts[id] = None;
            if let Some((x, y)) = p {
                lifts.push((id as u8, x, y));
            }
        }
        match lifts.as_slice() {
            [] => {}
            [(0, x, y)] => actions.push(CloseAction::LiftFinger(*x, *y)),
            _ => actions.push(CloseAction::LiftFingers(lifts)),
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
    /// The media stream mode negotiated when this HID session opened ([`crate::media::MediaMode`])
    media_mode: crate::media::MediaMode,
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
        mode: crate::media::MediaMode,
        display: Option<crate::display::DeviceDisplay>,
    ) -> Result<Self> {
        let display_id = display.as_ref().map_or(crate::display::DEFAULT_HID_DISPLAY, |d| d.id);
        let effective_mode = crate::media::effective_media_mode(mode, display.as_ref());
        if effective_mode != mode {
            tracing::info!(
                "Non-primary display {display_id} requires video displayId binding: falling back from audio_only to full media stream"
            );
        }
        // The HID gate: touches reach only the display this stream is for (a foldable's inner one is display 2)
        let stream = crate::media::start(adapter, handshake, display_id, effective_mode).await?;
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
                media_mode: effective_mode,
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
        wait_arrived_on(&mut self.answers, &mut self.touch.client).await;
    }

    /// 界面上的点 → HID 归一化坐标（先按 [`Self::rotation`] 换算回竖放），见 [`map_point`]
    fn hid_point(&self, p: (f64, f64)) -> Result<(u16, u16)> {
        map_point(p, self.screen, self.rotation)
    }

    pub async fn tap(&mut self, x: f64, y: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 点击", "HID tap"), Duration::from_secs(10), async {
            send_tap(recovery, hx, hy, Duration::from_millis(50), touch).await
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
            release_stale_contacts(recovery, touch).await?;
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
            send_held_drag(recovery, (x1, y1), (x2, y2), held, steps, Duration::from_millis(20), touch).await
        })
        .await
    }

    /// One sample of a finger that follows the user's pointer (the web viewer): `contact` true puts the finger at the
    /// point (the first one touches down, later ones move it), false lifts it there. iOS works out taps, long presses
    /// and the speed of a swipe from these samples and their timing, the same way as from a real finger
    pub async fn touch(&mut self, contact: bool, x: f64, y: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 触摸", "HID touch"), Duration::from_secs(5), async {
            send_touch_sample(recovery, contact, hx, hy, touch).await
        })
        .await
    }

    /// Two-finger pinch/rotation gesture following a precomputed [`ictl_types::PinchPlan`] in logical screen points.
    ///
    /// Maps every sampled contact pair through `Self::hid_point` (handling all 4 rotations), holds both contacts at
    /// their start coordinates for [`ictl_types::PINCH_HOLD_START_MS`] (2 frames so iOS `UIPinchGestureRecognizer`
    /// latches cleanly), interpolates along the trajectory, and lifts both identities together. Both finger slots are
    /// tracked in `self.recovery` so any mid-gesture error, timeout, or cancellation releases both fingers on
    /// [`Self::close`] and exposes confirmed contacts via [`Self::contacts`] for reconnect recovery.
    pub async fn pinch(&mut self, plan: &ictl_types::PinchPlan) -> Result<()> {
        let mut hid_samples = Vec::with_capacity(plan.steps + 1);
        for (p0, p1) in plan.sample_pairs() {
            hid_samples.push((self.hid_point(p0)?, self.hid_point(p1)?));
        }
        let hold_start = Duration::from_millis(ictl_types::PINCH_HOLD_START_MS);
        let step_delay = Duration::from_secs_f64(plan.duration_ms as f64 / 1000.0 / (plan.steps.max(1) as f64));
        let budget = Duration::from_millis(plan.duration_ms) + hold_start + Duration::from_secs(10);
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 双指手势", "HID pinch"), budget, async {
            send_pinch_samples(recovery, &hid_samples, hold_start, step_delay, touch).await
        })
        .await
    }

    /// Where a finger is confirmed down (HID coordinates), if one is (excludes tentative first-contact)
    pub fn contact(&self) -> Option<(u16, u16)> {
        self.recovery.confirmed_contact()
    }

    /// All confirmed active finger contacts `(identity, x, y)` in HID coordinates (excludes tentative first-contacts).
    pub fn contacts(&self) -> Vec<(u8, u16, u16)> {
        self.recovery.confirmed_contacts()
    }

    /// Ends the gesture a session lost with its connection left with a finger down at `(x, y)` (HID coordinates): a
    /// touch and a release there. Until a whole touch arrives through the new session the phone keeps the old finger
    /// and the next gesture is lost (iPhone19,7, iOS 27.2.1: the first drag after unplugging during a viewer drag
    /// didn't turn the page, 6 of 6, up to 14 s later; the second always did). A release alone doesn't end it
    pub async fn finish_at(&mut self, (x, y): (u16, u16)) -> Result<()> {
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 触摸", "HID touch"), Duration::from_secs(5), async {
            send_tap(recovery, x, y, Duration::from_millis(30), touch).await
        })
        .await
    }

    /// Ends a single- or multi-finger gesture left down when a previous HID session dropped.
    pub async fn finish_contacts(&mut self, contacts: &[(u8, u16, u16)]) -> Result<()> {
        if contacts.is_empty() {
            return Ok(());
        }
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 触摸", "HID touch"), Duration::from_secs(5), async {
            send_finish_contacts(recovery, contacts, Duration::from_millis(30), touch).await
        })
        .await
    }

    /// 长按：按下，按住 `seconds` 秒，抬起。按住时每 100 毫秒重报一次位置：只报一次的话，有的 App（微信）
    /// 会当成轻点（iCTRL 的做法）
    pub async fn long_press(&mut self, x: f64, y: f64, seconds: f64) -> Result<()> {
        let (hx, hy) = self.hid_point((x, y))?;
        let held = gesture_time(seconds)?;
        let touch = &mut self.touch;
        let recovery = &mut self.recovery;
        limit(ictl_l10n::text!("HID 长按", "HID long press"), held + Duration::from_secs(10), async {
            send_long_press(recovery, hx, hy, held, touch).await
        })
        .await
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        let (page, code, hold) = button.usage();
        limit(ictl_l10n::text!("HID 按键", "HID key press"), Duration::from_secs(10), async {
            self.wait_indigo_ready().await;
            // held from when the phone has it: released in the same instant, as a stalled link delivers the two, the
            // press does nothing (power key held back 400 ms over USB: 0 of 4)
            let arrived = wait_arrived_on(&mut self.answers, &mut self.touch.client);
            send_button_press(
                &mut self.recovery.held_button,
                page,
                code,
                Duration::from_millis(hold),
                &mut self.indigo,
                arrived,
            )
            .await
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
            send_command_shortcut_with(&mut self.recovery.held_key, key, &mut self.indigo).await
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
            if keys.is_empty() && self.recovery.held_key.is_empty() {
                return Ok(());
            }
            self.wait_indigo_ready().await;
            send_chords_with(&mut self.recovery.held_key, keys, gap, &mut self.indigo).await
        })
        .await
    }

    async fn send_keys(&mut self, keys: Vec<(u64, bool)>) -> Result<()> {
        if keys.is_empty() && self.recovery.held_key.is_empty() {
            return Ok(());
        }
        self.wait_indigo_ready().await;
        send_keys_with(&mut self.recovery.held_key, keys, Duration::from_millis(12), &mut self.indigo).await
    }

    /// The media stream mode negotiated when this session opened ([`crate::media::MediaMode`]).
    pub fn media_mode(&self) -> crate::media::MediaMode {
        self.media_mode
    }

    /// Returns whether this HID session is running in audio-only keepalive mode (no video feed).
    pub fn is_audio_only(&self) -> bool {
        self.media_mode.is_audio_only()
    }

    /// The screen video's bitrate cap (bit/s; `0` in [`crate::media::MediaMode::AudioOnly`]): to change it,
    /// close the session and open another.
    pub fn max_bitrate(&self) -> u32 {
        self.media_mode.max_bitrate()
    }

    /// 屏幕媒体流的画面（控制台 / 录屏用）；流已停止或处于 `audio_only` 模式时为 `None`
    pub fn screen_feed(&self) -> Option<crate::ScreenFeed> {
        self.stream.as_ref().and_then(|s| s.feed())
    }

    /// 停止屏幕媒体流。必须调用：直接丢掉的话手机端一直挂着这个会话（见 [`crate::Tunnel`]）
    pub async fn close(mut self) -> bool {
        run_close_actions(&mut self.recovery, &mut self.indigo, &mut self.touch, Duration::from_millis(500)).await;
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

    async fn send_multitouch_report(&mut self, contacts: &[TouchscreenContact], timestamp: Option<u64>) -> Result<()> {
        let report = build_multitouch_report(contacts, timestamp)
            .map_err(|e| DeviceError::Idevice(format!("multitouch HID report: {e}")))?;
        Ok(self.client.send_report(self.surface, report).await?)
    }
}

impl TouchSender for Touch {
    async fn send_touch(&mut self, state: u8, x: u16, y: u16) -> Result<()> {
        Ok(self.send_touchscreen(state, x, y, None).await?)
    }

    async fn send_multitouch(&mut self, contacts: &[TouchscreenContact]) -> Result<()> {
        self.send_multitouch_report(contacts, None).await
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

async fn wait_arrived_on(answers: &mut bool, client: &mut UniversalHidServiceClient<Box<dyn ReadWrite>>) {
    if *answers {
        // cancelled halfway, the answer is still to come: not asked again either
        *answers = false;
        *answers = reached_phone(client).await;
    }
}

trait TouchSender: Send {
    fn send_touch(&mut self, state: u8, x: u16, y: u16) -> impl std::future::Future<Output = Result<()>> + Send;
    fn send_multitouch(
        &mut self,
        contacts: &[TouchscreenContact],
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

trait KeySender: Send {
    fn send_key(&mut self, usage: u64, state: ButtonState) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl<R: ReadWrite> KeySender for IndigoHidClient<R> {
    async fn send_key(&mut self, usage: u64, state: ButtonState) -> Result<()> {
        Ok(self.send_keyboard(usage, state).await?)
    }
}

trait ButtonSender: Send {
    fn send_button(
        &mut self,
        usage_page: u64,
        usage_code: u64,
        state: ButtonState,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl<R: ReadWrite> ButtonSender for IndigoHidClient<R> {
    async fn send_button(&mut self, usage_page: u64, usage_code: u64, state: ButtonState) -> Result<()> {
        Ok(IndigoHidClient::send_button(self, usage_page, usage_code, state).await?)
    }
}

/// Sends a `TOUCHSCREEN_STATE_CONTACT` at `(x, y)` (finger identity 0) and updates `recovery`:
/// - When finger 0 is not confirmed down yet (`recovery.contacts[0].is_none()`), stages `(x, y)` in
///   `recovery.tentative_contacts[0]` before awaiting so cancelling mid-write still lets `close()` send a harmless
///   `RELEASE` without promoting it to `confirmed_contact()` / `lost_contact` (preventing phantom `finish_at` taps
///   after a stalled tunnel).
/// - On `Ok(())`, clears `tentative_contacts[0]` and records `(x, y)` as confirmed `contacts[0]`.
/// - On `Err`, restores any prior `tentative_contacts[0]` (leaving `contacts[0]` untouched) and returns the error.
async fn send_contact<S: TouchSender>(recovery: &mut InputRecovery, x: u16, y: u16, sender: &mut S) -> Result<()> {
    let prev_tentative =
        if recovery.contacts[0].is_none() { recovery.tentative_contacts[0].replace((x, y)) } else { None };
    match sender.send_touch(TOUCHSCREEN_STATE_CONTACT, x, y).await {
        Ok(()) => {
            recovery.tentative_contacts[0] = None;
            recovery.contacts[0] = Some((x, y));
            Ok(())
        }
        Err(e) => {
            if recovery.contacts[0].is_none() {
                recovery.tentative_contacts[0] = prev_tentative;
            }
            Err(e)
        }
    }
}

/// Sends a `TOUCHSCREEN_STATE_RELEASE` at `(x, y)` and clears finger 0 in `recovery` only after the release succeeds.
async fn send_release<S: TouchSender>(recovery: &mut InputRecovery, x: u16, y: u16, sender: &mut S) -> Result<()> {
    sender.send_touch(TOUCHSCREEN_STATE_RELEASE, x, y).await?;
    recovery.contacts[0] = None;
    recovery.tentative_contacts[0] = None;
    Ok(())
}

/// Sends a two-finger `touching: true` multitouch report for identities 0 and 1, updating `recovery` around the await
/// with the exact same tentative-vs-confirmed invariant as [`send_contact`].
async fn send_multitouch_contact<S: TouchSender>(
    recovery: &mut InputRecovery,
    p0: (u16, u16),
    p1: (u16, u16),
    sender: &mut S,
) -> Result<()> {
    let prev0 = if recovery.contacts[0].is_none() { recovery.tentative_contacts[0].replace(p0) } else { None };
    let prev1 = if recovery.contacts[1].is_none() { recovery.tentative_contacts[1].replace(p1) } else { None };
    let frame = [
        TouchscreenContact { identity: 0, touching: true, x: p0.0, y: p0.1 },
        TouchscreenContact { identity: 1, touching: true, x: p1.0, y: p1.1 },
    ];
    match sender.send_multitouch(&frame).await {
        Ok(()) => {
            recovery.tentative_contacts = [None, None];
            recovery.contacts = [Some(p0), Some(p1)];
            Ok(())
        }
        Err(e) => {
            if recovery.contacts[0].is_none() {
                recovery.tentative_contacts[0] = prev0;
            }
            if recovery.contacts[1].is_none() {
                recovery.tentative_contacts[1] = prev1;
            }
            Err(e)
        }
    }
}

/// Sends a two-finger `touching: false` multitouch release for identities 0 and 1 and clears `recovery` only after the
/// release packet succeeds.
async fn send_multitouch_release<S: TouchSender>(
    recovery: &mut InputRecovery,
    p0: (u16, u16),
    p1: (u16, u16),
    sender: &mut S,
) -> Result<()> {
    let frame = [
        TouchscreenContact { identity: 0, touching: false, x: p0.0, y: p0.1 },
        TouchscreenContact { identity: 1, touching: false, x: p1.0, y: p1.1 },
    ];
    sender.send_multitouch(&frame).await?;
    recovery.contacts = [None, None];
    recovery.tentative_contacts = [None, None];
    Ok(())
}

/// Zero-overhead cleanup before starting a discrete touch gesture on an already-open [`HidSession`]:
/// if no confirmed or tentative contacts remain from an earlier cancelled gesture, returns `Ok(())` with zero
/// allocations and zero wire I/O. Otherwise sends a single- or multi-finger `touching: false` release report for
/// every leftover slot and clears `recovery.contacts` / `tentative_contacts` only after the release succeeds.
async fn release_stale_contacts<S: TouchSender>(recovery: &mut InputRecovery, sender: &mut S) -> Result<()> {
    if recovery.contacts == [None, None] && recovery.tentative_contacts == [None, None] {
        return Ok(());
    }
    let slot0 = recovery.contacts[0].or(recovery.tentative_contacts[0]);
    let slot1 = recovery.contacts[1].or(recovery.tentative_contacts[1]);
    match (slot0, slot1) {
        (None, None) => return Ok(()),
        (Some((x, y)), None) => {
            sender.send_touch(TOUCHSCREEN_STATE_RELEASE, x, y).await?;
        }
        (Some((x0, y0)), Some((x1, y1))) => {
            let frame = [
                TouchscreenContact { identity: 0, touching: false, x: x0, y: y0 },
                TouchscreenContact { identity: 1, touching: false, x: x1, y: y1 },
            ];
            sender.send_multitouch(&frame).await?;
        }
        (None, Some((x1, y1))) => {
            let frame = [TouchscreenContact { identity: 1, touching: false, x: x1, y: y1 }];
            sender.send_multitouch(&frame).await?;
        }
    }
    recovery.contacts = [None, None];
    recovery.tentative_contacts = [None, None];
    Ok(())
}

type HidPair = ((u16, u16), (u16, u16));

/// Sends a complete two-finger pinch/rotation sequence in HID coordinates:
/// 1. Releases any stale contacts left by an earlier cancelled gesture on the same open session;
/// 2. Two-frame start hold (`hold_start`, typically 50 ms) so iOS `UIPinchGestureRecognizer` locks onto both fingers;
/// 3. Synchronized two-finger interpolated trajectory (`samples[1..]`) spaced by `step_delay`;
/// 4. Simultaneous two-finger release (`touching: false`) at the final pair.
async fn send_pinch_samples<S: TouchSender>(
    recovery: &mut InputRecovery,
    samples: &[HidPair],
    hold_start: Duration,
    step_delay: Duration,
    sender: &mut S,
) -> Result<()> {
    let Some(&(start0, start1)) = samples.first() else {
        return Ok(());
    };
    release_stale_contacts(recovery, sender).await?;
    send_multitouch_contact(recovery, start0, start1, sender).await?;
    let half_hold = hold_start / 2;
    let rest_hold = hold_start.saturating_sub(half_hold);
    if !half_hold.is_zero() {
        tokio::time::sleep(half_hold).await;
    }
    send_multitouch_contact(recovery, start0, start1, sender).await?;
    if !rest_hold.is_zero() {
        tokio::time::sleep(rest_hold).await;
    }
    let tail = &samples[1..];
    for (idx, &(p0, p1)) in tail.iter().enumerate() {
        send_multitouch_contact(recovery, p0, p1, sender).await?;
        if idx + 1 < tail.len() && !step_delay.is_zero() {
            tokio::time::sleep(step_delay).await;
        }
    }
    let &(end0, end1) = samples.last().expect("non-empty samples");
    send_multitouch_release(recovery, end0, end1, sender).await
}

/// Re-touches and lifts one or more contacts left behind by a dropped HID session.
async fn send_finish_contacts<S: TouchSender>(
    recovery: &mut InputRecovery,
    contacts: &[(u8, u16, u16)],
    hold: Duration,
    sender: &mut S,
) -> Result<()> {
    if contacts.is_empty() {
        return Ok(());
    }
    if let [(0, x, y)] = contacts {
        return send_tap(recovery, *x, *y, hold, sender).await;
    }
    release_stale_contacts(recovery, sender).await?;
    let mut prev_tentative = [None; 2];
    for &(id, x, y) in contacts {
        let slot = usize::from(id);
        if slot < 2 && recovery.contacts[slot].is_none() {
            prev_tentative[slot] = recovery.tentative_contacts[slot].replace((x, y));
        }
    }
    let down: Vec<TouchscreenContact> =
        contacts.iter().map(|&(identity, x, y)| TouchscreenContact { identity, touching: true, x, y }).collect();
    match sender.send_multitouch(&down).await {
        Ok(()) => {
            for &(id, x, y) in contacts {
                let slot = usize::from(id);
                if slot < 2 {
                    recovery.tentative_contacts[slot] = None;
                    recovery.contacts[slot] = Some((x, y));
                }
            }
        }
        Err(e) => {
            for &(id, _, _) in contacts {
                let slot = usize::from(id);
                if slot < 2 && recovery.contacts[slot].is_none() {
                    recovery.tentative_contacts[slot] = prev_tentative[slot];
                }
            }
            return Err(e);
        }
    }
    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }
    let up: Vec<TouchscreenContact> =
        contacts.iter().map(|&(identity, x, y)| TouchscreenContact { identity, touching: false, x, y }).collect();
    sender.send_multitouch(&up).await?;
    for &(id, _, _) in contacts {
        let slot = usize::from(id);
        if slot < 2 {
            recovery.contacts[slot] = None;
            recovery.tentative_contacts[slot] = None;
        }
    }
    Ok(())
}

/// Sends a contact, holds for `hold`, and releases, updating `recovery` around every packet (used by `tap` and
/// `finish_at`).
async fn send_tap<S: TouchSender>(
    recovery: &mut InputRecovery,
    x: u16,
    y: u16,
    hold: Duration,
    sender: &mut S,
) -> Result<()> {
    release_stale_contacts(recovery, sender).await?;
    send_contact(recovery, x, y, sender).await?;
    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }
    send_release(recovery, x, y, sender).await
}

/// Sends a long press: initial contact, periodic refresh contacts every 100 ms across `held`, and a release.
async fn send_long_press<S: TouchSender>(
    recovery: &mut InputRecovery,
    x: u16,
    y: u16,
    held: Duration,
    sender: &mut S,
) -> Result<()> {
    release_stale_contacts(recovery, sender).await?;
    let end = tokio::time::Instant::now() + held;
    send_contact(recovery, x, y, sender).await?;
    while tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100).min(end - tokio::time::Instant::now())).await;
        send_contact(recovery, x, y, sender).await?;
    }
    send_release(recovery, x, y, sender).await
}

/// Sends a held drag: holds at `(x1, y1)` for `held` (refreshing every 100 ms without lifting) and then drags to
/// `(x2, y2)` via [`send_drag_samples`].
async fn send_held_drag<S: TouchSender>(
    recovery: &mut InputRecovery,
    (x1, y1): (u16, u16),
    (x2, y2): (u16, u16),
    held: Duration,
    steps: u32,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    release_stale_contacts(recovery, sender).await?;
    let end = tokio::time::Instant::now() + held;
    send_contact(recovery, x1, y1, sender).await?;
    while tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100).min(end - tokio::time::Instant::now())).await;
        send_contact(recovery, x1, y1, sender).await?;
    }
    send_drag_samples(recovery, (x1, y1), (x2, y2), steps, delay, sender).await
}

/// Sends a single live-touch sample (`contact = true` puts/moves the finger, `false` lifts it) while keeping
/// `recovery` consistent across mid-write cancellation and release failures. If a previous multi-touch gesture left
/// finger identity 1 stuck down on this open session, releases stale contacts first before sending identity 0.
async fn send_touch_sample<S: TouchSender>(
    recovery: &mut InputRecovery,
    contact: bool,
    x: u16,
    y: u16,
    sender: &mut S,
) -> Result<()> {
    if recovery.contacts[1].is_some() || recovery.tentative_contacts[1].is_some() {
        release_stale_contacts(recovery, sender).await?;
    }
    if contact { send_contact(recovery, x, y, sender).await } else { send_release(recovery, x, y, sender).await }
}

/// Sends `steps` linearly interpolated touchscreen contact samples from `(x1, y1)` to `(x2, y2)`, a final contact at
/// `(x2, y2)`, and a release, updating `recovery.contact` after every completed sample so a mid-drag error, timeout, or
/// cancellation still knows the exact last touched coordinate for finger-lift recovery.
///
/// On the first contact when no finger is down yet (`drag`), [`send_contact`] stages the start coordinate in
/// `recovery.tentative_contact` before awaiting so cancelling mid-write lets `close()` send a harmless `RELEASE`
/// without promoting it to confirmed `recovery.contact` (preventing a stalled tunnel from triggering a phantom tap via
/// `lost_contact` / `finish_at` on the next session).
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
        send_contact(recovery, x, y, sender).await?;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
    send_contact(recovery, x2, y2, sender).await?;
    send_release(recovery, x2, y2, sender).await
}

/// Releases the hardware buttons recorded in `held_button`, last pressed first. Each one is tried even if another
/// fails; those that failed stay recorded for the next [`HidSession::press`] or [`HidSession::close`].
async fn release_held_buttons<S: ButtonSender>(held_button: &mut Vec<(u64, u64)>, sender: &mut S) -> Result<()> {
    let mut result = Ok(());
    for i in (0..held_button.len()).rev() {
        let (page, code) = held_button[i];
        match sender.send_button(page, code, ButtonState::Up).await {
            Ok(()) => {
                held_button.remove(i);
            }
            Err(e) => result = result.and(Err(e)),
        }
    }
    result
}

/// Presses a hardware button `(page, code)` for `hold` after `wait_arrived`: releases any leftover buttons first,
/// registers `(page, code)` in `held_button` BEFORE sending `Down`, and removes it only once `Up` succeeds, so a
/// timeout, transport error, or caller cancellation never leaves a hardware button stuck down.
async fn send_button_press<S: ButtonSender, W: std::future::Future<Output = ()>>(
    held_button: &mut Vec<(u64, u64)>,
    page: u64,
    code: u64,
    hold: Duration,
    sender: &mut S,
    wait_arrived: W,
) -> Result<()> {
    release_held_buttons(held_button, sender).await?;
    held_button.push((page, code));
    if let Err(e) = sender.send_button(page, code, ButtonState::Down).await {
        let _ = release_held_buttons(held_button, sender).await;
        return Err(e);
    }
    wait_arrived.await;
    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }
    release_held_buttons(held_button, sender).await
}

/// Executes the ordered compensating release actions produced by [`InputRecovery::take_close_actions`] with a bounded
/// per-event timeout. A dead Indigo stream short-circuits remaining Indigo releases (`ReleaseButton`/`ReleaseKey`)
/// without skipping the independent Touch stream (`LiftFinger`).
async fn run_close_actions<I: ButtonSender + KeySender, T: TouchSender>(
    recovery: &mut InputRecovery,
    indigo: &mut I,
    touch: &mut T,
    timeout: Duration,
) {
    let mut indigo_dead = false;
    for action in recovery.take_close_actions() {
        match action {
            // one wait for a dead Indigo stream, not one per button/key: the caller holds the device lock
            CloseAction::ReleaseButton(_, _) | CloseAction::ReleaseKey(_) if indigo_dead => {}
            CloseAction::ReleaseButton(page, code) => {
                let up = tokio::time::timeout(timeout, indigo.send_button(page, code, ButtonState::Up)).await;
                indigo_dead = !matches!(up, Ok(Ok(())));
            }
            CloseAction::ReleaseKey(usage) => {
                let up = tokio::time::timeout(timeout, indigo.send_key(usage, ButtonState::Up)).await;
                indigo_dead = !matches!(up, Ok(Ok(())));
            }
            CloseAction::LiftFinger(x, y) => {
                let _ = tokio::time::timeout(timeout, touch.send_touch(TOUCHSCREEN_STATE_RELEASE, x, y)).await;
            }
            CloseAction::LiftFingers(list) => {
                let contacts: Vec<TouchscreenContact> = list
                    .into_iter()
                    .map(|(identity, x, y)| TouchscreenContact { identity, touching: false, x, y })
                    .collect();
                let _ = tokio::time::timeout(timeout, touch.send_multitouch(&contacts)).await;
            }
        }
    }
}

/// Releases the keyboard keys (modifiers and regular usages) recorded in `held_key`, last pressed first. Each one is
/// tried even if another fails; those that failed stay recorded for the next keyboard call or [`HidSession::close`].
async fn release_held_keys<S: KeySender>(held_key: &mut Vec<u64>, sender: &mut S) -> Result<()> {
    let mut result = Ok(());
    for i in (0..held_key.len()).rev() {
        match sender.send_key(held_key[i], ButtonState::Up).await {
            Ok(()) => {
                held_key.remove(i);
            }
            Err(e) => result = result.and(Err(e)),
        }
    }
    result
}

/// Sends a Command (`KEY_LEFT_GUI`) shortcut as one chord ([`send_chords_with`]).
async fn send_command_shortcut_with<S: KeySender>(held_key: &mut Vec<u64>, key: u64, sender: &mut S) -> Result<()> {
    send_chords_with(held_key, vec![(key, [KEY_LEFT_GUI])], Duration::ZERO, sender).await
}

/// [`send_chords_with`] for keys that are pressed alone or under Shift.
async fn send_keys_with<S: KeySender>(
    held_key: &mut Vec<u64>,
    keys: Vec<(u64, bool)>,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    let keys = keys.into_iter().map(|(usage, shift)| (usage, shift.then_some(KEY_LEFT_SHIFT))).collect();
    send_chords_with(held_key, keys, delay, sender).await
}

/// Sends each key as an atomic chord: its modifiers down in order, the key down, then the key and modifiers up in
/// reverse; `delay` between chords. Keys left over from an earlier call are released first, and every modifier and
/// primary usage of the current chord is recorded in `held_key` before its Down until its Up succeeds, so neither an
/// error nor a cancellation leaves a modifier or regular key stuck down (preventing stuck modifiers and auto-repeat).
async fn send_chords_with<S: KeySender, M: IntoIterator<Item = u64>>(
    held_key: &mut Vec<u64>,
    keys: Vec<(u64, M)>,
    delay: Duration,
    sender: &mut S,
) -> Result<()> {
    release_held_keys(held_key, sender).await?;
    // collected first: the caller's iterators needn't live across an await
    let keys: Vec<(u64, Vec<u64>)> = keys.into_iter().map(|(usage, m)| (usage, m.into_iter().collect())).collect();
    for (i, (usage, modifiers)) in keys.into_iter().enumerate() {
        if i > 0 && !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let sent = async {
            for modifier in modifiers {
                held_key.push(modifier);
                sender.send_key(modifier, ButtonState::Down).await?;
            }
            held_key.push(usage);
            sender.send_key(usage, ButtonState::Down).await
        }
        .await;
        let released = release_held_keys(held_key, sender).await;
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

        fn send_multitouch(
            &mut self,
            contacts: &[TouchscreenContact],
        ) -> impl std::future::Future<Output = Result<()>> + Send {
            let mut res = Ok(());
            for c in contacts {
                let state = (if c.touching { 0xC0 } else { 0 }) | c.identity;
                if let Err(e) = (self.0)(state, c.x, c.y) {
                    res = Err(e);
                    break;
                }
            }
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
        assert_eq!(rec.tentative_contacts, [None, None]);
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
        assert_eq!(rec.tentative_contacts, [None, None]);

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
        assert_eq!(rec.tentative_contacts, [None, None]);

        // 5. Cancellation while sample 0 itself is mid-await: `contacts` / `confirmed_contact()` MUST remain `None`
        //    (so a stalled tunnel never causes a phantom `finish_at` tap on the next session), while `tentative_contacts`
        //    holds the start point so `close()` still sends a harmless RELEASE.
        struct PendingTouch;
        impl TouchSender for PendingTouch {
            async fn send_touch(&mut self, _state: u8, _x: u16, _y: u16) -> Result<()> {
                std::future::pending::<()>().await;
                Ok(())
            }

            async fn send_multitouch(&mut self, _contacts: &[TouchscreenContact]) -> Result<()> {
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
        assert_eq!(rec.contacts, [None, None], "unconfirmed sample 0 must NOT promote into confirmed contact");
        assert_eq!(rec.confirmed_contact(), None, "hid_contact() / lost_contact must NOT return tentative sample 0");
        assert_eq!(
            rec.tentative_contacts[0],
            Some((100, 200)),
            "sample 0 cancellation stages start in tentative_contacts[0]"
        );
        assert_eq!(
            rec.take_close_actions(),
            vec![CloseAction::LiftFinger(100, 200)],
            "close() must still lift tentative contact with a harmless RELEASE"
        );
        assert!(rec.take_close_actions().is_empty());

        // 6. Immediate error on sample 0 leaves both `contacts` and `tentative_contacts` as `None`.
        let mut rec = InputRecovery::default();
        let mut err_sender = FnTouch(|_s, _x, _y| Err(DeviceError::Idevice("sample 0 failed".into())));
        assert!(send_drag_samples(&mut rec, (100, 200), (500, 600), 4, Duration::ZERO, &mut err_sender).await.is_err());
        assert_eq!(rec.confirmed_contact(), None);
        assert_eq!(rec.tentative_contacts, [None, None]);
        assert!(rec.take_close_actions().is_empty());
    }

    /// B1-18 + S2/N1: `InputRecovery::take_close_actions` releases held hardware buttons (LIFO), then held keyboard
    /// keys (modifiers and regular usages, LIFO), then lifts a finger using `contacts.or(tentative_contacts)` for
    /// `close()`, while keeping `confirmed_contact()` strictly separate from `tentative_contacts` so `lost_contact` /
    /// `finish_at` cannot phantom-tap an unconfirmed first contact.
    #[test]
    fn close_cleanup_releases_held_modifier_and_distinguishes_confirmed_vs_tentative_contact() {
        let mut tentative_only = InputRecovery {
            contacts: [None, None],
            tentative_contacts: [Some((120, 340)), None],
            held_key: vec![KEY_LEFT_SHIFT],
            held_button: vec![(0x0C, 0x40)],
        };
        assert_eq!(tentative_only.confirmed_contact(), None, "lost_contact must ignore tentative_contacts");
        assert_eq!(
            tentative_only.take_close_actions(),
            vec![
                CloseAction::ReleaseButton(0x0C, 0x40),
                CloseAction::ReleaseKey(KEY_LEFT_SHIFT),
                CloseAction::LiftFinger(120, 340),
            ]
        );
        assert_eq!(tentative_only, InputRecovery::default());

        let mut both = InputRecovery {
            contacts: [Some((500, 600)), None],
            tentative_contacts: [Some((120, 340)), None],
            held_key: vec![KEY_LEFT_SHIFT, KEY_LEFT_GUI, KEY_A],
            held_button: vec![(0x0C, 0x40), (0x0C, 0x30)],
        };
        assert_eq!(both.confirmed_contact(), Some((500, 600)));
        assert_eq!(
            both.take_close_actions(),
            vec![
                CloseAction::ReleaseButton(0x0C, 0x30),
                CloseAction::ReleaseButton(0x0C, 0x40),
                CloseAction::ReleaseKey(KEY_A),
                CloseAction::ReleaseKey(KEY_LEFT_GUI),
                CloseAction::ReleaseKey(KEY_LEFT_SHIFT),
                CloseAction::LiftFinger(500, 600),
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

    /// B1-18 + S2/N1: `send_keys_with` and `send_command_shortcut_with` track EVERY keyboard usage (modifiers and
    /// regular keys) in `held_key` before `Down` until `Up` succeeds, releasing in reverse on error or cancellation so
    /// neither modifiers nor regular keys stay stuck down (preventing iOS auto-repeat).
    #[tokio::test]
    async fn send_keys_releases_shift_when_shifted_key_fails_mid_sequence() {
        const KEY_A: u64 = 0x04;
        const KEY_B: u64 = 0x05;
        const KEY_DELETE: u64 = 0x2A;

        // Case 1: failure on shifted key Down -> must send compensating KEY_A Up then KEY_LEFT_SHIFT Up and clear held.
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
        assert!(held.is_empty(), "successful compensating Up clears held_key");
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

        // Case 2: failure on shifted key Up -> must still send KEY_LEFT_SHIFT Up AND keep KEY_A in `held_key` so the
        // next keyboard call or `close()` releases KEY_A (preventing iOS hardware-keyboard auto-repeat).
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
        assert_eq!(held, [KEY_A], "failed KEY_A Up must stay recorded in held_key");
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
        let mut recover = Vec::new();
        let mut recover_sender = FnKey(|usage, state| {
            recover.push((usage, state));
            Ok(())
        });
        send_keys_with(&mut held, vec![(KEY_B, false)], Duration::ZERO, &mut recover_sender).await.unwrap();
        assert!(held.is_empty());
        assert!(
            matches!(
                recover.as_slice(),
                [(KEY_A, ButtonState::Up), (KEY_B, ButtonState::Down), (KEY_B, ButtonState::Up)]
            ),
            "next call must release leftover KEY_A first: {recover:?}"
        );

        // Case 3: future cancelled while awaiting `KEY_A Down` after `KEY_LEFT_SHIFT Down` -> `held_key` retains both
        // `[KEY_LEFT_SHIFT, KEY_A]` and the next `send_keys_with` emits `KEY_A Up`, `KEY_LEFT_SHIFT Up` before `KEY_B`.
        struct PendOn {
            target_usage: u64,
            target_state: ButtonState,
            events: Vec<(u64, ButtonState)>,
        }
        impl KeySender for PendOn {
            async fn send_key(&mut self, usage: u64, state: ButtonState) -> Result<()> {
                self.events.push((usage, state));
                if usage == self.target_usage && state.raw() == self.target_state.raw() {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let mut held = Vec::new();
        let mut pend = PendOn { target_usage: KEY_A, target_state: ButtonState::Down, events: Vec::new() };
        {
            let fut = send_keys_with(&mut held, vec![(KEY_A, true)], Duration::ZERO, &mut pend);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [KEY_LEFT_SHIFT, KEY_A], "cancelled shifted key must leave Shift and KEY_A in held_key");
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
                [
                    (KEY_A, ButtonState::Up),
                    (KEY_LEFT_SHIFT, ButtonState::Up),
                    (KEY_B, ButtonState::Down),
                    (KEY_B, ButtonState::Up)
                ]
            ),
            "next send_keys must release leftover KEY_A and Shift in reverse first: {follow:?}"
        );

        // Case 4: future cancelled during `command_shortcut` while awaiting `KEY_V Down` -> next call releases V & Cmd.
        let mut held = Vec::new();
        let mut pend_cmd = PendOn { target_usage: KEY_V, target_state: ButtonState::Down, events: Vec::new() };
        {
            let fut = send_command_shortcut_with(&mut held, KEY_V, &mut pend_cmd);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [KEY_LEFT_GUI, KEY_V], "cancelled command shortcut must leave Cmd and V in held_key");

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
                [
                    (KEY_V, ButtonState::Up),
                    (KEY_LEFT_GUI, ButtonState::Up),
                    (KEY_B, ButtonState::Down),
                    (KEY_B, ButtonState::Up)
                ]
            ),
            "next send_keys must release leftover V and Cmd in reverse first: {follow_cmd:?}"
        );

        // Case 5: unmodified regular key (Backspace `0x2A`) cancelled while awaiting `Up` after `Down` -> `held_key`
        // keeps `[KEY_DELETE]` so `close()` emits `ReleaseKey(KEY_DELETE)` instead of letting iOS auto-repeat delete.
        let mut rec = InputRecovery::default();
        let mut pend_up = PendOn { target_usage: KEY_DELETE, target_state: ButtonState::Up, events: Vec::new() };
        {
            let fut = send_keys_with(&mut rec.held_key, vec![(KEY_DELETE, false)], Duration::ZERO, &mut pend_up);
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(rec.held_key, [KEY_DELETE]);
        assert_eq!(rec.take_close_actions(), [CloseAction::ReleaseKey(KEY_DELETE)]);
    }

    /// Cmd+Shift+Z and the like: modifiers down in order, key down, then key and modifiers up in reverse, `delay` only
    /// between chords. An error lets go of all of them at once; what couldn't be let go, or was cancelled, goes up with
    /// the next call or the close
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

        // the key fails, and so does letting go of Shift: key and Command are let go all the same, Shift stays recorded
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
        assert_eq!(down(&events)[3..], [(KEY_Z, false), (KEY_LEFT_SHIFT, false), (KEY_LEFT_GUI, false)]);
        assert_eq!(held, [KEY_LEFT_SHIFT]);

        // cancelled with modifiers and key down: the close lets go of key and modifiers in reverse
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
        let sending = send_chords_with(&mut rec.held_key, vec![chord()], GAP, &mut stuck);
        assert!(tokio::time::timeout(Duration::from_millis(20), sending).await.is_err());
        assert_eq!(
            rec.take_close_actions(),
            [
                CloseAction::ReleaseKey(KEY_Z),
                CloseAction::ReleaseKey(KEY_LEFT_SHIFT),
                CloseAction::ReleaseKey(KEY_LEFT_GUI),
            ]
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
        let sending = send_chords_with(&mut rec.held_key, keys, Duration::ZERO, &mut stuck);
        assert!(tokio::time::timeout(Duration::from_millis(20), sending).await.is_err());
        assert_eq!(rec.take_close_actions(), [CloseAction::ReleaseKey(KEY_RIGHT_GUI)]);
    }

    struct FnButton<F>(F);
    impl<F: FnMut(u64, u64, ButtonState) -> Result<()> + Send> ButtonSender for FnButton<F> {
        fn send_button(
            &mut self,
            usage_page: u64,
            usage_code: u64,
            state: ButtonState,
        ) -> impl std::future::Future<Output = Result<()>> + Send {
            let res = (self.0)(usage_page, usage_code, state);
            async move { res }
        }
    }

    /// S2+N1: `send_button_press` registers `(page, code)` BEFORE `Down` and removes it only after `Up` succeeds;
    /// cancellation during `Down`, `wait_arrived`, hold sleep, or `Up`, as well as `Up` failure, all leave the button
    /// tracked for `close()` and the next `press()`.
    #[tokio::test(start_paused = true)]
    async fn button_press_tracks_recovery_across_down_hold_and_up_failures_and_cancellation() {
        const HOME: (u64, u64) = (0x0C, 0x40);
        const LOCK: (u64, u64) = (0x0C, 0x30);

        // 1. Happy path: Down -> wait_arrived -> hold -> Up, held_button ends empty.
        let mut held = Vec::new();
        let mut log = Vec::new();
        let mut sender = FnButton(|p, c, s: ButtonState| {
            log.push((p, c, s.raw()));
            Ok(())
        });
        let started = tokio::time::Instant::now();
        send_button_press(&mut held, HOME.0, HOME.1, Duration::from_millis(80), &mut sender, async {}).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert!(held.is_empty());
        assert_eq!(log, [(HOME.0, HOME.1, ButtonState::Down.raw()), (HOME.0, HOME.1, ButtonState::Up.raw())]);

        // 2. Cancelled mid-Down `.await`: pre-send registration keeps HOME in `held_button`.
        struct PendButton {
            on_state: ButtonState,
            events: Vec<(u64, u64, u64)>,
        }
        impl ButtonSender for PendButton {
            async fn send_button(&mut self, p: u64, c: u64, s: ButtonState) -> Result<()> {
                self.events.push((p, c, s.raw()));
                if s.raw() == self.on_state.raw() {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let mut rec = InputRecovery::default();
        let mut pend_down = PendButton { on_state: ButtonState::Down, events: Vec::new() };
        {
            let fut = send_button_press(
                &mut rec.held_button,
                HOME.0,
                HOME.1,
                Duration::from_millis(80),
                &mut pend_down,
                async {},
            );
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(rec.held_button, [HOME]);
        assert_eq!(rec.take_close_actions(), [CloseAction::ReleaseButton(HOME.0, HOME.1)]);

        // 3. Cancelled during `wait_arrived`: HOME remains tracked.
        let mut rec = InputRecovery::default();
        let mut ok_sender = FnButton(|_, _, _| Ok(()));
        {
            let fut = send_button_press(
                &mut rec.held_button,
                LOCK.0,
                LOCK.1,
                Duration::from_millis(200),
                &mut ok_sender,
                std::future::pending::<()>(),
            );
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(rec.held_button, [LOCK]);
        assert_eq!(rec.take_close_actions(), [CloseAction::ReleaseButton(LOCK.0, LOCK.1)]);

        // 4. Cancelled during hold sleep: LOCK remains tracked, and a follow-up press releases LOCK first.
        let mut held = Vec::new();
        let mut ok_sender = FnButton(|_, _, _| Ok(()));
        {
            let fut =
                send_button_press(&mut held, LOCK.0, LOCK.1, Duration::from_millis(200), &mut ok_sender, async {});
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [LOCK]);
        let mut follow = Vec::new();
        let mut next_sender = FnButton(|p, c, s: ButtonState| {
            follow.push((p, c, s.raw()));
            Ok(())
        });
        send_button_press(&mut held, HOME.0, HOME.1, Duration::ZERO, &mut next_sender, async {}).await.unwrap();
        assert!(held.is_empty());
        assert_eq!(
            follow,
            [
                (LOCK.0, LOCK.1, ButtonState::Up.raw()),
                (HOME.0, HOME.1, ButtonState::Down.raw()),
                (HOME.0, HOME.1, ButtonState::Up.raw()),
            ]
        );

        // 5. Error on `Up` keeps HOME in `held_button`; cancelled mid-`Up` also keeps HOME in `held_button`.
        let mut held = Vec::new();
        let mut fail_up = FnButton(|_, _, s| match s {
            ButtonState::Up => Err(DeviceError::Idevice("button up failed".into())),
            ButtonState::Down => Ok(()),
        });
        assert!(send_button_press(&mut held, HOME.0, HOME.1, Duration::ZERO, &mut fail_up, async {}).await.is_err());
        assert_eq!(held, [HOME], "failed Up must keep button tracked for close()");

        let mut held = Vec::new();
        let mut pend_up = PendButton { on_state: ButtonState::Up, events: Vec::new() };
        {
            let fut = send_button_press(&mut held, HOME.0, HOME.1, Duration::ZERO, &mut pend_up, async {});
            assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
        }
        assert_eq!(held, [HOME], "cancelled Up must keep button tracked for close()");

        // 6. Error on `Down` attempts compensating `Up`: cleared if `Up` succeeds, kept if `Up` also fails.
        let mut held = Vec::new();
        let mut down_err_log = Vec::new();
        let mut transient_down = FnButton(|p, c, s: ButtonState| {
            down_err_log.push((p, c, s.raw()));
            match s {
                ButtonState::Down => Err(DeviceError::Idevice("down failed".into())),
                ButtonState::Up => Ok(()),
            }
        });
        assert!(
            send_button_press(&mut held, HOME.0, HOME.1, Duration::ZERO, &mut transient_down, async {}).await.is_err()
        );
        assert!(held.is_empty(), "compensating Up cleared held_button");
        assert_eq!(down_err_log, [(HOME.0, HOME.1, ButtonState::Down.raw()), (HOME.0, HOME.1, ButtonState::Up.raw())]);

        let mut held = Vec::new();
        let mut dead_link = FnButton(|_, _, _| Err(DeviceError::Idevice("link dead".into())));
        assert!(send_button_press(&mut held, HOME.0, HOME.1, Duration::ZERO, &mut dead_link, async {}).await.is_err());
        assert_eq!(held, [HOME], "failed compensating Up keeps button recorded for close()");
    }

    /// S2+N1: `run_close_actions` emits button Up (reverse), modifier Up (reverse), and finger RELEASE, and when the
    /// Indigo channel is dead it short-circuits subsequent Indigo releases without skipping Touch `LiftFinger`.
    #[tokio::test(start_paused = true)]
    async fn run_close_actions_releases_all_inputs_and_isolates_dead_indigo_from_touch() {
        struct MockIndigo {
            fail_first_button: bool,
            events: Vec<(&'static str, u64, u64, u64)>,
        }
        impl ButtonSender for MockIndigo {
            async fn send_button(&mut self, p: u64, c: u64, s: ButtonState) -> Result<()> {
                self.events.push(("button", p, c, s.raw()));
                if self.fail_first_button {
                    return Err(DeviceError::Idevice("indigo dead".into()));
                }
                Ok(())
            }
        }
        impl KeySender for MockIndigo {
            async fn send_key(&mut self, u: u64, s: ButtonState) -> Result<()> {
                self.events.push(("key", 0, u, s.raw()));
                Ok(())
            }
        }

        // 1. Healthy channels: all 3 categories released in exact LIFO order.
        let mut rec = InputRecovery {
            contacts: [Some((300, 400)), None],
            tentative_contacts: [None, None],
            held_key: vec![KEY_LEFT_SHIFT, KEY_LEFT_GUI, KEY_A],
            held_button: vec![(0x0C, 0x40), (0x0C, 0x30)],
        };
        let mut indigo = MockIndigo { fail_first_button: false, events: Vec::new() };
        let mut touch_log = Vec::new();
        let mut touch = FnTouch(|state, x, y| {
            touch_log.push((state, x, y));
            Ok(())
        });
        run_close_actions(&mut rec, &mut indigo, &mut touch, Duration::from_millis(500)).await;
        assert_eq!(rec, InputRecovery::default());
        assert_eq!(
            indigo.events,
            [
                ("button", 0x0C, 0x30, ButtonState::Up.raw()),
                ("button", 0x0C, 0x40, ButtonState::Up.raw()),
                ("key", 0, KEY_A, ButtonState::Up.raw()),
                ("key", 0, KEY_LEFT_GUI, ButtonState::Up.raw()),
                ("key", 0, KEY_LEFT_SHIFT, ButtonState::Up.raw()),
            ]
        );
        assert_eq!(touch_log, [(TOUCHSCREEN_STATE_RELEASE, 300, 400)]);

        // 2. Dead Indigo stream: first failed button skips remaining button + keys, but Touch still lifts finger.
        let mut rec = InputRecovery {
            contacts: [None, None],
            tentative_contacts: [Some((111, 222)), None],
            held_key: vec![KEY_LEFT_SHIFT, KEY_A],
            held_button: vec![(0x0C, 0x40), (0x0C, 0x30)],
        };
        let mut indigo = MockIndigo { fail_first_button: true, events: Vec::new() };
        let mut touch_log = Vec::new();
        let mut touch = FnTouch(|state, x, y| {
            touch_log.push((state, x, y));
            Ok(())
        });
        run_close_actions(&mut rec, &mut indigo, &mut touch, Duration::from_millis(500)).await;
        assert_eq!(
            indigo.events,
            [("button", 0x0C, 0x30, ButtonState::Up.raw())],
            "dead Indigo stream must skip further Indigo releases"
        );
        assert_eq!(
            touch_log,
            [(TOUCHSCREEN_STATE_RELEASE, 111, 222)],
            "dead Indigo stream must NOT prevent Touch LiftFinger"
        );

        // 3. Hung Indigo stream: times out once (not once per button/key) and still lifts finger on Touch.
        struct HungIndigo {
            calls: usize,
        }
        impl ButtonSender for HungIndigo {
            async fn send_button(&mut self, _: u64, _: u64, _: ButtonState) -> Result<()> {
                self.calls += 1;
                std::future::pending::<()>().await;
                Ok(())
            }
        }
        impl KeySender for HungIndigo {
            async fn send_key(&mut self, _: u64, _: ButtonState) -> Result<()> {
                self.calls += 1;
                std::future::pending::<()>().await;
                Ok(())
            }
        }
        let mut rec = InputRecovery {
            contacts: [Some((77, 88)), None],
            tentative_contacts: [None, None],
            held_key: vec![KEY_LEFT_SHIFT, KEY_LEFT_GUI, KEY_A],
            held_button: vec![(0x0C, 0x40), (0x0C, 0x30)],
        };
        let mut hung = HungIndigo { calls: 0 };
        let mut touch_log = Vec::new();
        let mut touch = FnTouch(|state, x, y| {
            touch_log.push((state, x, y));
            Ok(())
        });
        let started = tokio::time::Instant::now();
        run_close_actions(&mut rec, &mut hung, &mut touch, Duration::from_millis(500)).await;
        assert_eq!(started.elapsed(), Duration::from_millis(500), "only one timeout wait on a hung Indigo stream");
        assert_eq!(hung.calls, 1, "remaining Indigo button/modifiers must be skipped after first timeout");
        assert_eq!(touch_log, [(TOUCHSCREEN_STATE_RELEASE, 77, 88)]);
    }

    /// In-memory `ReadWrite` stream that captures all bytes written by `RemoteXpcClient` and can be armed to stall
    /// writes (`Poll::Pending` before writing byte 0) so real `HidSession` methods can be cancelled mid-`CONTACT` /
    /// mid-`Down` without corrupting HTTP/2 framing for the subsequent `HidSession::close()`.
    #[derive(Debug)]
    struct GateStream {
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        stall: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl GateStream {
        fn new() -> (Self, std::sync::Arc<std::sync::Mutex<Vec<u8>>>, std::sync::Arc<std::sync::atomic::AtomicBool>) {
            let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let stall = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            (Self { written: written.clone(), stall: stall.clone() }, written, stall)
        }
    }

    impl tokio::io::AsyncRead for GateStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl tokio::io::AsyncWrite for GateStream {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.stall.load(std::sync::atomic::Ordering::SeqCst) {
                return std::task::Poll::Pending;
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WireIndigoEvent {
        Button(u64, u64, u64),
        Key(u64, u64),
    }

    fn decode_h2_root_xpc_dicts(bytes: &[u8]) -> Vec<idevice::xpc::Dictionary> {
        use idevice::xpc::{XPCMessage, XPCObject};
        const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        assert!(bytes.starts_with(PREFACE), "missing HTTP/2 preface");
        let mut pos = PREFACE.len();
        let mut out = Vec::new();
        while pos + 9 <= bytes.len() {
            let len = ((bytes[pos] as usize) << 16) | ((bytes[pos + 1] as usize) << 8) | (bytes[pos + 2] as usize);
            let ftype = bytes[pos + 3];
            let stream_id =
                u32::from_be_bytes([bytes[pos + 5], bytes[pos + 6], bytes[pos + 7], bytes[pos + 8]]) & 0x7FFF_FFFF;
            pos += 9;
            assert!(pos + len <= bytes.len(), "truncated HTTP/2 frame");
            if ftype == 0x00 && stream_id == 1 {
                let msg = XPCMessage::decode(&bytes[pos..pos + len]).expect("valid XPC message");
                if let Some(XPCObject::Dictionary(d)) = msg.message
                    && !d.is_empty()
                {
                    out.push(d);
                }
            }
            pos += len;
        }
        out
    }

    fn decode_touch_wire(bytes: &[u8]) -> Vec<(u8, u16, u16)> {
        use idevice::core_device::hid::TOUCHSCREEN_REPORT_ID;
        use idevice::xpc::XPCObject;
        decode_h2_root_xpc_dicts(bytes)
            .into_iter()
            .filter_map(|d| {
                let XPCObject::Dictionary(payload) = d.get("payload")? else { return None };
                let XPCObject::Dictionary(send) = payload.get("send")? else { return None };
                let XPCObject::Data(report) = send.get("_0")? else { return None };
                if report.len() < 8 || report[0] != TOUCHSCREEN_REPORT_ID {
                    return None;
                }
                let state = report[3];
                let x = u16::from_le_bytes([report[4], report[5]]);
                let y = u16::from_le_bytes([report[6], report[7]]);
                Some((state, x, y))
            })
            .collect()
    }

    fn decode_indigo_wire(bytes: &[u8]) -> Vec<WireIndigoEvent> {
        use idevice::xpc::XPCObject;
        decode_h2_root_xpc_dicts(bytes)
            .into_iter()
            .filter_map(|d| {
                let XPCObject::String(kind) = d.get("messageType")? else { return None };
                let XPCObject::Dictionary(payload) = d.get("payload")? else { return None };
                match kind.as_str() {
                    "IndigoButtonEvent" => {
                        let XPCObject::UInt64(page) = payload.get("usagePage")? else { return None };
                        let XPCObject::UInt64(code) = payload.get("usageCode")? else { return None };
                        let XPCObject::UInt64(state) = payload.get("state")? else { return None };
                        Some(WireIndigoEvent::Button(*page, *code, *state))
                    }
                    "IndigoKeyboardButtonEvent" => {
                        let XPCObject::UInt64(code) = payload.get("usageCode")? else { return None };
                        let XPCObject::UInt64(state) = payload.get("state")? else { return None };
                        Some(WireIndigoEvent::Key(*code, *state))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    struct WireSession {
        session: Option<HidSession>,
        touch_bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        touch_stall: std::sync::Arc<std::sync::atomic::AtomicBool>,
        indigo_bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        indigo_stall: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl WireSession {
        async fn open() -> Self {
            let (touch_io, touch_bytes, touch_stall) = GateStream::new();
            let (indigo_io, indigo_bytes, indigo_stall) = GateStream::new();
            let touch_client = UniversalHidServiceClient::from_stream(Box::new(touch_io)).await.unwrap();
            let indigo = IndigoHidClient::from_stream(Box::new(indigo_io)).await.unwrap();
            let session = HidSession {
                display_id: crate::display::DEFAULT_HID_DISPLAY,
                screen: SCREEN,
                rotation: Rotation::Portrait,
                recovery: InputRecovery::default(),
                stream: None,
                media_mode: crate::media::MediaMode::Full { max_bitrate: 0 },
                touch: Touch { client: touch_client, surface: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN },
                indigo,
                indigo_ready_at: None,
                answers: false,
            };
            Self { session: Some(session), touch_bytes, touch_stall, indigo_bytes, indigo_stall }
        }

        fn session(&mut self) -> &mut HidSession {
            self.session.as_mut().expect("session still open")
        }

        async fn close(&mut self) {
            self.session.take().expect("session still open").close().await;
        }

        fn touch_events(&self) -> Vec<(u8, u16, u16)> {
            decode_touch_wire(&self.touch_bytes.lock().unwrap())
        }

        fn indigo_events(&self) -> Vec<WireIndigoEvent> {
            decode_indigo_wire(&self.indigo_bytes.lock().unwrap())
        }
    }

    /// S2+N1: helper-level touch recovery invariants (`send_contact` / `send_release` / `send_tap` /
    /// `send_long_press` / `send_held_drag` / `send_touch_sample`): immediate error on first contact keeps both
    /// `contact` and `tentative_contact` clean (or restores a prior `tentative_contact`), and error on `RELEASE` keeps
    /// confirmed `contact` set for `close()` / `lost_contact`.
    #[tokio::test(start_paused = true)]
    async fn touch_helpers_preserve_contact_on_release_error_and_restore_tentative_on_first_error() {
        // 1. Immediate error on first CONTACT when prior state is empty leaves both contact & tentative_contact None.
        let mut rec = InputRecovery::default();
        let mut err_sender = FnTouch(|_, _, _| Err(DeviceError::Idevice("first contact failed".into())));
        assert!(send_tap(&mut rec, 100, 200, Duration::from_millis(50), &mut err_sender).await.is_err());
        assert_eq!(rec, InputRecovery::default());
        assert!(send_long_press(&mut rec, 100, 200, Duration::from_millis(250), &mut err_sender).await.is_err());
        assert_eq!(rec, InputRecovery::default());
        assert!(
            send_held_drag(
                &mut rec,
                (100, 200),
                (300, 400),
                Duration::from_millis(250),
                4,
                Duration::ZERO,
                &mut err_sender
            )
            .await
            .is_err()
        );
        assert_eq!(rec, InputRecovery::default());
        assert!(send_touch_sample(&mut rec, true, 100, 200, &mut err_sender).await.is_err());
        assert_eq!(rec, InputRecovery::default());

        // 2. Immediate error on first CONTACT restores any pre-existing tentative_contacts rather than dropping it.
        let mut rec = InputRecovery { tentative_contacts: [Some((55, 66)), None], ..InputRecovery::default() };
        assert!(send_touch_sample(&mut rec, true, 100, 200, &mut err_sender).await.is_err());
        assert_eq!(rec.confirmed_contact(), None);
        assert_eq!(rec.tentative_contacts[0], Some((55, 66)));

        // 3. Error on RELEASE keeps confirmed contact set across tap, long_press, and touch(false).
        let mut fail_release = FnTouch(|state, _, _| {
            if state == TOUCHSCREEN_STATE_RELEASE {
                return Err(DeviceError::Idevice("release failed".into()));
            }
            Ok(())
        });
        let mut rec = InputRecovery::default();
        assert!(send_tap(&mut rec, 111, 222, Duration::from_millis(50), &mut fail_release).await.is_err());
        assert_eq!(rec.confirmed_contact(), Some((111, 222)));
        assert_eq!(rec.tentative_contacts, [None, None]);

        let mut rec = InputRecovery::default();
        assert!(send_long_press(&mut rec, 333, 444, Duration::from_millis(250), &mut fail_release).await.is_err());
        assert_eq!(rec.confirmed_contact(), Some((333, 444)));

        let mut rec = InputRecovery::default();
        send_touch_sample(&mut rec, true, 555, 666, &mut fail_release).await.unwrap();
        assert_eq!(rec.confirmed_contact(), Some((555, 666)));
        assert!(send_touch_sample(&mut rec, false, 555, 666, &mut fail_release).await.is_err());
        assert_eq!(rec.confirmed_contact(), Some((555, 666)));
    }

    /// S2+N1 end-to-end on real `HidSession`: EVERY touch entry (`tap`, `long_press`, `held_drag`, `touch(true)`,
    /// `finish_at`) stages `tentative_contact` BEFORE awaiting its first `CONTACT` (preserving #328: `session.contact()`
    /// stays `None` while `close()` sends `RELEASE`), promotes to confirmed `session.contact()` once `CONTACT` succeeds
    /// (covering hold-sleep and `RELEASE` cancellation), and clears only once `RELEASE` succeeds.
    ///
    /// Note: `idevice`'s `Http2Client` queues the stalled `CONTACT` frame in its internal write buffer before hitting
    /// `GateStream`'s stall, so when `close()` unblocks and writes `RELEASE`, the peer receives the flushed `CONTACT`
    /// immediately followed by `RELEASE` — proving why pre-send registration is required even when cancellation hits
    /// mid-write.
    #[tokio::test(start_paused = true)]
    async fn hid_session_all_touch_entries_recover_via_close_and_preserve_tentative_contact_invariant() {
        use std::sync::atomic::Ordering;
        let (hx, hy) = to_hid(215.0, 466.0, SCREEN);

        // --- 1. HidSession::tap ---
        // (a) Cancelled mid-CONTACT write: `contact()` stays None (#328), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().tap(215.0, 466.0)).await.is_err());
        assert_eq!(w.session().contact(), None, "unconfirmed tap CONTACT must not leak into confirmed contact (#328)");
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // (b) Cancelled during 50 ms hold sleep: `contact()` is confirmed Some((hx, hy)), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().tap(215.0, 466.0)).await.is_err());
        assert_eq!(w.session().contact(), Some((hx, hy)));
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy)]);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // --- 2. HidSession::long_press ---
        // (a) Cancelled mid-CONTACT write: `contact()` stays None (#328), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), w.session().long_press(215.0, 466.0, 1.0)).await.is_err()
        );
        assert_eq!(w.session().contact(), None, "unconfirmed long_press CONTACT must not leak (#328)");
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // (b) Cancelled during hold sleep: `contact()` is confirmed Some((hx, hy)), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), w.session().long_press(215.0, 466.0, 1.0)).await.is_err()
        );
        assert_eq!(w.session().contact(), Some((hx, hy)));
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // --- 3. HidSession::held_drag ---
        // (a) Cancelled mid-first-CONTACT write: `contact()` stays None (#328), `close()` emits RELEASE at start.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                w.session().held_drag((215.0, 466.0), (300.0, 500.0), 0.5, 0.4),
            )
            .await
            .is_err()
        );
        assert_eq!(w.session().contact(), None, "unconfirmed held_drag CONTACT must not leak (#328)");
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // (b) Cancelled during hold phase: `contact()` is confirmed Some((hx, hy)), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                w.session().held_drag((215.0, 466.0), (300.0, 500.0), 0.5, 0.4),
            )
            .await
            .is_err()
        );
        assert_eq!(w.session().contact(), Some((hx, hy)));
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // --- 4. HidSession::touch(true / false) ---
        // (a) Cancelled mid-touch(true) write: `contact()` stays None (#328), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().touch(true, 215.0, 466.0)).await.is_err());
        assert_eq!(w.session().contact(), None, "unconfirmed touch(true) CONTACT must not leak (#328)");
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);

        // (b) touch(true) confirmed, then touch(false) cancelled mid-write: `contact()` stays confirmed, `close()` lifts.
        let mut w = WireSession::open().await;
        w.session().touch(true, 215.0, 466.0).await.unwrap();
        assert_eq!(w.session().contact(), Some((hx, hy)));
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().touch(false, 215.0, 466.0)).await.is_err());
        assert_eq!(w.session().contact(), Some((hx, hy)), "cancelled touch(false) must not clear confirmed contact");
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy)]);
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        // `close()` drains the buffered RELEASE from the cancelled touch(false) and sends its own compensating RELEASE.
        assert_eq!(
            w.touch_events(),
            [
                (TOUCHSCREEN_STATE_CONTACT, hx, hy),
                (TOUCHSCREEN_STATE_RELEASE, hx, hy),
                (TOUCHSCREEN_STATE_RELEASE, hx, hy),
            ]
        );

        // --- 5. HidSession::finish_at ---
        // (a) Cancelled mid-CONTACT write: `contact()` stays None (#328), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().finish_at((1234, 5678))).await.is_err());
        assert_eq!(w.session().contact(), None);
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.touch_events(),
            [(TOUCHSCREEN_STATE_CONTACT, 1234, 5678), (TOUCHSCREEN_STATE_RELEASE, 1234, 5678)]
        );

        // (b) Cancelled during 30 ms hold sleep: `contact()` is confirmed, `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        assert!(tokio::time::timeout(Duration::from_millis(10), w.session().finish_at((1234, 5678))).await.is_err());
        assert_eq!(w.session().contact(), Some((1234, 5678)));
        w.close().await;
        assert_eq!(
            w.touch_events(),
            [(TOUCHSCREEN_STATE_CONTACT, 1234, 5678), (TOUCHSCREEN_STATE_RELEASE, 1234, 5678)]
        );

        // --- 6. HidSession::drag ---
        // (a) Cancelled mid-sample-0 CONTACT write: `contact()` stays None (#328), `close()` emits RELEASE.
        let mut w = WireSession::open().await;
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), w.session().drag((215.0, 466.0), (300.0, 500.0), 0.4))
                .await
                .is_err()
        );
        assert_eq!(w.session().contact(), None, "unconfirmed drag sample-0 CONTACT must not leak (#328)");
        assert!(w.touch_events().is_empty());
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);
    }

    /// S2+N1 end-to-end on real `HidSession`: `press` (mid-Down and mid-hold cancellation), `type_usages` (mid-modifier
    /// Down cancellation), and combined multi-category `close()` all emit exact compensating `Up` / `RELEASE` frames on
    /// the real XPC wire in reverse order.
    #[tokio::test(start_paused = true)]
    async fn hid_session_press_modifier_and_close_emit_wire_releases() {
        use std::sync::atomic::Ordering;
        let (home_page, home_code, _) = Button::Home.usage();
        let (lock_page, lock_code, _) = Button::Lock.usage();

        // 1. HidSession::press cancelled mid-Down write -> `close()` drains Down and emits ButtonState::Up on wire.
        let mut w = WireSession::open().await;
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().press(Button::Home)).await.is_err());
        assert!(w.indigo_events().is_empty());
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Down.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Up.raw()),
            ]
        );

        // 2. HidSession::press cancelled during 200 ms Lock hold -> `close()` emits ButtonState::Up on Indigo wire.
        let mut w = WireSession::open().await;
        assert!(tokio::time::timeout(Duration::from_millis(50), w.session().press(Button::Lock)).await.is_err());
        assert_eq!(w.indigo_events(), [WireIndigoEvent::Button(lock_page, lock_code, ButtonState::Down.raw())]);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Button(lock_page, lock_code, ButtonState::Down.raw()),
                WireIndigoEvent::Button(lock_page, lock_code, ButtonState::Up.raw()),
            ]
        );

        // 3. HidSession::type_usages & paste_shortcut cancelled mid-modifier-Down write -> `close()` emits modifier Up.
        let mut w = WireSession::open().await;
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                w.session().type_usages(vec![(0x04, vec![KEY_LEFT_GUI])], Duration::ZERO),
            )
            .await
            .is_err()
        );
        assert!(w.indigo_events().is_empty());
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Key(KEY_LEFT_GUI, ButtonState::Down.raw()),
                WireIndigoEvent::Key(KEY_LEFT_GUI, ButtonState::Up.raw()),
            ]
        );

        let mut w = WireSession::open().await;
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().paste_shortcut()).await.is_err());
        assert!(w.indigo_events().is_empty());
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Key(KEY_LEFT_GUI, ButtonState::Down.raw()),
                WireIndigoEvent::Key(KEY_LEFT_GUI, ButtonState::Up.raw()),
            ]
        );

        // 4. Unmodified regular keys (`delete_backward` = 0x2A, `type_ascii("a")` = 0x04) cancelled mid-Down write ->
        //    `close()` drains Down and emits `Key(usage, Up)` on Indigo wire (preventing iOS auto-repeat).
        const KEY_DELETE: u64 = 0x2A;
        let mut w = WireSession::open().await;
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().delete_backward()).await.is_err());
        assert!(w.indigo_events().is_empty());
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Key(KEY_DELETE, ButtonState::Down.raw()),
                WireIndigoEvent::Key(KEY_DELETE, ButtonState::Up.raw()),
            ]
        );

        let mut w = WireSession::open().await;
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(20), w.session().type_ascii("a")).await.is_err());
        assert!(w.indigo_events().is_empty());
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [WireIndigoEvent::Key(KEY_A, ButtonState::Down.raw()), WireIndigoEvent::Key(KEY_A, ButtonState::Up.raw()),]
        );

        // 5. Cold `HidSession::press` honours BOTH `wait_indigo_ready()` (#335) AND `wait_arrived_on()` before holding
        //    the button, and cancelling mid-`wait_arrived` marks `answers = false` while `close()` releases the button.
        let (indigo_io, indigo_bytes, _indigo_stall) = GateStream::new();
        let indigo = IndigoHidClient::from_stream(Box::new(indigo_io)).await.unwrap();
        let touch_rtt = Duration::from_millis(50);
        let touch_client = touch_client(Some(touch_rtt)).await;
        let mut cold = HidSession {
            display_id: crate::display::DEFAULT_HID_DISPLAY,
            screen: SCREEN,
            rotation: Rotation::Portrait,
            recovery: InputRecovery::default(),
            stream: None,
            media_mode: crate::media::MediaMode::Full { max_bitrate: 0 },
            touch: Touch { client: touch_client, surface: DIGITIZER_SURFACE_MAIN_TOUCHSCREEN },
            indigo,
            indigo_ready_at: Some(tokio::time::Instant::now() + INDIGO_SETTLE),
            answers: true,
        };
        let home_hold = Duration::from_millis(Button::Home.usage().2);
        let t0 = tokio::time::Instant::now();
        cold.press(Button::Home).await.unwrap();
        let cold_elapsed = t0.elapsed();
        assert!(
            cold_elapsed >= INDIGO_SETTLE + touch_rtt + home_hold,
            "cold press must wait INDIGO_SETTLE + wait_arrived RTT + hold: {cold_elapsed:?}"
        );
        assert!(cold.answers, "successful wait_arrived keeps answers=true");
        assert!(cold.indigo_ready_at.is_none(), "INDIGO_SETTLE consumed on first Indigo event");
        // Second (warm) press skips INDIGO_SETTLE but still waits for wait_arrived RTT + hold.
        let t1 = tokio::time::Instant::now();
        cold.press(Button::Home).await.unwrap();
        let warm_elapsed = t1.elapsed();
        assert!(
            warm_elapsed >= touch_rtt + home_hold && warm_elapsed < INDIGO_SETTLE,
            "warm press must wait wait_arrived RTT + hold without repeating INDIGO_SETTLE: {warm_elapsed:?}"
        );
        // Cancel a third press mid-wait_arrived (20 ms < 50 ms RTT): `answers` flips false and `close()` releases Home.
        assert!(tokio::time::timeout(Duration::from_millis(20), cold.press(Button::Home)).await.is_err());
        assert!(!cold.answers, "cancelled wait_arrived must disable future reach checks");
        cold.close().await;
        assert_eq!(
            decode_indigo_wire(&indigo_bytes.lock().unwrap()),
            [
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Down.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Up.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Down.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Up.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Down.raw()),
                WireIndigoEvent::Button(home_page, home_code, ButtonState::Up.raw()),
            ]
        );

        // 6. Combined close(): button (Lock) + modifier (Shift) + finger contact all release on wire in reverse.
        let mut w = WireSession::open().await;
        let (hx, hy) = to_hid(100.0, 200.0, SCREEN);
        w.session().touch(true, 100.0, 200.0).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), w.session().press(Button::Lock)).await.is_err());
        w.indigo_stall.store(true, Ordering::SeqCst);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                w.session().type_usages(vec![(0x04, vec![KEY_LEFT_SHIFT, KEY_LEFT_GUI])], Duration::ZERO),
            )
            .await
            .is_err()
        );
        w.indigo_stall.store(false, Ordering::SeqCst);
        w.close().await;
        assert_eq!(
            w.indigo_events(),
            [
                WireIndigoEvent::Button(lock_page, lock_code, ButtonState::Down.raw()),
                WireIndigoEvent::Key(KEY_LEFT_SHIFT, ButtonState::Down.raw()),
                WireIndigoEvent::Button(lock_page, lock_code, ButtonState::Up.raw()),
                WireIndigoEvent::Key(KEY_LEFT_SHIFT, ButtonState::Up.raw()),
            ]
        );
        assert_eq!(w.touch_events(), [(TOUCHSCREEN_STATE_CONTACT, hx, hy), (TOUCHSCREEN_STATE_RELEASE, hx, hy)]);
    }

    /// Decodes every multitouch/touchscreen HID report on the XPC wire into its per-contact `(identity, touching, x, y)`
    /// tuples so multi-finger pinch frames and two-finger releases can be verified byte-for-byte.
    fn decode_multitouch_wire(bytes: &[u8]) -> Vec<Vec<(u8, bool, u16, u16)>> {
        use idevice::core_device::hid::TOUCHSCREEN_REPORT_ID;
        use idevice::xpc::XPCObject;
        decode_h2_root_xpc_dicts(bytes)
            .into_iter()
            .filter_map(|d| {
                let XPCObject::Dictionary(payload) = d.get("payload")? else { return None };
                let XPCObject::Dictionary(send) = payload.get("send")? else { return None };
                let XPCObject::Data(report) = send.get("_0")? else { return None };
                if report.len() < 8 || report[0] != TOUCHSCREEN_REPORT_ID {
                    return None;
                }
                let count = report[1] as usize;
                let mut contacts = Vec::with_capacity(count);
                for slot in 0..count {
                    let off = 3 + slot * 5;
                    if off + 5 > report.len() {
                        break;
                    }
                    let state = report[off];
                    let touching = (state & 0xC0) == 0xC0;
                    let identity = state & 0x3F;
                    let x = u16::from_le_bytes([report[off + 1], report[off + 2]]);
                    let y = u16::from_le_bytes([report[off + 3], report[off + 4]]);
                    contacts.push((identity, touching, x, y));
                }
                Some(contacts)
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn hid_pinch_multitouch_wire_rotations_cancellation_and_finish_contacts() {
        use std::sync::atomic::Ordering;

        // 1. All 4 rotations: verify two-finger `build_multitouch_report` wire frames have 2-frame start hold,
        //    rotated trajectory mapped via `map_point`, synchronized identities 0 & 1, and simultaneous release.
        for rot in [Rotation::Portrait, Rotation::TopToRight, Rotation::UpsideDown, Rotation::TopToLeft] {
            let mut w = WireSession::open().await;
            w.session().rotation = rot;
            let logical = rot.orient(SCREEN);
            let center = (logical.width / 2.0, logical.height / 2.0);
            let plan = ictl_types::PinchPlan::compute(center, logical, 2.0, 45.0, 200).unwrap();
            w.session().pinch(&plan).await.unwrap();
            assert!(w.session().contacts().is_empty(), "completed pinch leaves zero active contacts");
            assert_eq!(w.session().contact(), None);

            let frames = decode_multitouch_wire(&w.touch_bytes.lock().unwrap());
            // 2 start hold frames + plan.steps trajectory frames + 1 final release frame.
            assert_eq!(frames.len(), 2 + plan.steps + 1, "rotation={rot:?}");
            let (s0, s1) = plan.start_pair();
            let hs0 = map_point(s0, SCREEN, rot).unwrap();
            let hs1 = map_point(s1, SCREEN, rot).unwrap();
            assert_eq!(frames[0], vec![(0, true, hs0.0, hs0.1), (1, true, hs1.0, hs1.1)], "frame 0 hold ({rot:?})");
            assert_eq!(frames[1], vec![(0, true, hs0.0, hs0.1), (1, true, hs1.0, hs1.1)], "frame 1 hold ({rot:?})");
            let (e0, e1) = plan.end_pair();
            let he0 = map_point(e0, SCREEN, rot).unwrap();
            let he1 = map_point(e1, SCREEN, rot).unwrap();
            assert_eq!(
                frames[frames.len() - 2],
                vec![(0, true, he0.0, he0.1), (1, true, he1.0, he1.1)],
                "final contact ({rot:?})"
            );
            assert_eq!(
                frames[frames.len() - 1],
                vec![(0, false, he0.0, he0.1), (1, false, he1.0, he1.1)],
                "final two-finger release ({rot:?})"
            );
            w.close().await;
        }

        // 2. Mid-pinch cancellation during start-hold stall (before frame 0 flushes):
        //    confirmed `contacts()` MUST stay empty (no phantom finish_contacts), while `close()` emits two-finger
        //    `touching: false` release for both tentative identities!
        let mut w = WireSession::open().await;
        let plan = ictl_types::PinchPlan::compute((215.0, 466.0), SCREEN, 2.0, 0.0, 300).unwrap();
        let (s0, s1) = plan.start_pair();
        let hs0 = to_hid(s0.0, s0.1, SCREEN);
        let hs1 = to_hid(s1.0, s1.1, SCREEN);
        w.touch_stall.store(true, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(10), w.session().pinch(&plan)).await.is_err());
        assert!(
            w.session().contacts().is_empty(),
            "unconfirmed first pinch frame must not leak into confirmed contacts"
        );
        w.touch_stall.store(false, Ordering::SeqCst);
        w.close().await;
        let frames = decode_multitouch_wire(&w.touch_bytes.lock().unwrap());
        assert_eq!(
            frames.last().unwrap(),
            &vec![(0, false, hs0.0, hs0.1), (1, false, hs1.0, hs1.1)],
            "close() must lift both tentative fingers"
        );

        // 3. Mid-pinch cancellation AFTER contacts are confirmed (during inter-frame sleep):
        //    `contacts()` exposes BOTH confirmed identities (0 and 1) AND `close()` releases BOTH with touching:false.
        let mut w = WireSession::open().await;
        let plan = ictl_types::PinchPlan::compute((215.0, 466.0), SCREEN, 0.5, -30.0, 400).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(80), w.session().pinch(&plan)).await.is_err());
        let stuck = w.session().contacts();
        assert_eq!(stuck.len(), 2, "both fingers must be tracked as confirmed contacts: {stuck:?}");
        assert_eq!(stuck[0].0, 0);
        assert_eq!(stuck[1].0, 1);
        w.close().await;
        let frames = decode_multitouch_wire(&w.touch_bytes.lock().unwrap());
        assert_eq!(
            frames.last().unwrap(),
            &vec![(0, false, stuck[0].1, stuck[0].2), (1, false, stuck[1].1, stuck[1].2)],
            "close() must emit two-finger release at the exact last confirmed positions"
        );

        // 4. `finish_contacts` on a fresh session re-touches and lifts BOTH identities from `stuck`.
        let mut w2 = WireSession::open().await;
        w2.session().finish_contacts(&stuck).await.unwrap();
        assert!(w2.session().contacts().is_empty());
        let finish_frames = decode_multitouch_wire(&w2.touch_bytes.lock().unwrap());
        assert_eq!(
            finish_frames,
            vec![
                vec![(0, true, stuck[0].1, stuck[0].2), (1, true, stuck[1].1, stuck[1].2)],
                vec![(0, false, stuck[0].1, stuck[0].2), (1, false, stuck[1].1, stuck[1].2)],
            ]
        );
        w2.close().await;

        // 5. Same-session reuse after mid-pinch cancellation (WITHOUT calling `close()`):
        //    calling `tap` on the SAME open `HidSession` MUST emit a two-finger `touching: false` release for the
        //    stale pinch identities BEFORE the new tap's contact frame, leaving `contacts()` empty.
        let mut w3 = WireSession::open().await;
        let plan3 = ictl_types::PinchPlan::compute((215.0, 466.0), SCREEN, 0.5, -30.0, 400).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(80), w3.session().pinch(&plan3)).await.is_err());
        let stuck3 = w3.session().contacts();
        assert_eq!(stuck3.len(), 2, "both fingers must be stuck before same-session tap");
        let before_tap_frames = decode_multitouch_wire(&w3.touch_bytes.lock().unwrap()).len();
        let (tx, ty) = to_hid(100.0, 200.0, SCREEN);
        w3.session().tap(100.0, 200.0).await.unwrap();
        assert!(w3.session().contacts().is_empty(), "same-session tap must clear all active contacts");
        let frames3 = decode_multitouch_wire(&w3.touch_bytes.lock().unwrap());
        let single_id = TOUCHSCREEN_STATE_CONTACT & 0x3F;
        assert_eq!(
            &frames3[before_tap_frames..],
            &[
                vec![(0, false, stuck3[0].1, stuck3[0].2), (1, false, stuck3[1].1, stuck3[1].2)],
                vec![(single_id, true, tx, ty)],
                vec![(single_id, false, tx, ty)],
            ],
            "same-session tap after cancelled pinch must release both stale fingers first"
        );
        w3.close().await;

        // 6. Same-session `touch(true)` + `touch(false)` after mid-pinch cancellation (WITHOUT calling `close()`):
        //    slot-1 guard in `send_touch_sample` MUST lift both stale pinch fingers BEFORE starting the single touch.
        let mut w4 = WireSession::open().await;
        let plan4 = ictl_types::PinchPlan::compute((215.0, 466.0), SCREEN, 2.0, 30.0, 400).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(80), w4.session().pinch(&plan4)).await.is_err());
        let stuck4 = w4.session().contacts();
        assert_eq!(stuck4.len(), 2, "both fingers must be stuck before same-session touch");
        let before_touch_frames = decode_multitouch_wire(&w4.touch_bytes.lock().unwrap()).len();
        let (tx4, ty4) = to_hid(120.0, 240.0, SCREEN);
        w4.session().touch(true, 120.0, 240.0).await.unwrap();
        assert_eq!(w4.session().contacts(), vec![(0, tx4, ty4)]);
        w4.session().touch(false, 120.0, 240.0).await.unwrap();
        assert!(w4.session().contacts().is_empty(), "touch(false) must leave zero active contacts");
        let frames4 = decode_multitouch_wire(&w4.touch_bytes.lock().unwrap());
        assert_eq!(
            &frames4[before_touch_frames..],
            &[
                vec![(0, false, stuck4[0].1, stuck4[0].2), (1, false, stuck4[1].1, stuck4[1].2)],
                vec![(single_id, true, tx4, ty4)],
                vec![(single_id, false, tx4, ty4)],
            ],
            "same-session touch(true) after cancelled pinch must release both stale fingers first"
        );
        w4.close().await;
    }
}
