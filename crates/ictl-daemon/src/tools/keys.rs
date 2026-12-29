//! The hardware buttons: Home (WDA or HID, whichever works on the device) and locking the screen

use super::*;

impl Daemon {
    /// `watched`: someone watches the screen ([`ictl_protocol::WATCHED`]), so Home is pressed without first looking for
    /// an alert in the way; only when it didn't get to the home screen ([`press_home`]).
    /// Returns `(text, alert_reported, app_switch_unconfirmed)`.
    pub(crate) async fn press_button(
        &self,
        g: &mut Inner,
        button: &str,
        watched: bool,
    ) -> crate::error::Result<(String, bool, bool)> {
        let hid_button = Button::parse(button).ok_or_else(|| {
            Error::preflight(ictl_l10n::tr!(
                "button 只能是 home / volume_up / volume_down / lock",
                "button must be home / volume_up / volume_down / lock"
            ))
        })?;
        let wda_name = match hid_button {
            Button::Lock => return self.lock_screen(g).await.map(|t| (t, false, false)),
            Button::Home => "home",
            Button::VolumeUp => "volumeUp",
            Button::VolumeDown => "volumeDown",
        };
        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        let xctest_first = ways(g).home_via_xctest;
        let fallback = match self.route(g) {
            Route::Wda { client: w, then } => {
                let mut home_worked = None;
                let mut unconfirmed = false;
                let r = if hid_button == Button::Home {
                    match press_home(w, xctest_first, !watched).await {
                        Ok(Home::Alert { text, pressed }) => {
                            let text = blocking(&text);
                            return Ok((
                                match (pressed, watched) {
                                    (false, _) => ictl_l10n::trf!(
                                        "{text},按 Home 不会生效,没有按;{TAP_ALERT}",
                                        "{text}, pressing Home would have no effect, not pressed; {TAP_ALERT_EN}"
                                    ),
                                    // the person at the control page sees the alert, and taps it there
                                    (true, true) => ictl_l10n::trf!(
                                        "{text},按 Home 没有生效,先点弹窗上的按钮",
                                        "{text}, pressing Home had no effect; first tap a button on the alert"
                                    ),
                                    (true, false) => ictl_l10n::trf!(
                                        "{text},按 Home 没有生效,没有再按;{TAP_ALERT}",
                                        "{text}, pressing Home had no effect, not pressed again; {TAP_ALERT_EN}"
                                    ),
                                },
                                true,
                                true,
                            ));
                        }
                        Ok(Home::Pressed(text, worked)) => {
                            unconfirmed = worked.is_none();
                            home_worked = worked;
                            Ok(text)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    w.press_button(wda_name).await.map(|()| ictl_l10n::trf!("已按 {button}", "Pressed {button}"))
                };
                if let Some(via_xctest) = home_worked {
                    self.learn(g, |w| w.home_via_xctest = via_xctest).await;
                }
                match r {
                    Ok(text) => return Ok((text, false, unconfirmed)),
                    Err(WdaError::Unavailable(_)) if then.has_hid() => then,
                    Err(e) => return Err(e.into()),
                }
            }
            Route::Native => After::Native,
            Route::Hid => After::Hid,
            Route::Unavailable => After::None,
        };
        match fallback {
            After::Native if hid_button == Button::Home => return Box::pin(self.native_home(g, watched)).await,
            After::Native | After::Hid => {}
            After::None => return Err(Error::preflight(wda_down(&g.conn.state, g.conn.info.as_ref()))),
        }
        self.hid_do(g, |h| Box::pin(h.press(hid_button))).await?;
        Ok((ictl_l10n::trf!("已按 {button}", "Pressed {button}"), false, hid_button == Button::Home))
    }

    pub(super) async fn lock_screen(&self, g: &mut Inner) -> crate::error::Result<String> {
        let via_wda = ways(g).lock_via_wda;
        let way = match self.route(g) {
            Route::Wda { client: w, then } => {
                // 已经锁着就不按：熄屏时再按电源键会把屏幕点亮
                if matches!(w.locked().await, Ok(true)) {
                    return self.locked_now(g);
                }
                let mut failed = Vec::new();
                let mut worked = None;
                for way in lock_order(via_wda) {
                    let r = match way {
                        LockWay::PowerKey => lock_by_power_hid(w).await,
                        LockWay::Wda => lock_by_wda(w).await,
                    };
                    match r {
                        Ok(()) => {
                            worked = Some(way);
                            break;
                        }
                        Err(why) => failed.push(why.to_string()),
                    }
                }
                match worked {
                    Some(way) => Some(way),
                    // WDA 在、只是没锁上：没有 HID 后备时如实说两种办法各自怎么了，不能说成「WDA 不可用」
                    None if !then.has_hid() => return Err(lock_failed(&failed).into()),
                    None => None,
                }
            }
            Route::Native | Route::Hid => None,
            Route::Unavailable => return Err(Error::preflight(wda_down(&g.conn.state, g.conn.info.as_ref()))),
        };
        if let Some(way) = way {
            let wda = way == LockWay::Wda;
            if wda != via_wda {
                self.log.log(if wda {
                    ictl_l10n::log_tr!(
                        "这台设备上经 IOHID 短按电源键锁不了屏，之后锁屏先用 WDA 的",
                        "Pressing the power key via IOHID doesn't lock this device, WDA's lock goes first from now on"
                    )
                } else {
                    ictl_l10n::log_tr!(
                        "这台设备上 WDA 的锁屏不起作用，之后锁屏先经 IOHID 按电源键",
                        "WDA's lock doesn't work on this device, the power key via IOHID goes first from now on"
                    )
                });
            }
            self.learn(g, |w| w.lock_via_wda = wda).await;
            return self.locked_now(g);
        }
        run_hid_lock(&mut DaemonHidLockOps { daemon: self, g }, LOCK_WAIT, HID_LOCK_POLL).await?;
        self.locked_now(g)
    }

    /// Records how a button works on the current device, in `state.json` ([`crate::core::Persisted::button_ways`])
    async fn learn(&self, g: &mut Inner, f: impl FnOnce(&mut crate::core::ButtonWays)) {
        let Some(udid) = g.conn.device().map(|d| d.udid.clone()) else { return };
        if g.persisted.record_ways(&udid, f) {
            g.persisted.save_async(self.cfg.state_file()).await;
        }
    }

    pub(super) fn locked_now(&self, g: &mut Inner) -> crate::error::Result<String> {
        g.dev.last_lock = Some(Instant::now());
        g.cache.unlocked_at = None;
        g.cache.last_tap = None;
        g.bump_screen_gen();
        Ok(ictl_l10n::tr!("已锁屏", "Locked").into())
    }
}

/// What is known of the current device's buttons ([`crate::core::Persisted::ways_for`])
fn ways(g: &Inner) -> crate::core::ButtonWays {
    g.persisted.ways_for(g.conn.device().map(|d| d.udid.as_str()))
}

/// What [`press_home`] got to
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Home {
    /// What to answer, and whether it was the XCTest press that got to the home screen (`None`: neither did)
    Pressed(String, Option<bool>),
    /// An alert is in the way: its text, and whether Home was pressed (looked for before pressing: not). Nothing more is
    /// pressed
    Alert { text: String, pressed: bool },
}

/// 按 Home，等主屏真的到前台再说「已按」（紧接着查状态时前台不再是旧 App）。
/// 两种按法各有设备不认：XCTest 的 home 在 iPhone 12 mini / iOS 26.4.1 上不起作用却报成功；IOHID 的 AC Home
/// 在 iPhone 18 Pro Max / iOS 27.2.1 上基本不起作用（按住 0.05～0.5 秒都一样）。所以默认先 IOHID，
/// `xctest_first` 时先 XCTest；[`HOME_SETTLE`] 内没回到主屏（或这一下报错）再换另一种补一次。
/// 同时返回回到主屏的是不是 XCTest 那一下（都没回到为 `None`），调用方记下来，这台设备下次先用它。
/// 两种都没回到主屏时，再用第一种补按一次：App 刚到前台、转场动画没走完时 iPadOS 会把两下都忽略
/// （iPad mini 5 / iPadOS 26.6.1：启动 App 后马上按 Home，约三次有一次这样），转场完了再按就行。
///
/// Home 在系统弹窗（定位、通知权限等）挡着时不生效，WDA 却照样返回成功。弹窗属于 SpringBoard：挡着时前台一直报 SpringBoard，
/// 和在主屏上分不开，要单独查（`/alert/text`，没有弹窗也要等它：iPad mini 5 上中位 1.55 秒，占了按 Home 的大半）。
/// 所以先看一眼前台（`activeAppInfo`，约 0.15 秒）：是普通 App，就没有系统弹窗挡着，直接按；是 SpringBoard 或读不出，
/// `look_first` 时先查弹窗，有就不按。按了没回到主屏，再查一次（一个 App 自己的弹窗、刚弹出来的），有就不再按、交给调用方说明；
/// 没有照旧换另一种按法
pub(super) async fn press_home<T: ictl_wda::http::Transport>(
    w: &mut WdaClient<T>,
    xctest_first: bool,
    look_first: bool,
) -> Result<Home, WdaError> {
    let mut alert_checked = false;
    // not looking first (someone watches the screen), the foreground isn't needed either
    if look_first {
        // WDA gone: nothing to press it with (the caller goes on to HID where there is one)
        let before = match w.active_app().await {
            Ok(app) => app,
            Err(e @ WdaError::Unavailable(_)) => return Err(e),
            Err(_) => String::new(),
        };
        if before.is_empty() || before == SPRINGBOARD {
            alert_checked = true;
            if let Ok(Some(text)) = w.alert_text().await {
                return Ok(Home::Alert { text, pressed: false });
            }
        }
    }
    let mut app = String::new();
    let order = if xctest_first { [false, true, false] } else { [true, false, true] };
    for (i, via_hid) in order.into_iter().enumerate() {
        let last = i == order.len() - 1;
        let sent = if via_hid { w.press_home_hid().await } else { w.press_button("home").await };
        let (way, other) = if via_hid { ("IOHID", "XCTest") } else { ("XCTest", "IOHID") };
        match sent {
            Ok(()) => {}
            Err(e @ WdaError::Unavailable(_)) => return Err(e),
            Err(e) if !last => {
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "经 {way} 按 Home 报错,改用 {other}：{e}",
                        "Pressing Home via {way} failed, using {other}: {e}"
                    )
                );
                continue;
            }
            Err(e) => return Err(e),
        }
        let deadline = Instant::now() + HOME_SETTLE;
        loop {
            app = w.active_app().await.unwrap_or_default();
            if app == SPRINGBOARD {
                return Ok(Home::Pressed(ictl_l10n::tr!("已按 home", "Pressed home").into(), Some(!via_hid)));
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        // a press didn't get there: an alert in the way is the likely reason, and pressing on is no use. Once only
        if !alert_checked {
            alert_checked = true;
            if let Ok(Some(text)) = w.alert_text().await {
                return Ok(Home::Alert { text, pressed: true });
            }
        }
        if !last {
            tracing::info!(
                "{}",
                ictl_l10n::log_trf!(
                    "经 {way} 按 Home 后前台还是 {app},改用 {other} 再按一次",
                    "After pressing Home via {way} the foreground is still {app}, pressing again via {other}"
                )
            );
        }
    }
    Ok(Home::Pressed(
        ictl_l10n::trf!(
            "已按 home,但前台还是 {app},先截图看看",
            "Pressed home, but the foreground is still {app}; take a screenshot"
        ),
        None,
    ))
}

/// 经 WDA 锁屏的两种办法
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LockWay {
    PowerKey,
    Wda,
}

/// 先试哪种：默认先经 IOHID 短按电源键（iPhone 18 Pro Max 上 `/wda/lock` 按住 0.5 秒不认，很慢），
/// 这台设备上记过 `lock_via_wda` 就先用 WDA 的（见 [`crate::core::ButtonWays::lock_via_wda`]）。
/// 先试的那种不灵，另一种照样会试，所以记错了（比如系统升级后）也只是慢一次
pub(super) fn lock_order(via_wda: bool) -> [LockWay; 2] {
    if via_wda { [LockWay::Wda, LockWay::PowerKey] } else { [LockWay::PowerKey, LockWay::Wda] }
}

/// WDA 的 `/wda/lock`。偶尔等 5 秒报 500（手机其实已锁）：报错时看 WDA 报的锁屏状态，确认锁了就不退到 HID
/// （HID 会开屏幕媒体流）。没锁上时返回原因
pub(super) async fn lock_by_wda(w: &mut WdaClient<DeviceTransport>) -> crate::error::Result<()> {
    match w.lock().await {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::info!("{}", ictl_l10n::log_trf!("WDA 锁屏报错：{e}", "WDA lock returned an error: {e}"));
            if w.wda_reports_locked().await.unwrap_or(false) {
                return Ok(());
            }
            Err(ictl_l10n::trf!("WDA 的锁屏报错：{e}", "WDA's lock returned an error: {e}").into())
        }
    }
}

/// 经 IOHID 按电源键锁屏，等 WDA 报锁屏，最多 [`LOCK_WAIT`]。没锁上时返回原因。
/// WDA 的 `/wda/lock` 在 iOS 27 以下用 XCTest 的 `pressLockButton`，iPhone 12 mini（iOS 26.4.1）上锁不了屏
pub(super) async fn lock_by_power_hid(w: &mut WdaClient<DeviceTransport>) -> crate::error::Result<()> {
    if let Err(e) = w.press_power_hid().await {
        tracing::info!(
            "{}",
            ictl_l10n::log_trf!("经 IOHID 按电源键报错：{e}", "Pressing the power key via IOHID failed: {e}")
        );
        return Err(
            ictl_l10n::trf!("经 IOHID 按电源键报错：{e}", "pressing the power key via IOHID failed: {e}").into()
        );
    }
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        if w.wda_reports_locked().await.unwrap_or(false) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let secs = LOCK_WAIT.as_secs();
            tracing::info!(
                "{}",
                ictl_l10n::log_trf!(
                    "经 IOHID 按电源键后 {secs} 秒还没锁屏",
                    "Still not locked {secs} s after pressing the power key via IOHID"
                )
            );
            return Err(ictl_l10n::trf!(
                "经 IOHID 按电源键后 {secs} 秒还没锁屏",
                "still not locked {secs} s after pressing the power key via IOHID"
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 经 WDA 的两种办法都没锁上、又没有 HID 后备（iOS 27 以下）时的报错：各自的原因，不说成 WDA 不可用
pub(super) fn lock_failed(failed: &[String]) -> String {
    ictl_l10n::trf!(
        "没锁上屏：{}。这台手机 iOS 低于 27，没有别的锁屏办法；先截图看看屏幕现在的样子",
        "Couldn't lock the screen: {}. This phone runs iOS below 27, so there is no other way to lock it; take a screenshot to see the screen as it is now",
        failed.join(ictl_l10n::tr!("；", "; "))
    )
}

/// Poll interval while verifying lockdown's `PasswordProtected` after pressing Lock via HID.
const HID_LOCK_POLL: Duration = Duration::from_millis(200);

/// Injectable operations for [`run_hid_lock`] so the HID lock-and-verify path is unit-testable directly.
trait HidLockOps {
    fn now(&self) -> Instant;
    fn is_locked(&mut self) -> impl std::future::Future<Output = crate::error::Result<bool>>;
    fn press_lock(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
}

struct DaemonHidLockOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl HidLockOps for DaemonHidLockOps<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    async fn is_locked(&mut self) -> crate::error::Result<bool> {
        self.daemon.native_locked(self.g).await
    }

    async fn press_lock(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(h.press(Button::Lock))).await
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// Locks via CoreDevice HID and verifies lockdown's `PasswordProtected` up to `wait`.
///
/// Checks lock state before pressing (so an already-dark screen is never woken), presses Lock once,
/// and polls `is_locked` until confirmed or `wait` expires. Never blindly presses Lock a second time:
/// on a phone with no passcode or a delayed passcode timeout, `PasswordProtected` stays `false` even
/// when the screen actually turned off, and a second press would wake it back up.
async fn run_hid_lock<Ops: HidLockOps>(ops: &mut Ops, wait: Duration, poll: Duration) -> crate::error::Result<()> {
    // 已经锁着就不按：熄屏时再按电源键会把屏幕点亮
    if ops.is_locked().await.unwrap_or(false) {
        return Ok(());
    }
    ops.press_lock().await?;
    let deadline = ops.now() + wait;
    loop {
        let last_err = match ops.is_locked().await {
            Ok(true) => return Ok(()),
            Ok(false) => None,
            Err(e) => {
                tracing::debug!("checking lock state after HID power key failed: {e}");
                Some(e)
            }
        };
        let now = ops.now();
        if now >= deadline {
            if let Some(e) = last_err {
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "经 HID 按电源键后无法确认是否已锁屏：{e}",
                        "Pressed the power key via HID, but couldn't verify whether the phone locked: {e}"
                    )
                );
                return Err(ictl_l10n::trf!(
                    "经 HID 按电源键后无法确认是否已锁屏：{e}",
                    "Pressed the power key via HID, but couldn't verify whether the phone locked: {e}"
                )
                .into());
            }
            let secs = wait.as_secs();
            tracing::info!(
                "{}",
                ictl_l10n::log_trf!(
                    "经 HID 按电源键后 {secs} 秒还没确认锁屏",
                    "Still not confirmed locked {secs} s after pressing the power key via HID"
                )
            );
            return Err(ictl_l10n::trf!(
                "经 HID 按电源键后 {secs} 秒还没确认锁屏（若手机未设锁屏密码或启用了延迟锁定，系统不会报锁屏状态；先截图看看屏幕现在的样子）",
                "Still not confirmed locked {secs} s after pressing the power key via HID (if this phone has no passcode or a delayed passcode timeout, iOS won't report it as locked; take a screenshot to see the screen as it is now)"
            )
            .into());
        }
        ops.sleep(poll.min(deadline - now)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const CLOCK: &str = "com.apple.mobiletimer";

    /// A phone behind WDA. A system alert belongs to SpringBoard: while one is up the foreground reads SpringBoard and
    /// Home does nothing. An app's own alert leaves its app in front
    struct Phone(Mutex<State>);

    struct State {
        front: &'static str,
        system_alert: Option<&'static str>,
        app_alert: Option<&'static str>,
        /// Home gets to the home screen (without an alert in the way)
        home_works: bool,
        /// WDA doesn't answer at all
        gone: bool,
        /// requests as `METHOD path`, without the session
        seen: Vec<String>,
    }

    impl Phone {
        fn new(front: &'static str) -> Self {
            Self(Mutex::new(State {
                front,
                system_alert: None,
                app_alert: None,
                home_works: true,
                gone: false,
                seen: vec![],
            }))
        }

        fn with(self, f: impl FnOnce(&mut State)) -> Self {
            f(&mut self.0.lock().unwrap());
            self
        }

        fn seen(&self) -> Vec<String> {
            self.0.lock().unwrap().seen.clone()
        }
    }

    impl ictl_wda::http::Transport for &Phone {
        async fn send(
            &self,
            method: &str,
            path: &str,
            _: Option<Vec<u8>>,
            _: Duration,
        ) -> std::io::Result<(u16, Vec<u8>)> {
            let mut p = self.0.lock().unwrap();
            let path = path.strip_prefix("/session/S").unwrap_or(path).to_owned();
            p.seen.push(format!("{method} {path}"));
            if p.gone {
                return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"));
            }
            let value = |v: serde_json::Value| Ok((200, serde_json::json!({ "value": v }).to_string().into_bytes()));
            match (method, path.as_str()) {
                ("POST", "/session") => Ok((200, br#"{"sessionId":"S"}"#.to_vec())),
                ("GET", "/wda/activeAppInfo") => {
                    let front = if p.system_alert.is_some() { SPRINGBOARD } else { p.front };
                    value(serde_json::json!({ "bundleId": front }))
                }
                // under a system alert Home does nothing, and WDA says it went fine
                ("POST", "/wda/pressButton" | "/wda/performIoHidEvent") => {
                    if p.system_alert.is_none() && p.home_works {
                        p.front = SPRINGBOARD;
                    }
                    value(serde_json::Value::Null)
                }
                ("GET", "/alert/text") => match p.system_alert.or(p.app_alert) {
                    Some(text) => value(text.into()),
                    None => Ok((
                        404,
                        br#"{"value":{"error":"no such alert","message":"An attempt was made to operate on a modal dialog when one was not open"}}"#.to_vec(),
                    )),
                },
                _ => Ok((404, br#"{"value":{"error":"unknown command","message":"no route"}}"#.to_vec())),
            }
        }
    }

    fn presses(seen: &[String]) -> usize {
        seen.iter().filter(|s| s.contains("pressButton") || s.contains("performIoHidEvent")).count()
    }

    fn alert_lookups(seen: &[String]) -> usize {
        seen.iter().filter(|s| s.contains("/alert/text")).count()
    }

    /// An app in front: no system alert can be in the way, so Home is pressed without `/alert/text` first (1.55 s
    /// median on an iPad mini 5)
    #[tokio::test]
    async fn from_an_app_home_is_pressed_without_looking_for_an_alert_first() {
        let phone = Phone::new(CLOCK);
        let mut w = WdaClient::new(&phone);
        let got = press_home(&mut w, false, true).await.unwrap();
        assert!(matches!(got, Home::Pressed(_, Some(false))), "{got:?}");
        let seen = phone.seen();
        assert_eq!((presses(&seen), alert_lookups(&seen)), (1, 0), "{seen:?}");
    }

    /// A system alert over an app: the foreground reads SpringBoard, as on the home screen, so the alert is looked for
    /// first and Home isn't pressed (pressed, it would look as if it got to the home screen)
    #[tokio::test]
    async fn under_a_system_alert_the_foreground_reads_springboard_and_home_is_not_pressed() {
        let phone = Phone::new(CLOCK).with(|p| p.system_alert = Some("“时钟”想给你发送通知"));
        let mut w = WdaClient::new(&phone);
        let got = press_home(&mut w, false, true).await.unwrap();
        assert_eq!(got, Home::Alert { text: "“时钟”想给你发送通知".into(), pressed: false });
        assert_eq!(presses(&phone.seen()), 0);
    }

    /// On the home screen, nothing in the way: looked for first (it can't be told from an alert), then pressed
    #[tokio::test]
    async fn on_the_home_screen_the_alert_is_still_looked_for_first() {
        let phone = Phone::new(SPRINGBOARD);
        let mut w = WdaClient::new(&phone);
        let got = press_home(&mut w, false, true).await.unwrap();
        assert!(matches!(got, Home::Pressed(_, Some(false))), "{got:?}");
        let seen = phone.seen();
        assert_eq!((presses(&seen), alert_lookups(&seen)), (1, 1), "{seen:?}");
    }

    /// Watched (the control page): not looked for first, as before (#102)
    #[tokio::test]
    async fn watched_home_is_not_looked_first_even_on_the_home_screen() {
        let phone = Phone::new(SPRINGBOARD);
        let mut w = WdaClient::new(&phone);
        press_home(&mut w, false, false).await.unwrap();
        let seen = phone.seen();
        assert_eq!(alert_lookups(&seen), 0);
        // nor the foreground before pressing: the first request is the press
        let first = seen.iter().find(|s| *s != "POST /session").unwrap();
        assert!(first.contains("performIoHidEvent") || first.contains("pressButton"), "{seen:?}");
    }

    /// WDA gone: given up at once as unavailable (the caller goes on to HID), not pressed nor looked for
    #[tokio::test]
    async fn without_wda_home_gives_up_at_once() {
        let phone = Phone::new(CLOCK).with(|p| p.gone = true);
        let mut w = WdaClient::new(&phone);
        let got = press_home(&mut w, false, true).await;
        assert!(matches!(got, Err(WdaError::Unavailable(_))), "{got:?}");
        // the foreground was the only thing asked: no alert looked for, nothing pressed
        assert_eq!(phone.seen(), ["GET /wda/activeAppInfo"]);
    }

    /// A press that didn't get to the home screen with an alert up (an app's own, one that just came up): looked for
    /// once, reported, nothing more pressed
    #[tokio::test]
    async fn an_alert_is_looked_for_once_a_press_misses_and_nothing_more_is_pressed() {
        let phone = Phone::new(CLOCK).with(|p| {
            p.app_alert = Some("要删除这个闹钟吗？");
            p.home_works = false;
        });
        let mut w = WdaClient::new(&phone);
        let got = press_home(&mut w, true, true).await.unwrap();
        assert_eq!(got, Home::Alert { text: "要删除这个闹钟吗？".into(), pressed: true });
        let seen = phone.seen();
        assert_eq!((presses(&seen), alert_lookups(&seen)), (1, 1), "{seen:?}");
    }

    struct FakeHidLockOps {
        now: Instant,
        checks: std::collections::VecDeque<crate::error::Result<bool>>,
        default_locked: bool,
        press_err: Option<&'static str>,
        press_calls: usize,
        check_calls: usize,
        sleeps: Vec<Duration>,
    }

    impl FakeHidLockOps {
        fn new(checks: impl IntoIterator<Item = crate::error::Result<bool>>) -> Self {
            Self {
                now: Instant::now(),
                checks: checks.into_iter().collect(),
                default_locked: false,
                press_err: None,
                press_calls: 0,
                check_calls: 0,
                sleeps: Vec::new(),
            }
        }
    }

    impl HidLockOps for FakeHidLockOps {
        fn now(&self) -> Instant {
            self.now
        }

        async fn is_locked(&mut self) -> crate::error::Result<bool> {
            self.check_calls += 1;
            self.checks.pop_front().unwrap_or(Ok(self.default_locked))
        }

        async fn press_lock(&mut self) -> crate::error::Result<()> {
            self.press_calls += 1;
            if let Some(msg) = self.press_err {
                return Err(msg.into());
            }
            Ok(())
        }

        async fn sleep(&mut self, dur: Duration) {
            assert!(!dur.is_zero(), "run_hid_lock must not spin on zero sleep");
            assert!(self.sleeps.len() < 20, "run_hid_lock exceeded expected sleep count");
            self.sleeps.push(dur);
            self.now += dur;
        }
    }

    #[tokio::test]
    async fn hid_lock_skips_press_when_already_locked() {
        let mut ops = FakeHidLockOps::new([Ok(true)]);
        run_hid_lock(&mut ops, Duration::from_secs(3), Duration::from_millis(200)).await.unwrap();
        assert_eq!(ops.press_calls, 0);
        assert_eq!(ops.check_calls, 1);
        assert!(ops.sleeps.is_empty());
    }

    #[tokio::test]
    async fn hid_lock_confirms_immediately_and_after_polling_with_transient_errors() {
        // Immediate lock confirmation right after press -> 0 sleeps
        let mut ops = FakeHidLockOps::new([Ok(false), Ok(true)]);
        run_hid_lock(&mut ops, Duration::from_secs(3), Duration::from_millis(200)).await.unwrap();
        assert_eq!(ops.press_calls, 1);
        assert_eq!(ops.check_calls, 2);
        assert!(ops.sleeps.is_empty());

        // Pre-check error still proceeds; post-press false -> Err -> false -> true succeeds within budget
        let mut ops = FakeHidLockOps::new([
            Err("precheck transient".into()),
            Ok(false),
            Err("poll transient".into()),
            Ok(false),
            Ok(true),
        ]);
        run_hid_lock(&mut ops, Duration::from_secs(3), Duration::from_millis(200)).await.unwrap();
        assert_eq!(ops.press_calls, 1);
        assert_eq!(ops.check_calls, 5);
        assert_eq!(ops.sleeps, vec![Duration::from_millis(200); 3]);
    }

    #[tokio::test]
    async fn hid_lock_timeout_errors_without_second_press_and_caps_final_sleep() {
        // Transient Err followed by explicit false must clear last_err and produce the unlocked-timeout message.
        let mut ops = FakeHidLockOps::new([Ok(false), Err("transient".into()), Ok(false), Ok(false), Ok(false)]);
        let err = run_hid_lock(&mut ops, Duration::from_millis(500), Duration::from_millis(200)).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("还没确认锁屏") || msg.contains("Still not confirmed locked"),
            "unexpected timeout error: {msg}"
        );
        assert!(!msg.contains("transient"), "stale error must be cleared by later Ok(false): {msg}");
        assert_eq!(ops.press_calls, 1, "must never blindly press Lock twice");
        assert_eq!(
            ops.sleeps,
            vec![Duration::from_millis(200), Duration::from_millis(200), Duration::from_millis(100)]
        );
    }

    #[tokio::test]
    async fn hid_lock_persistent_check_error_reports_verification_failure() {
        let mut ops = FakeHidLockOps::new([
            Ok(false),
            Err("lockdown disconnected".into()),
            Err("lockdown disconnected".into()),
            Err("lockdown disconnected".into()),
        ]);
        let err = run_hid_lock(&mut ops, Duration::from_millis(400), Duration::from_millis(200)).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("lockdown disconnected"), "expected verification error cause, got: {msg}");
        assert_eq!(ops.press_calls, 1);
        assert_eq!(ops.sleeps, vec![Duration::from_millis(200), Duration::from_millis(200)]);
    }

    #[tokio::test]
    async fn hid_lock_propagates_press_error_without_polling() {
        let mut ops = FakeHidLockOps::new([Ok(false)]);
        ops.press_err = Some("hid stream failed");
        let err = run_hid_lock(&mut ops, Duration::from_secs(3), Duration::from_millis(200)).await.unwrap_err();
        assert!(err.to_string().contains("hid stream failed"));
        assert_eq!(ops.press_calls, 1);
        assert_eq!(ops.check_calls, 1, "must not poll is_locked after press_lock fails");
        assert!(ops.sleeps.is_empty());
    }
}
