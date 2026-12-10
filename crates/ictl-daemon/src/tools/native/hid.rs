//! Native HID gestures, Home, text typing/replacing, and paste prompt handling.

use super::super::*;
use super::AX_WAIT;

/// After Cmd-V: how long for the text to show in the field, answering the paste prompt meanwhile
const PASTE_WAIT: Duration = Duration::from_secs(5);

/// How long a field emptied by [`Daemon::native_replace`] may take to read as empty
const CLEAR_WAIT: Duration = Duration::from_millis(1500);

/// After the paste prompt was answered, a field that already showed the text and doesn't change for this long took
/// the paste as it was: the pasted text replaced the same text, selected (Spotlight keeps the last search selected).
/// A paste shows in the field within about half a second of the answer
pub(super) const PASTE_SAME_SETTLE: Duration = Duration::from_millis(1000);
/// After Cmd-V, how long only SpringBoard is looked at for the paste prompt before the app is read too: an app pasting
/// into a web page waits for the prompt's answer, and reading it meanwhile times out and can leave remoteAXService
/// stuck for a while (Safari, iOS 27.2.1: the prompt came 1.2 s after Cmd-V; read at 1 s, the read timed out and
/// the next session's handshake took 16 s). iOS asks for every paste of ours, so this is rarely waited out
const PROMPT_GRACE: Duration = Duration::from_millis(2500);
/// After the paste prompt was answered, at least this long for the text to show in the field (the 5 s of
/// [`PASTE_WAIT`] may be mostly gone by then)
const PASTE_AFTER_ANSWER: Duration = Duration::from_millis(2500);
/// The paste prompt takes taps only about a second after it can be read (Safari, iOS 27.2.1: read 0.27 s after Cmd-V,
/// taps at 0.27 and 0.76 s did nothing, the one at 1.23 s answered it): tapped once it was seen this long ago. One that
/// is still there after a tap is tapped again
const PROMPT_SHOWN: Duration = Duration::from_millis(800);

/// Backoff between failed AX reads while waiting for a paste prompt or field update (avoids 100% CPU spin)
const PASTE_POLL: Duration = Duration::from_millis(150);

/// Home is answered no sooner than this after it was pressed, and no AX request is sent during this window:
/// what Home closes on the home screen animates meanwhile, and reopening `remoteAXService` while an outgoing app is
/// still frontmost lets `axauditd` start a fresh `treeDump` right as the app suspends (deadlocking `axauditd`).
pub(super) const HOME_ANIMATION: Duration = Duration::from_millis(600);

enum PasteTarget<'a> {
    Append(Option<(ictl_ax::ObjectRef, &'a str)>),
    Replace(ictl_ax::ObjectRef),
}

/// What a paste did, as far as the fields show
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pasted {
    /// A field changed and now holds the text
    Typed,
    /// The field shows the insertion with surrounding whitespace removed.
    Trimmed,
    /// A field held the text before and still does, unchanged: the paste replaced the same text, or didn't go in
    Unchanged,
    /// A password field or custom-drawn field: its value can't be read, though system overlays were read in full or
    /// the paste prompt was already answered
    Unreadable,
    /// No paste prompt was answered, the field could not be read, AND system overlays could not be read in full: an
    /// "Allow Paste" prompt may be waiting unseen, so we cannot claim the paste succeeded or press Return
    OverlaysUnreadable,
    /// No field holds the text
    Missing,
}

/// Result of one [`Daemon::paste_prompt`] check: whether "Allow Paste" is visible, whether an overlay/SpringBoard
/// check ran at all, and whether overlays were complete enough to confirm no paste prompt is hiding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PastePromptCheck {
    pub(super) allow: Option<(f64, f64)>,
    pub(super) checked: bool,
    pub(super) overlays_complete: bool,
}

/// Whether `s` read SpringBoard completely enough to confirm no "Allow Paste" prompt is hiding:
/// when SpringBoard itself is frontmost the prompt lives in `s.app`, otherwise it lives in `s.overlays`.
pub(super) fn overlays_readable_for_prompt(s: &ictl_device::ax::AxScreen) -> bool {
    s.overlays_complete && (!s.springboard_front || s.app_complete)
}

/// What a look at the field after pasting means: done with this outcome, or look again (None). `answered`: how long
/// ago the paste prompt was answered; `overlays_complete`: whether system overlays (or frontmost SpringBoard) were
/// read in full on this iteration; `late`: the time for pasting is up
pub(super) fn paste_outcome(
    seen: Pasted,
    answered: Option<Duration>,
    overlays_complete: bool,
    late: bool,
) -> Option<Pasted> {
    let settled = answered.is_some_and(|t| t >= PASTE_SAME_SETTLE);
    match seen {
        Pasted::Typed | Pasted::Trimmed => Some(seen),
        // only once the prompt was answered: before that, the paste hasn't gone in yet. A field that can't be read
        // won't tell more by waiting (it used to be looked at for all of the 5 s, the phone held meanwhile)
        Pasted::Unchanged | Pasted::Unreadable if settled => Some(seen),
        // never asked: iOS asks for every paste of ours, so nothing may have been pasted at all
        Pasted::Unchanged if late => Some(Pasted::Missing),
        // never asked, field unreadable, and overlays weren't read in full: we cannot rule out an unseen paste prompt
        Pasted::Unreadable if late && answered.is_none() && !overlays_complete => Some(Pasted::OverlaysUnreadable),
        _ if late => Some(seen),
        _ => None,
    }
}

/// Compare only the original focused field's raw value, preserving whitespace. Whitespace the field changed (a
/// single-line field turns a pasted newline into a space) makes it [`Pasted::Trimmed`], not missing
pub(super) fn paste_seen(now: Option<&str>, old: &str, wanted: &str) -> Pasted {
    let Some(now) = now else { return Pasted::Unreadable };
    let shown = input::bare(wanted);
    if input::newly_typed(old, now, wanted) {
        Pasted::Typed
    } else if input::typed_but_whitespace(old, now, wanted) {
        Pasted::Trimmed
    } else if now == old && !shown.is_empty() && input::bare(old).contains(&shown) {
        Pasted::Unchanged
    } else if !shown.is_empty() && input::bare(now).contains(&shown) && !now.starts_with(old) {
        Pasted::Unreadable // a selection may have been replaced
    } else {
        Pasted::Missing
    }
}

pub(super) fn append_seen(
    field: Option<&ictl_ax::Element>,
    object: ictl_ax::ObjectRef,
    old: &str,
    wanted: &str,
) -> Pasted {
    match field {
        Some(f) if f.object == Some(object) => paste_seen(Some(shown_text(f)), old, wanted),
        Some(_) => Pasted::Missing,
        None => Pasted::Unreadable,
    }
}

/// The on-screen keyboard is up: a Keyboard element, or its keys (the keyboard's process reads as the app's own
/// elements at times, then no Keyboard is made of them, `ictl_ax::node`)
fn keyboard_up(tree: &Tree) -> bool {
    tree.elements.iter().any(|e| e.kind == "Keyboard") || tree.elements.iter().filter(|e| e.kind == "Key").count() >= 8
}

/// The paste prompt's "Allow Paste" button ("“Notes” would like to paste from “dtpasteboardd”"), when it is up. Known
/// by its text in Chinese and English; in any other language by its place: the prompt's two buttons are Allow and
/// Don't Allow, Allow first (on the left side by side, on top stacked). The prompt is known by the process name in it
pub(super) fn paste_allow(tree: &Tree) -> Option<(f64, f64)> {
    let at = tree.elements.iter().position(|e| e.kind == "Alert")?;
    let alert = &tree.elements[at];
    if !alert.label.contains("dtpasteboardd") {
        return None;
    }
    let r = alert.visible;
    let inside = |e: &&elements::Element| {
        let (x, y) = (e.center.0 as f64, e.center.1 as f64);
        x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h
    };
    let buttons: Vec<_> = tree.elements[at + 1..].iter().filter(|e| e.kind == "Button").filter(inside).collect();
    let named = buttons.iter().find(|e| matches!(e.label.as_str(), "允许粘贴" | "Allow Paste" | "允許貼上"));
    let first = || (buttons.len() == 2).then(|| *buttons.iter().min_by_key(|e| (e.center.1, e.center.0)).unwrap());
    named.copied().or_else(first).map(|e| (e.center.0 as f64, e.center.1 as f64))
}

/// Injectable operations for [`run_native_home`] so tests pin every ordering invariant (`close_ax` before Home and
/// before the swipe-up fallback, waiting [`HOME_ANIMATION`] after the leave action returns before any AX poll, and
/// leaving `HOME_SETTLE` intact).
pub(super) trait NativeHomeOps: super::LeaveOps {
    fn alert(&mut self) -> impl std::future::Future<Output = crate::error::Result<Option<String>>>;
    fn open_hid(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn press_home(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn swipe_up(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn reached_home(&mut self) -> impl std::future::Future<Output = bool>;
    fn foreground(&mut self) -> impl std::future::Future<Output = String>;
}

/// Core state machine for [`Daemon::native_home`]:
/// 1. Check blocking system alerts first when `!watched` (so Home isn't pressed under an alert).
/// 2. Open the HID session first (case #157: opening an idle HID session takes ~0.6 s and must not consume
///    `HOME_ANIMATION`).
/// 3. Via [`super::close_ax_and_leave`], close `remoteAXService`, press Home, and wait out [`HOME_ANIMATION`]
///    (600 ms after Home returns) without sending any AX request — cancelling any in-flight tap-triggered `treeDump`
///    and avoiding a fresh outgoing-app dump while iOS suspends the app, while also leaving `HOME_SETTLE` untouched.
/// 4. If Home didn't reach SpringBoard, repeat the same `close_ax_and_leave(HOME_ANIMATION)` sequence for the
///    bottom-edge swipe-up fallback.
pub(super) async fn run_native_home<Ops: NativeHomeOps>(
    watched: bool,
    mut ops: Ops,
) -> crate::error::Result<(String, bool)> {
    if !watched && let Some(text) = ops.alert().await? {
        return Ok((
            ictl_l10n::trf!(
                "{},按 Home 不会生效,没有按;{TAP_ALERT}",
                "{}, pressing Home would have no effect, not pressed; {TAP_ALERT_EN}",
                blocking(&text)
            ),
            true,
        ));
    }
    // the HID session opened first, the wait below counted after the press: opening it (the screen stream, about
    // 0.6 s after the daemon left it idle) used up the whole wait, and an app launched right after a Home on the
    // home screen was sent back there (7 times in 8; 0 in 8 with the session already open)
    ops.open_hid().await?;
    super::close_ax_and_leave(HOME_ANIMATION, &mut ops, async |o| o.press_home().await).await?;
    if ops.reached_home().await {
        return Ok((ictl_l10n::tr!("已按 home", "Pressed home").into(), false));
    }
    super::close_ax_and_leave(HOME_ANIMATION, &mut ops, async |o| o.swipe_up().await).await?;
    if ops.reached_home().await {
        let text = ictl_l10n::tr!(
            "已按 home(Home 键没反应,改为从屏幕底部上滑)",
            "Pressed home (the key did nothing, swiped up from the bottom edge instead)"
        );
        return Ok((text.into(), false));
    }
    if let Some(text) = ops.alert().await? {
        return Ok((
            ictl_l10n::trf!(
                "{},按 Home 没有生效,先点弹窗上的按钮",
                "{}, pressing Home had no effect; first tap a button on the alert",
                blocking(&text)
            ),
            true,
        ));
    }
    let app = ops.foreground().await;
    let text = ictl_l10n::trf!(
        "已按 home,但前台还是 {app},先截图看看",
        "Pressed home, but the foreground is still {app}; take a screenshot"
    );
    Ok((text, false))
}

struct DaemonNativeHomeOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl super::LeaveOps for DaemonNativeHomeOps<'_> {
    async fn close_ax(&mut self) {
        self.daemon.close_ax(self.g).await;
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

impl NativeHomeOps for DaemonNativeHomeOps<'_> {
    async fn alert(&mut self) -> crate::error::Result<Option<String>> {
        Ok(self.daemon.native_alert(self.g).await?.1)
    }

    async fn open_hid(&mut self) -> crate::error::Result<()> {
        self.daemon.hid(self.g).await?;
        Ok(())
    }

    async fn press_home(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(h.press(Button::Home))).await
    }

    async fn swipe_up(&mut self) -> crate::error::Result<()> {
        let s = self.daemon.screen(self.g).await?;
        let (from, to) = ((s.width / 2.0, s.height - 2.0), (s.width / 2.0, s.height * 0.55));
        self.daemon.hid_do_rotated(self.g, None, move |h| Box::pin(h.drag(from, to, 0.25))).await
    }

    async fn reached_home(&mut self) -> bool {
        self.daemon.native_reached_home(self.g).await
    }

    async fn foreground(&mut self) -> String {
        self.daemon.native_foreground(self.g).await.unwrap_or_default()
    }
}

impl Daemon {
    /// Home, natively: not pressed under a system alert (it would do nothing), and confirmed by the home screen
    /// coming to the front; when the key does nothing, a swipe up from the bottom edge does it. The bool: the text
    /// reports a system alert ([`crate::protocol::Outcome::alert_reported`])
    pub(crate) async fn native_home(&self, g: &mut Inner, watched: bool) -> crate::error::Result<(String, bool)> {
        run_native_home(watched, DaemonNativeHomeOps { daemon: self, g }).await
    }

    /// Whether the home screen comes to the front within [`HOME_SETTLE`]
    async fn native_reached_home(&self, g: &mut Inner) -> bool {
        let deadline = Instant::now() + HOME_SETTLE;
        loop {
            if self.native_foreground(g).await.is_ok_and(|b| b == SPRINGBOARD) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// A tap at a point through HID, the interface's rotation read first
    pub(crate) async fn native_tap(&self, g: &mut Inner, x: f64, y: f64) -> crate::error::Result<()> {
        self.native_tap_with_rotation(g, x, y, None).await
    }

    /// Like [`Self::native_tap`], reusing an already-measured interface `rotation` to avoid a duplicate lockdown query.
    pub(crate) async fn native_tap_with_rotation(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        rotation: Option<Rotation>,
    ) -> crate::error::Result<()> {
        self.hid_do_rotated(g, rotation, move |h| Box::pin(h.tap(x, y))).await
    }

    pub(crate) async fn native_long_press_with_rotation(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        seconds: f64,
        rotation: Option<Rotation>,
    ) -> crate::error::Result<()> {
        self.hid_do_rotated(g, rotation, move |h| Box::pin(h.long_press(x, y, seconds))).await
    }

    /// Typing, natively: all text is pasted, the paste prompt answered, and the field read back before the
    /// pasteboard is put back and Return pressed. Not as keys: HID keys go through the hardware keyboard's input
    /// source, which composed them as pinyin with the on-screen keyboard showing English («wifi» became marked
    /// pinyin «w i f i»), and the "next keyboard" button names the keyboard it switches to, not the one shown
    pub(crate) async fn native_type(
        &self,
        g: &mut Inner,
        text: &str,
        submit: bool,
        field_verified: &mut Option<bool>,
    ) -> crate::error::Result<String> {
        run_native_type(text, submit, field_verified, DaemonNativeTypeOps { daemon: self, g }).await
    }

    /// Replaces a single focused, readable field natively ([`Daemon::replace_text`]). Verifies the full value before
    /// sending Return
    pub(crate) async fn native_replace(
        &self,
        g: &mut Inner,
        text: &str,
        submit: bool,
    ) -> crate::error::Result<(String, Delivery)> {
        let before = self.ax_snapshot(g, AX_WAIT, false).await.map_err(Error::preflight)?;
        if !keyboard_up(&self.snapshot_tree(g, &before).await.map_err(Error::preflight)?) {
            return Err(Error::preflight(ictl_l10n::tr!(
                "屏幕上没有键盘，先点一下要替换的输入框",
                "No keyboard on screen; tap the field you want to replace first"
            )));
        }
        let (target, old) = focused_text_field(&before)
            .and_then(|f| Some((f.object?, shown_text(f))))
            .ok_or_else(|| {
                ictl_l10n::tr!(
                    "无法确认当前聚焦的是可读的普通输入框，没有替换文字",
                    "Couldn't identify a readable focused text field; no text was replaced"
                )
            })
            .map_err(Error::preflight)?;
        if old != text {
            let result = async {
                self.hid_do(g, |h| Box::pin(h.select_all())).await?;
                let seen = if text.is_empty() {
                    // emptying: Delete takes the selection, nothing is pasted (no paste prompt)
                    self.hid_do(g, |h| Box::pin(h.delete_backward())).await?;
                    self.native_field_emptied(g, target).await.map_err(Error::readback)?
                } else {
                    self.native_paste(g, text, &before, PasteTarget::Replace(target)).await?.0
                };
                if seen != Pasted::Typed {
                    return Err(Error::readback(ictl_l10n::tr!(
                        "替换后无法核对输入框全文，未按回车；请查看手机界面",
                        "Couldn't verify the full field value after the replacement; Return was not pressed"
                    )));
                }
                Ok(())
            }
            .await;
            if let Err(err) = result {
                if let Err(cause) = self.collapse_field_selection(g, target).await {
                    let message = ictl_l10n::trf!(
                        "{err}（无法收起原输入框的选区，请在重试前查看屏幕：{cause}）",
                        "{err} (couldn't collapse the original selection; inspect the screen before retrying: {cause})"
                    );
                    return Err(err.with_message(message));
                }
                return Err(err);
            }
        }
        if submit {
            self.hid_do(g, |h| Box::pin(h.type_ascii("\n")))
                .await
                .map_err(|e| if old == text { e } else { Error::action(Delivery::Sent, FailureStage::Send, e) })?;
        }
        let delivery = if old != text || submit { Delivery::Sent } else { Delivery::NotSent };
        Ok((input::replaced(text, submit, ""), delivery))
    }

    /// After select all and Delete: `target` reads as empty within [`CLEAR_WAIT`]
    async fn native_field_emptied(&self, g: &mut Inner, target: ictl_ax::ObjectRef) -> crate::error::Result<Pasted> {
        let deadline = Instant::now() + CLEAR_WAIT;
        loop {
            let screen = self.ax_snapshot(g, AX_WAIT, false).await?;
            let seen = replacement_seen(&screen, target, "");
            if seen == Pasted::Typed || Instant::now() >= deadline {
                return Ok(seen);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn collapse_field_selection(&self, g: &mut Inner, target: ictl_ax::ObjectRef) -> crate::error::Result<()> {
        let screen = self.ax_snapshot(g, AX_WAIT, true).await?;
        if focused_text_field(&screen).and_then(|f| f.object) != Some(target)
            || self.snapshot_tree(g, &screen).await?.alert().is_some()
        {
            return Err(ictl_l10n::tr!("输入焦点已改变或被弹窗遮挡", "Focus changed or an alert is in front").into());
        }
        self.hid_do(g, |h| Box::pin(h.collapse_selection())).await
    }

    /// Answer the system paste prompt and verify the requested edit before restoring the clipboard.
    /// `before`: the screen read before pasting (its app, which SpringBoard's elements are put over when looking for
    /// the prompt alone: [`Self::paste_prompt`])
    async fn native_paste(
        &self,
        g: &mut Inner,
        text: &str,
        before: &ictl_device::ax::AxScreen,
        target: PasteTarget<'_>,
    ) -> crate::error::Result<(Pasted, bool)> {
        run_native_paste(text, before, target, &mut DaemonNativeTypeOps { daemon: self, g }).await
    }

    /// The paste prompt's "Allow Paste" ([`paste_allow`]) without reading the app pasted into, which may be stuck
    /// waiting for the answer (a web page). Another app in front (Safari: the prompt puts SpringBoard there) is read
    /// as the app with overlays enabled (zero extra RPCs when SpringBoard is front, heals a stale SpringBoard PID
    /// immediately if SpringBoard restarted); with the same app in front, SpringBoard's elements over it, put over
    /// `before`'s (Notes: the prompt is one of them).
    ///
    /// Uses [`Self::ax_frontmost_pid_typed`] (keeping the 1 s Safari-hang budget) so tunnel/write timeouts drop and
    /// rebuild the tunnel without restarting `axauditd`, while preserving [`super::ax::AxRetryErr`] for
    /// [`Self::unstick_ax_while_pasting`].
    async fn paste_prompt(
        &self,
        g: &mut Inner,
        before: &ictl_device::ax::AxScreen,
    ) -> Result<PastePromptCheck, super::ax::AxRetryErr> {
        run_paste_prompt(before, DaemonPastePromptOps { daemon: self, g }).await
    }

    /// remoteAXService stopped answering after a paste (Safari, iOS 27.2.1, the first paste after the phone sat idle
    /// for minutes: from Cmd-V on, not even the app in front is answered, so the prompt can't be found and the paste
    /// never goes in). axauditd is restarted once ([`Self::restart_stuck_ax`]) and only when `err` is
    /// `DeviceError::AxUnanswered` or `DeviceError::AxEmpty`, after which the prompt reads at once; its elements get
    /// new references, so the field is then known as the focused one (`renewed`). Whether it was restarted now
    pub(super) async fn unstick_ax_while_pasting(
        &self,
        g: &mut Inner,
        renewed: &mut bool,
        err: &super::ax::AxRetryErr,
    ) -> bool {
        let Some((kind, why)) = err.ax_stuck() else {
            return false;
        };
        tracing::debug!("reading the screen after pasting: {why}");
        if *renewed {
            return false;
        }
        let Some(device) = g.conn.device().cloned() else { return false };
        *renewed = Box::pin(self.restart_stuck_ax(g, &device, kind, &why)).await;
        *renewed
    }
}

/// Filters frontmost-app lookup errors during [`Daemon::paste_prompt`]: surfaces `AxUnanswered`/`AxEmpty`,
/// tunnel/write timeouts, and tunnel-open failures to the paste loop, while ignoring protocol errors (e.g. "no
/// frontmost app") and disconnects so polling continues as `Ok(None)`.
pub(super) fn frontmost_retry_to_paste_err(err: super::ax::AxRetryErr) -> Option<super::ax::AxRetryErr> {
    match err {
        super::ax::AxRetryErr::Op(DeviceError::AxUnanswered(_) | DeviceError::AxEmpty(_) | DeviceError::Timeout(_))
        | super::ax::AxRetryErr::Tunnel(_) => Some(err),
        super::ax::AxRetryErr::NotConnected => {
            tracing::debug!("paste prompt: the app in front: phone not connected");
            None
        }
        super::ax::AxRetryErr::Op(other) => {
            tracing::debug!("paste prompt: the app in front: {other}");
            None
        }
    }
}

pub(super) fn focused_text_field(screen: &ictl_device::ax::AxScreen) -> Option<&ictl_ax::Element> {
    let mut fields = screen.app.iter().filter(|e| {
        // Raw AX retains focus and exact text, including whitespace. The element tree has been normalized for display.
        e.focused && matches!(ictl_ax::node::kind(e), "TextField" | "TextView" | "SearchField" | "SecureTextField")
    });
    let f = fields.next()?;
    (fields.next().is_none() && f.enabled && f.visible && ictl_ax::node::kind(f) != "SecureTextField").then_some(f)
}

/// What a field holds: an empty field reads its placeholder as its value natively (Spotlight's empty field reads
/// «搜索»), so that counts as empty. A field holding exactly its placeholder's words reads as empty too: rare, and
/// replacing it with other text still works (only emptying it is then taken as done already)
fn shown_text(f: &ictl_ax::Element) -> &str {
    if !f.placeholder.is_empty() && f.value == f.placeholder { "" } else { &f.value }
}

pub(super) fn replacement_seen(screen: &ictl_device::ax::AxScreen, target: ictl_ax::ObjectRef, text: &str) -> Pasted {
    if focused_text_field(screen).is_some_and(|f| f.object == Some(target) && shown_text(f) == text) {
        Pasted::Typed
    } else {
        Pasted::Missing
    }
}

pub(super) trait PastePromptOps {
    fn frontmost_pid(&mut self) -> impl std::future::Future<Output = std::result::Result<i64, super::ax::AxRetryErr>>;
    fn snapshot_app_with_overlays(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<ictl_device::ax::AxScreen, super::ax::AxRetryErr>>;
    fn fetch_overlays(
        &mut self,
        app_pid: i64,
    ) -> impl std::future::Future<Output = Option<ictl_device::ax::AxOverlays>>;
    fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> impl std::future::Future<Output = Option<Tree>>;
}

struct DaemonPastePromptOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl PastePromptOps for DaemonPastePromptOps<'_> {
    async fn frontmost_pid(&mut self) -> std::result::Result<i64, super::ax::AxRetryErr> {
        self.daemon.ax_frontmost_pid_typed(self.g, Duration::from_secs(1), false).await
    }

    async fn snapshot_app_with_overlays(
        &mut self,
    ) -> std::result::Result<ictl_device::ax::AxScreen, super::ax::AxRetryErr> {
        self.daemon.ax_snapshot_typed(self.g, AX_WAIT, true, false).await
    }

    async fn fetch_overlays(&mut self, app_pid: i64) -> Option<ictl_device::ax::AxOverlays> {
        Some(self.g.session.tunnel.as_mut()?.ax_overlays_report(app_pid).await)
    }

    async fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> Option<Tree> {
        self.daemon.snapshot_tree(self.g, s).await.ok()
    }
}

pub(super) async fn run_paste_prompt<Ops: PastePromptOps>(
    before: &ictl_device::ax::AxScreen,
    mut ops: Ops,
) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
    let s = match ops.frontmost_pid().await {
        Ok(pid) if pid != before.app_pid => ops.snapshot_app_with_overlays().await?,
        Ok(_) => {
            let Some(overlays) = ops.fetch_overlays(before.app_pid).await else {
                return Ok(PastePromptCheck { allow: None, checked: false, overlays_complete: false });
            };
            let mut s = before.clone();
            s.apply_overlays(overlays);
            s
        }
        Err(err) => match frontmost_retry_to_paste_err(err) {
            Some(e) => return Err(e),
            None => return Ok(PastePromptCheck { allow: None, checked: false, overlays_complete: false }),
        },
    };
    let tree = ops.snapshot_tree(&s).await;
    let allow = tree.as_ref().and_then(paste_allow);
    let overlays_complete = tree.is_some() && overlays_readable_for_prompt(&s);
    Ok(PastePromptCheck { allow, checked: true, overlays_complete })
}

pub(super) trait NativePasteOps {
    fn restore_pasteboard(&mut self) -> impl std::future::Future<Output = ()>;
    fn send_paste(&mut self, text: &str) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn paste_prompt(
        &mut self,
        before: &ictl_device::ax::AxScreen,
    ) -> impl std::future::Future<Output = std::result::Result<PastePromptCheck, super::ax::AxRetryErr>>;
    fn snapshot_screen(
        &mut self,
        overlays: bool,
    ) -> impl std::future::Future<
        Output = crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), super::ax::AxRetryErr>>,
    >;
    fn unstick_ax(
        &mut self,
        renewed: &mut bool,
        err: &super::ax::AxRetryErr,
    ) -> impl std::future::Future<Output = bool>;
    fn tap_prompt(&mut self, x: f64, y: f64) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn now(&self) -> Instant;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
}

pub(super) trait NativeTypeOps: NativePasteOps {
    fn preflight_screen(
        &mut self,
    ) -> impl std::future::Future<Output = crate::error::Result<(ictl_device::ax::AxScreen, Tree)>>;
    fn press_return(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
}

struct DaemonNativeTypeOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl NativePasteOps for DaemonNativeTypeOps<'_> {
    async fn restore_pasteboard(&mut self) {
        self.daemon.restore_pasteboard(self.g, false).await;
    }

    async fn send_paste(&mut self, text: &str) -> crate::error::Result<()> {
        self.daemon.hid(self.g).await.map_err(|e| Error::action(Delivery::NotSent, FailureStage::Connect, e))?;
        let r = Box::pin(self.g.session.tunnel.as_mut().expect("hid() 刚建好隧道").paste_text(text)).await;
        self.g.session.hid.used = Some(Instant::now());
        let pending = match r {
            Ok(p) => p,
            Err(e @ (DeviceError::InvalidInput(_) | DeviceError::PasteNotSent(_))) => return Err(Error::preflight(e)),
            Err(e) => {
                self.daemon.drop_tunnel(self.g).await;
                return Err(Error::action(
                    Delivery::Unknown,
                    FailureStage::Send,
                    ictl_l10n::trf!("粘贴失败:{e}", "Paste failed: {e}"),
                ));
            }
        };
        self.g.dev.pending_paste = pending.map(|p| (Instant::now(), p));
        Ok(())
    }

    async fn paste_prompt(
        &mut self,
        before: &ictl_device::ax::AxScreen,
    ) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
        self.daemon.paste_prompt(self.g, before).await
    }

    async fn snapshot_screen(
        &mut self,
        overlays: bool,
    ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), super::ax::AxRetryErr>> {
        match self.daemon.ax_snapshot_typed(self.g, AX_WAIT, overlays, false).await {
            Ok(s) => {
                let tree = self.daemon.snapshot_tree(self.g, &s).await.map_err(Error::readback)?;
                Ok(Ok((s, tree)))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    async fn unstick_ax(&mut self, renewed: &mut bool, err: &super::ax::AxRetryErr) -> bool {
        self.daemon.unstick_ax_while_pasting(self.g, renewed, err).await
    }

    async fn tap_prompt(&mut self, x: f64, y: f64) -> crate::error::Result<()> {
        self.daemon.native_tap(self.g, x, y).await
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

impl NativeTypeOps for DaemonNativeTypeOps<'_> {
    async fn preflight_screen(&mut self) -> crate::error::Result<(ictl_device::ax::AxScreen, Tree)> {
        let before = self.daemon.ax_snapshot(self.g, AX_WAIT, false).await.map_err(Error::preflight)?;
        let tree = self.daemon.snapshot_tree(self.g, &before).await.map_err(Error::preflight)?;
        Ok((before, tree))
    }

    async fn press_return(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(async move { h.type_ascii("\n").await })).await
    }
}

async fn run_native_paste<Ops: NativePasteOps>(
    text: &str,
    before: &ictl_device::ax::AxScreen,
    target: PasteTarget<'_>,
    ops: &mut Ops,
) -> crate::error::Result<(Pasted, bool)> {
    // a paste through the WDA-down path may still wait to be put back
    ops.restore_pasteboard().await;
    ops.send_paste(text).await?;
    let result = async {
        let pasted = ops.now();
        let mut deadline = pasted + PASTE_WAIT;
        // when the paste prompt was last answered, and when it was first seen
        let mut answered: Option<Instant> = None;
        let mut seen: Option<Instant> = None;
        // axauditd was restarted meanwhile: the elements have new references, the field is the focused one
        let mut renewed = false;
        let typed = loop {
            let late = ops.now() >= deadline;
            // Check SpringBoard via lightweight `paste_prompt` on every iteration (even after `answered`):
            // an app pasting into a web page waits for the prompt and hangs full AX reads, and if a prompt
            // stayed up or reappeared after the first tap, catching it here avoids blocking `ax_snapshot_with`
            // AND lets `ax_snapshot_with` below skip the redundant overlay walk (`overlays: false`).
            let prompt_check = match ops.paste_prompt(before).await {
                Ok(p) => p,
                Err(err) => {
                    if !ops.unstick_ax(&mut renewed, &err).await && late {
                        return Err(Error::readback(err.into_read_error()));
                    }
                    ops.sleep(PASTE_POLL).await;
                    continue;
                }
            };
            let mut prompt = prompt_check.allow;
            let mut overlays_ok = prompt_check.overlays_complete;
            if prompt.is_none()
                && answered.is_none()
                && ops.now().saturating_duration_since(pasted) < PROMPT_GRACE
                && !late
            {
                ops.sleep(PASTE_POLL).await;
                continue;
            }
            let mut screen = None;
            if prompt.is_none() {
                match ops.snapshot_screen(!prompt_check.checked).await? {
                    Ok((s, tree)) => {
                        prompt = paste_allow(&tree);
                        if !prompt_check.checked || s.springboard_front {
                            overlays_ok = overlays_readable_for_prompt(&s);
                        }
                        screen = Some(s);
                    }
                    // `unstick_ax_while_pasting` restarts `axauditd` only for `AxUnanswered`/`AxEmpty`;
                    // protocol errors, disconnect, and tunnel timeouts keep polling until `deadline`.
                    Err(err) => {
                        let restarted = ops.unstick_ax(&mut renewed, &err).await;
                        let read_err = err.into_read_error();
                        tracing::debug!("reading the field after pasting: {read_err}");
                        if !restarted && late {
                            return Err(Error::readback(read_err));
                        }
                        ops.sleep(PASTE_POLL).await;
                        continue;
                    }
                }
            }
            if prompt.is_some() && !late {
                let first_seen = *seen.get_or_insert_with(|| ops.now());
                if let Some(left) = PROMPT_SHOWN.checked_sub(ops.now().saturating_duration_since(first_seen))
                    && !left.is_zero()
                {
                    ops.sleep(Duration::from_millis(150).min(left)).await;
                    continue;
                }
            }
            if let Some((x, y)) = prompt {
                tracing::debug!(
                    "paste prompt answered {:.2} s after pasting",
                    ops.now().saturating_duration_since(pasted).as_secs_f64()
                );
                ops.tap_prompt(x, y).await.map_err(|e| Error::action(Delivery::Sent, FailureStage::Send, e))?;
                let now = ops.now();
                answered = Some(now);
                // pushed back once at most: a prompt that comes back each time it is answered can't hold it forever
                let latest = pasted + PASTE_WAIT + PASTE_AFTER_ANSWER;
                deadline = deadline.max((now + PASTE_AFTER_ANSWER).min(latest));
                ops.sleep(Duration::from_millis(300)).await;
                if ops.now() >= deadline {
                    break Pasted::Missing;
                }
                continue;
            }
            let Some(screen) = screen else { continue };
            let focused = focused_text_field(&screen);
            let seen = match target {
                PasteTarget::Append(Some((_, old))) if renewed => paste_seen(focused.map(shown_text), old, text),
                PasteTarget::Append(Some((object, old))) => append_seen(focused, object, old, text),
                PasteTarget::Append(None) => Pasted::Unreadable,
                PasteTarget::Replace(_) if renewed => {
                    if focused.is_some_and(|f| shown_text(f) == text) {
                        Pasted::Typed
                    } else {
                        Pasted::Missing
                    }
                }
                PasteTarget::Replace(object) => replacement_seen(&screen, object, text),
            };
            let answered_for = answered.map(|t| ops.now().saturating_duration_since(t));
            if let Some(done) = paste_outcome(seen, answered_for, overlays_ok, ops.now() >= deadline) {
                break done;
            }
            ops.sleep(Duration::from_millis(250)).await;
        };
        Ok((typed, answered.is_some()))
    }
    .await;
    ops.restore_pasteboard().await;
    result
}

pub(super) async fn run_native_type<Ops: NativeTypeOps>(
    text: &str,
    submit: bool,
    field_verified: &mut Option<bool>,
    mut ops: Ops,
) -> crate::error::Result<String> {
    let n = text.chars().count();
    let (before, before_tree) = ops.preflight_screen().await?;
    if !keyboard_up(&before_tree) {
        return Err(Error::preflight(ictl_l10n::tr!(
            "屏幕上没有键盘(没有输入框获得焦点),什么都没输;先点一下输入框,截图确认键盘出来了再输入",
            "No keyboard on screen (no text field has focus), nothing typed; tap a text field first and check with a screenshot that the keyboard is up"
        )));
    }
    let old = focused_text_field(&before).and_then(|f| Some((f.object?, shown_text(f))));
    let mut note = String::new();
    if !text.is_empty() {
        let (typed, prompt) = run_native_paste(text, &before, PasteTarget::Append(old), &mut ops).await?;
        if prompt {
            note += ictl_l10n::tr!("(已替你点了「允许粘贴」)", " (“Allow Paste” was tapped for you)");
        }
        match typed {
            Pasted::Typed => *field_verified = Some(true),
            Pasted::Trimmed | Pasted::Unreadable => {
                note += ictl_l10n::tr!(
                    "(无法核对输入框内容，请查看屏幕确认)",
                    " (field contents could not be verified; inspect the screen)"
                )
            }
            // the same text, selected, replaced by the paste (a search field keeping the last search)
            Pasted::Unchanged => {
                note += ictl_l10n::tr!(
                    "(输入框里原来就是这段文字,粘贴后看不出变化,截图确认)",
                    " (the field already held this text, so the paste shows no change; check with a screenshot)"
                )
            }
            Pasted::OverlaysUnreadable => {
                return Err(Error::readback(ictl_l10n::trf!(
                    "粘贴了 {n} 个字符，但无法核对输入框内容且系统覆盖层未能读全（可能弹出了「允许粘贴」未被确认）{}；请查看屏幕确认",
                    "Pasted {n} characters, but neither the field nor system overlays could be read in full (an “Allow Paste” prompt may be waiting){}; inspect the screen",
                    if submit { ictl_l10n::tr!("，没有按回车", "; Return not pressed") } else { "" }
                )));
            }
            Pasted::Missing => {
                return Err(Error::readback(ictl_l10n::trf!(
                    "粘贴了 {n} 个字符,但 {} 秒内输入框里没有这段文字{};截图看看:输入框可能没有焦点,或 App 不接受粘贴",
                    "Pasted {n} characters, but the field didn't show the text within {} s{}; take a screenshot: the field may not have focus, or the app doesn't take pastes",
                    PASTE_WAIT.as_secs(),
                    if submit { ictl_l10n::tr!(",没有按回车", ", Return not pressed") } else { "" }
                )));
            }
        }
    }
    if submit {
        ops.press_return().await.map_err(|e| {
            if text.is_empty() {
                return e;
            }
            Error::action(
                Delivery::Sent,
                FailureStage::Send,
                ictl_l10n::trf!("文字已输入{note},按回车失败:{e}", "Text typed{note}, pressing Return failed: {e}"),
            )
        })?;
    }
    Ok(ictl_l10n::trf!(
        "已输入 {n} 个字符{note}{}",
        "Typed {n} characters{note}{}",
        if submit { ictl_l10n::tr!(",并按了回车", " and pressed Return") } else { "" }
    ))
}
