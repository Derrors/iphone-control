//! 各工具请求的实现：优先 WDA，WDA 连不上时坐标类操作退到 HID。调用方持有设备锁。

pub(crate) mod feed_settle;
mod input;
mod keys;
mod launch;
mod native;
mod observe;
mod scroll;

pub(crate) use input::{Stroke, TapResult, TapSensitive, TapTarget};

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use ictl_device::{
    AppInfo, Button, ClipboardRestore, DeviceError, HidSession, Rotation, ScreenSize, Tunnel, apps, hid::ascii_to_usage,
};
use ictl_imaging::{self as imaging, fmt_g};
use ictl_ui::{self as elements, TapPoint, Tree};
use ictl_unlock::UnlockError;
use ictl_wda::client::SPRINGBOARD;
use ictl_wda::http::DeviceTransport;
use ictl_wda::{Launch, WdaClient, WdaError};

use crate::core::{After, Daemon, Inner, LastRead, Route, hid_supported, wda_down, wda_unavailable};
use crate::error::Error;
use crate::notify::Event;
use crate::protocol::{Delivery, FailureStage};
use crate::protocol::{ElementData, StatusData};
use crate::protocol::{Response, TouchPhase};
use observe::*;
pub(crate) use observe::{Repeats, Seen};

/// 锁屏后至少等这么久再自动解锁：锁屏过渡没走完就唤醒，WDA 第一下上滑卡约 16 秒后报 `point.x != INFINITY`
pub(crate) const LOCK_SETTLE: Duration = Duration::from_secs(3);
/// Short TTL for recently confirmed unlocked state (cleared immediately on lock, reconnect, or check error)
const UNLOCK_CACHE_TTL: Duration = Duration::from_millis(1500);
/// 元素少于这么多个就按画面判断是否稳定（游戏只有几个状态栏元素；普通 App 页面通常几十个）
const VISUAL_SETTLE_BELOW: usize = 12;
/// 两帧缩略图平均逐像素差低于这个值算静止（0～255）。游戏背景的轻微摆动约 1～2，消除动画几十
const VISUAL_STILL: f64 = 3.0;
/// 整体静止时，某一小块的平均差超过这个值算「还有一小块在动」（加载圈、小动画）。完全没动的两帧差是 0。
/// 只在画面大部分是空白时才提醒（[`imaging::mostly_blank`]），游戏、地图的待机动画不算
const LOCAL_MOTION: f64 = 4.0;
/// 等界面稳定时，前后两次元素位置差不超过这么多点就算没动（惯性滚动的尾巴）
const STILL_TOLERANCE: i64 = 3;
/// 滑动后最多等这么久让列表停下（快速滑动的惯性滚动约 2 秒）
const SCROLL_SETTLE: Duration = Duration::from_millis(2500);
/// 滑动时读到的树这么久之内还能当 settle 比较的起点
const SWIPED_TREE_FRESH: Duration = Duration::from_secs(1);
/// WDA 不可用时 status 里说明哪些功能用不了
const NEEDS_WDA: &str =
    "读界面元素、按名字点击、启动 App 要等 WDA 恢复；输入中文改经剪贴板粘贴，要点手机弹出的「允许粘贴」";
const NEEDS_WDA_EN: &str = "reading elements, tapping by text and launching apps wait until WDA is back; non-ASCII text is pasted through the pasteboard instead, which needs a tap on the phone's “Allow Paste” prompt";
/// HID 粘贴后过这么久还原剪贴板：留时间给调用方截图、点「允许粘贴」（Poki 等 45 秒）
pub(crate) const PASTE_RESTORE_AFTER: Duration = Duration::from_secs(45);
/// 按 Home 后最多等这么久，确认主屏到了前台（iPhone 12 mini 上 IOHID 的 Home 约 1.3～1.5 秒）
const HOME_SETTLE: Duration = Duration::from_secs(2);
/// 按电源键后最多等这么久，等 WDA 报锁屏（iPhone 12 mini 实测约 1 秒）
const LOCK_WAIT: Duration = Duration::from_secs(3);

/// Unconfirmed fingerprint identifying the exact sensitive action and target resolved before releasing the device lock
/// (prevents TOCTOU drift between approval and execution). Bound into [`ictl_tasks::ApprovedSensitive`] after human
/// approval and verified via `ApprovedSensitive::verify` before [`ictl_tasks::SensitivePermit`] is minted (`A6-a`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SensitiveFingerprint {
    pub fingerprint: String,
}

/// A confirmation request produced right before executing a sensitive action inside an AI task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SensitiveAsk {
    pub action: String,
    pub detail: String,
    pub fingerprint: SensitiveFingerprint,
}

/// Maximum age for a cached element tree (`g.cache.elements`) to be trusted by the sensitive-action guard.
/// `g.cache.read` is intentionally NEVER trusted for security gating.
pub(crate) const SENSITIVE_CACHE_MAX_AGE: Duration = Duration::from_secs(5);

pub(crate) fn classify_ui_element(e: &elements::Element) -> Option<ictl_tasks::SensitiveMatch> {
    let kind = Some(e.kind.as_str());
    ictl_tasks::classify_sensitive_text(kind, &e.label)
        .or_else(|| ictl_tasks::classify_sensitive_text(kind, &e.name))
        .or_else(|| ictl_tasks::classify_sensitive_text(kind, &e.value))
}

/// Classifies the interactive element hit at `(x, y)` on `tree`.
/// If the topmost hit is a keyboard key or editable text input, ONLY that element is classified (so `"Delete"` never
/// triggers and underlying buttons are not falsely blamed). Otherwise, walks outward through non-occluded enclosing
/// elements so inner labels like `StaticText "¥99"` still catch an enclosing `Button "极速支付"`.
pub(crate) fn classify_point_on_tree(tree: &Tree, x: f64, y: f64) -> Option<ictl_tasks::SensitiveMatch> {
    let hits = elements::elements_at(tree, x, y);
    let first = *hits.first()?;
    if ictl_tasks::is_keyboard_or_input_kind(Some(&first.kind)) {
        return classify_ui_element(first);
    }
    hits.into_iter().find_map(classify_ui_element)
}

pub(crate) fn build_sensitive_ask(
    matched: &ictl_tasks::SensitiveMatch,
    gesture_desc: &str,
    fingerprint: String,
) -> SensitiveAsk {
    let (action, detail) = matched.prompt(gesture_desc);
    SensitiveAsk { action, detail, fingerprint: SensitiveFingerprint { fingerprint } }
}

pub(crate) fn unverified_sensitive_ask(gesture_desc: &str, reason: &str) -> SensitiveAsk {
    let action = ictl_l10n::trf!("无法确认敏感操作：{gesture_desc}", "Cannot verify sensitive target: {gesture_desc}");
    let detail = ictl_l10n::trf!(
        "未能读取当前界面以确认是否命中高风险按钮（{reason}）；需要你确认后再执行",
        "Could not read the current screen to check for high-risk buttons ({reason}); confirm before continuing"
    );
    SensitiveAsk {
        action,
        detail,
        fingerprint: SensitiveFingerprint { fingerprint: format!("unverified:{gesture_desc}") },
    }
}

pub(crate) fn tap_element_sensitive_ask(
    tree: &Tree,
    e: &elements::Element,
    x: f64,
    y: f64,
    target_desc: &str,
    scope: Option<&elements::MatchedScope>,
) -> Option<SensitiveAsk> {
    let matched = classify_ui_element(e).or_else(|| {
        if ictl_tasks::is_keyboard_or_input_kind(Some(&e.kind)) { None } else { classify_point_on_tree(tree, x, y) }
    })?;
    let mut gesture = ictl_l10n::trf!("按名称点击「{target_desc}」", "tapping \"{target_desc}\"");
    if let Some(scope) = scope {
        let title = &scope.description;
        gesture.push_str(&ictl_l10n::trf!("（匹配到「{title}」）", " (matched scope “{title}”)"));
    }
    // Keep the full scope identity private. The prompt only needs the matched row or dialog title.
    let fp = format!(
        "tap_el:{:?}",
        (
            matched.kind,
            &matched.matched,
            &e.kind,
            &e.label,
            &e.name,
            &e.value,
            e.center,
            e.size,
            (x, y),
            scope.map(|s| &s.identity),
        )
    );
    Some(build_sensitive_ask(&matched, &gesture, fp))
}

/// Converts a protocol [`crate::protocol::ElementSelector`] + `text` into an [`elements::Selector`]
pub(crate) fn ui_selector<'a>(text: &'a str, sel: &'a crate::protocol::ElementSelector) -> elements::Selector<'a> {
    let mode = match sel.mode {
        crate::protocol::MatchMode::Auto => elements::MatchMode::Auto,
        crate::protocol::MatchMode::Exact => elements::MatchMode::Exact,
        crate::protocol::MatchMode::Contains => elements::MatchMode::Contains,
    };
    elements::Selector {
        text,
        kind: sel.kind.as_deref(),
        id: sel.id.as_deref(),
        mode,
        within: sel.within.as_deref(),
        within_kind: sel.within_kind.as_deref(),
    }
}

/// Human-readable description of a selector target; matches plain `text` verbatim when no extra filters are set
pub(super) fn describe_selector(text: &str, sel: &crate::protocol::ElementSelector) -> String {
    if sel.is_empty() {
        return text.to_owned();
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(format!("\"{text}\""));
    }
    if let Some(kind) = sel.kind.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("kind={kind}"));
    }
    if let Some(id) = sel.id.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("id=\"{id}\""));
    }
    match sel.mode {
        crate::protocol::MatchMode::Auto => {}
        crate::protocol::MatchMode::Exact => parts.push("match=exact".to_owned()),
        crate::protocol::MatchMode::Contains => parts.push("match=contains".to_owned()),
    }
    if let Some(within) = sel.within.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("within=\"{within}\""));
    }
    if let Some(within_kind) = sel.within_kind.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("within_kind={within_kind}"));
    }
    parts.join(", ")
}

impl Daemon {
    /// 配置了密码就在锁屏时自动解锁；没配置而手机锁着则报错（与 toolkit 一致）
    pub(crate) async fn ensure_unlocked(&self, g: &mut Inner) -> crate::error::Result<()> {
        if unlock_cache_fresh(g.cache.unlocked_at, g.dev.last_lock, Instant::now()) {
            return Ok(());
        }
        let cfg = self.unlock_cfg(g.conn.device().map(|d| d.udid.as_str()));
        let t0 = Instant::now();
        if let Some(left) = g.dev.last_lock.and_then(|t| LOCK_SETTLE.checked_sub(t.elapsed())) {
            tokio::time::sleep(left).await;
        }
        let device = g.conn.device().cloned();
        let r = match self.route(g) {
            Route::Wda { client: wda, .. } => {
                let mut screen = WdaLockScreen::new(wda, async || query_passcode_locked(device.as_ref()).await);
                ictl_unlock::ensure_unlocked(&mut screen, &cfg).await
            }
            Route::Native => Box::pin(self.native_unlock(g, &cfg)).await,
            // nothing reads the lock screen without WDA: the action says what it can't do
            Route::Hid | Route::Unavailable => return Ok(()),
        };
        match r {
            Ok(ictl_unlock::Outcome::Unlocked) => {
                let took = t0.elapsed();
                // the answer says so (`dispatch`), and the event log: the action took seconds longer than usual
                g.dev.unlocked = Some(took);
                g.cache.unlocked_at = Some(Instant::now());
                g.cache.elements = None;
                g.cache.screenshot = None;
                g.cache.last_tap = None;
                g.cache.sparse_pid = None;
                self.log.log(&ictl_l10n::log_trf!(
                    "已自动解锁(用时 {:.1} 秒)",
                    "Unlocked automatically ({:.1} s)",
                    took.as_secs_f64()
                ));
                Ok(())
            }
            Ok(ictl_unlock::Outcome::NotLocked) => {
                g.cache.unlocked_at = Some(Instant::now());
                Ok(())
            }
            Err(e @ (UnlockError::WrongPasscode | UnlockError::Uncertain(_))) => {
                g.cache.unlocked_at = None;
                self.notify(g, Event::UnlockDisabled);
                Err(ictl_l10n::trf!("{e},已推送通知", "{e}, notification sent").into())
            }
            Err(UnlockError::NoPasscode) if self.cfg.legacy_passcode_file().is_file() => {
                g.cache.unlocked_at = None;
                Err(ictl_l10n::tr!("手机已锁屏,需要人工解锁:旧版本保存的锁屏密码没记是哪台设备的,同时接着几台时不会用它;\
在这台设备连着时运行 iphone-control passcode set 重新设置", "The phone is locked and has to be unlocked by hand: the passcode saved by an older version has no device, and it isn't used while several devices are connected; run iphone-control passcode set while this device is connected to set it again")
                    .into())
            }
            Err(e) => {
                g.cache.unlocked_at = None;
                Err(e.into())
            }
        }
    }

    /// Native gesture preflight: verifies the phone is unlocked and measures live interface rotation in a single
    /// parallel round trip (`passcode_locked` + `interface_rotation`), or skips `passcode_locked` when the short
    /// unlock TTL is warm. Falls back to full [`Self::ensure_unlocked`] (discarding the pre-unlock rotation) if
    /// locked, recently locked, or unreadable.
    pub(super) async fn prepare_native_gesture(&self, g: &mut Inner) -> crate::error::Result<Option<Rotation>> {
        let now = Instant::now();
        if unlock_cache_fresh(g.cache.unlocked_at, g.dev.last_lock, now) {
            let rot = self.native_rotation(g).await;
            if let Some(r) = rot {
                self.observe_rotation(g, r, crate::core::RotationSource::SpringBoard).await;
            }
            return Ok(rot);
        }
        let settling_lock = g.dev.last_lock.is_some_and(|t| now.saturating_duration_since(t) < LOCK_SETTLE);
        if !settling_lock && let Some(device) = g.conn.device().cloned() {
            let (locked_res, rot_res) = tokio::join!(device.passcode_locked(), Box::pin(device.interface_rotation()));
            if matches!(locked_res, Ok(false)) {
                g.cache.unlocked_at = Some(Instant::now());
                let rot = rot_res.ok().flatten();
                if let Some(r) = rot {
                    self.observe_rotation(g, r, crate::core::RotationSource::SpringBoard).await;
                }
                return Ok(rot);
            }
            g.cache.unlocked_at = None;
        }
        self.ensure_unlocked(g).await?;
        Ok(None)
    }

    pub(crate) async fn screen(&self, g: &mut Inner) -> crate::error::Result<ScreenSize> {
        let native = match self.route(g) {
            Route::Wda { client: w, then } => {
                // Boxed to keep `screen -> screen_size` out of `reopen<F>`'s inline layout depth on Windows.
                if let Ok(s) = Box::pin(w.screen_size()).await {
                    return Ok(s);
                }
                then == After::Native
            }
            Route::Native => true,
            Route::Hid | Route::Unavailable => false,
        };
        let saved = g.persisted.screen_for(g.conn.device().map(|d| d.udid.as_str()));
        // 原生控制每次读界面都记下尺寸（[`Self::ax_read`]）：按现在的方向给
        if native && let Some(s) = saved {
            let landscape = g.dev.last_rotation().is_some_and(|(_, r)| r.is_landscape());
            return Ok(if landscape { ScreenSize { width: s.height, height: s.width } } else { s });
        }
        // 这台设备记下的尺寸（别的设备的不用；旧版本没记是哪台，照用）
        saved
            .or(self.cfg.screen_fallback)
            .ok_or_else(|| ictl_l10n::tr!("WDA 不可用,也不知道屏幕尺寸;等 WDA 起来一次,或在 ~/.config/iphone-control/env 里设 SCREEN_W/SCREEN_H", "WDA is unavailable and the screen size is unknown; wait for WDA to start once, or set SCREEN_W/SCREEN_H in ~/.config/iphone-control/env").into())
    }

    /// 每次 HID 触摸前核对方向：原生路线与 WDA 掉线时的 HID 后备路线（iOS 27+）均优先问 SpringBoard
    /// （lockdown 热连接约 7 ms，可精准区分四个方向、免截图）；问不到时再回退到截图核对横竖（截图只给宽高，
    /// 不能分辨横屏左右，短暂掉线时借用 30 秒内且匹配的实测方向，过期或不匹配就不触摸）。
    ///
    /// Backstop: callers already gate HID fallback on [`After::has_hid`] before entering this helper; rejecting
    /// `After::None` / `Route::Unavailable` here ensures a future caller without that guard still fails fast with
    /// [`wda_down`] rather than taking a pointless screenshot.
    pub(crate) async fn hid_touch_rotation(&self, g: &mut Inner) -> crate::error::Result<Rotation> {
        match self.route(g) {
            Route::Wda { then: After::Native | After::Hid, .. } | Route::Native | Route::Hid => {}
            Route::Wda { then: After::None, .. } | Route::Unavailable => {
                return Err(wda_down(&g.conn.state, g.conn.info.as_ref()).into());
            }
        }
        // SpringBoard 直接给出四个方向（lockdown 服务，不用截图，走 120 秒热连接约 7 ms）
        if let Some(r) = self.native_rotation(g).await {
            self.observe_rotation(g, r, crate::core::RotationSource::SpringBoard).await;
            return Ok(r);
        }
        self.sample_display(g, false).await;
        let png = self.hid_screenshot(g).await.map_err(|e| {
            ictl_l10n::trf!(
                "核对 HID 方向失败，没有发送触摸：{e}",
                "Checking the HID orientation failed, no touch sent: {e}"
            )
        })?;
        let (w, h) = imaging::png_size(&png)
            .ok_or(ictl_l10n::tr!("无法读取截图尺寸，没有发送触摸", "Can't read the screenshot size, no touch sent"))?;
        let known = g.dev.last_rotation().map(|(at, r)| (at.elapsed(), r));
        Ok(hid_rotation(w, h, known)?)
    }

    /// A screenshot as PNG for comparing pictures: through WDA, or natively through the tunnel; otherwise WDA's
    /// "unavailable". Returns the PNG bytes and the source label used by `imaging::answer`
    async fn raw_png(&self, g: &mut Inner) -> crate::error::Result<(Vec<u8>, &'static str)> {
        match self.route(g) {
            Route::Wda { client: w, .. } => Ok((w.screenshot_png().await?, "WDA")),
            Route::Native => Ok((self.hid_screenshot(g).await?, "CoreDevice")),
            Route::Hid | Route::Unavailable => Err(wda_unavailable(g)),
        }
    }

    /// A tap at a point: through WDA, or natively through HID (reusing an already-measured `rotation` when present).
    /// Requires a sealed [`ictl_tasks::SensitivePermit`] proving sensitive-button checks cleared (`A6-a`).
    async fn tap_at_with_rotation(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        rotation: Option<Rotation>,
        _permit: ictl_tasks::SensitivePermit,
    ) -> crate::error::Result<()> {
        match self.route(g) {
            Route::Wda { client: w, .. } => w.tap(x, y).await.map_err(Error::wda_input),
            Route::Native => Box::pin(self.native_tap_with_rotation(g, x, y, rotation)).await,
            Route::Hid | Route::Unavailable => Err(Error::preflight(wda_down(&g.conn.state, g.conn.info.as_ref()))),
        }
    }

    /// Records the size of the display the tunnel uses now (a foldable: the inner or the cover one) as this phone's
    /// screen size, so screenshots and touches right after a fold or unfold use it before the next element read
    /// ([`native::display_size_to_record`]). Invalidates any cached display view when the size changes. True if the size changed
    pub(crate) async fn record_display_size(&self, g: &mut Inner) -> bool {
        let Some(t) = g.session.tunnel.as_ref() else {
            return false;
        };
        let Some(display) = t.current_display().and_then(|d| d.points) else {
            return false;
        };
        let sizes = t.display_sizes().to_vec();
        let Some(udid) = g.conn.device().map(|d| d.udid.clone()) else {
            return false;
        };
        let Some(size) = native::display_size_to_record(g.persisted.screen_for(Some(&udid)), display, &sizes) else {
            return false;
        };
        tracing::info!("Screen size of {udid} is now {}x{} (display in use)", size.width, size.height);
        let changed = g.persisted.record_screen(&udid, size);
        if changed {
            g.persisted.save_async(self.cfg.state_file()).await;
            self.update_display(g, None).await;
            if let Some(hid) = g.session.tunnel.as_mut().and_then(Tunnel::open_hid) {
                hid.screen = size.portrait();
            }
        }
        changed
    }

    /// Refreshes which display the open tunnel targets (cached on single-display phones and within `DISPLAY_TTL` on
    /// foldables), closes an open HID session bound to a different display, and records the new display's size.
    pub(crate) async fn refresh_active_display(&self, g: &mut Inner) -> bool {
        let Some(tunnel) = g.session.tunnel.as_mut() else {
            return false;
        };
        let want = tunnel.target_display().await.map_or(ictl_device::display::DEFAULT_HID_DISPLAY, |d| d.id);
        let stale_hid = match tunnel.open_hid().map(|h| h.display_id()) {
            Some(open) if open != want => {
                tracing::info!("The HID session is on display {open}, the phone now uses display {want}: reopening it");
                true
            }
            _ => false,
        };
        if stale_hid {
            crate::core::close_hid(g).await;
        }
        let resized = self.record_display_size(g).await;
        stale_hid || resized
    }

    /// 经隧道截图（WDA 不可用时）。失败就丢掉隧道，下次重建
    async fn hid_screenshot(&self, g: &mut Inner) -> crate::error::Result<Vec<u8>> {
        let device = g.conn.device().cloned().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        let t = self.ensure_tunnel(g, &device).await?;
        // boxed: the screenshot service's future is large (tens of KB), and every tool that may take one carries it
        match Box::pin(t.screenshot_png()).await {
            Ok(p) => {
                self.record_display_size(g).await;
                Ok(p)
            }
            Err(e) => {
                self.drop_tunnel(g).await;
                Err(e.into())
            }
        }
    }

    /// HID 会话（WDA 不可用时的后备路线）。开不起来就丢掉隧道，下次重建
    pub(crate) async fn hid<'a>(&self, g: &'a mut Inner) -> crate::error::Result<&'a mut HidSession> {
        let rate = video_bitrate(g);
        self.hid_at(g, rate).await
    }

    /// [`Self::hid`], its screen video capped at `max_bitrate` if it has to be opened
    pub(crate) async fn hid_at<'a>(
        &self,
        g: &'a mut Inner,
        max_bitrate: u32,
    ) -> crate::error::Result<&'a mut HidSession> {
        // 低版本建隧道只会报 service not found：直接说清楚
        if !self.after_wda(g).has_hid() {
            return Err(wda_down(&g.conn.state, g.conn.info.as_ref()).into());
        }
        let device = g.conn.device().cloned().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        let _ = self
            .ensure_tunnel(g, &device)
            .await
            .map_err(|e| ictl_l10n::trf!("HID 后备路线不可用：{e}", "HID fallback unavailable: {e}"))?;
        // A foldable folded or unfolded since the last call: refresh which display is in use (even when HID is closed),
        // close an open session bound to the old display, and record the new display's size before reading `screen`.
        self.refresh_active_display(g).await;
        // HID 触摸按设备竖放的坐标归一化
        let screen = self.screen(g).await?.portrait();
        let was_open = g.session.tunnel.as_ref().is_some_and(Tunnel::hid_open);
        if !was_open {
            if let Some(left) = crate::core::hid_reopen_in(g.session.hid.closed_at.map(|t| t.elapsed())) {
                tracing::debug!("waiting {} ms before reopening HID", left.as_millis());
                tokio::time::sleep(left).await;
            }
            g.session.hid.closed_at = None;
            // Media can already be running when opening the HID clients fails. Keep the marker
            // through failures and daemon exits until the phone acknowledges a stop.
            let udid =
                g.session.hid_orphans.keys().find(|u| u.eq_ignore_ascii_case(&device.udid)).unwrap_or(&device.udid);
            g.session.hid.marker = crate::hidmark::mark(&self.cfg.hid_marker_dir(), udid);
        }
        let tunnel = g.session.tunnel.as_mut().expect("刚建好");
        if let Err(e) = Box::pin(tunnel.hid(screen, max_bitrate)).await {
            self.drop_tunnel(g).await;
            return Err(ictl_l10n::trf!("HID 后备路线不可用：{e}", "HID fallback unavailable: {e}").into());
        }
        // the gesture a lost session left with a finger down (a viewer drag during an unplug): finished where it was,
        // before anything else is sent, or the phone swallows the next one
        if !was_open && let Some(contact) = crate::core::take_lost_contact(g, &device.udid) {
            let hid = g.session.tunnel.as_mut().and_then(Tunnel::open_hid).expect("刚建好");
            match hid.finish_at(contact).await {
                Ok(()) => tracing::info!("finished the gesture the lost HID session left down on {}", device.udid),
                Err(e) => tracing::warn!("finishing the gesture left down on {} failed: {e}", device.udid),
            }
        }
        Ok(g.session.tunnel.as_mut().and_then(Tunnel::open_hid).expect("刚建好"))
    }

    async fn hid_do<F>(&self, g: &mut Inner, f: F) -> crate::error::Result<()>
    where
        F: for<'h> FnOnce(
            &'h mut HidSession,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = ictl_device::Result<()>> + Send + 'h>>,
    {
        let r = f(self.hid(g).await.map_err(|e| Error::action(Delivery::NotSent, FailureStage::Connect, e))?).await;
        self.hid_done(g, r).await
    }

    /// What follows a command sent on the HID session: a failed one may still have reached the phone, and its tunnel is
    /// dropped
    async fn hid_done(&self, g: &mut Inner, r: ictl_device::Result<()>) -> crate::error::Result<()> {
        g.session.hid.used = Some(Instant::now());
        match r {
            Ok(()) => Ok(()),
            // 参数问题（例如不能输入的字符），连接没坏，不用重建
            Err(e @ DeviceError::InvalidInput(_)) => Err(Error::preflight(e)),
            Err(e) => {
                self.drop_tunnel(g).await;
                Err(Error::action(
                    Delivery::Unknown,
                    FailureStage::Send,
                    ictl_l10n::trf!("HID 命令失败: {e}", "HID command failed: {e}"),
                ))
            }
        }
    }

    /// Like [`Self::hid_do`], setting `h.rotation` from `measured` (or probing via [`Self::hid_touch_rotation`] first).
    async fn hid_do_rotated<F>(&self, g: &mut Inner, measured: Option<Rotation>, f: F) -> crate::error::Result<()>
    where
        F: for<'h> FnOnce(
            &'h mut HidSession,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = ictl_device::Result<()>> + Send + 'h>>,
    {
        let rot = match measured {
            Some(r) => r,
            None => self.hid_touch_rotation(g).await.map_err(Error::preflight)?,
        };
        self.hid_do(g, move |h| {
            h.rotation = rot;
            f(h)
        })
        .await
    }

    /// 接着多台、或选定的那台没接时，说明在控制哪台、怎么切换；只接着一台时为空（输出和原来一样）
    pub(crate) fn devices_line(&self, g: &Inner) -> Option<String> {
        let pinned = self.pinned(g);
        let current = g.conn.device().map(|d| d.udid.as_str());
        // one select refuses (another instance has it, or it is registered to one) is said so, as `devices` does
        let infos: Vec<_> = self.connected_infos(g).into_iter().filter(|i| Some(i.udid.as_str()) != current).collect();
        let sw = self.switchable(current, infos.iter().map(|i| i.udid.as_str()));
        let free = sw.free(current, infos.iter().map(|i| i.udid.as_str()));
        let others: Vec<String> = infos
            .iter()
            .map(|i| match sw.elsewhere.get(&i.udid) {
                Some(e) => ictl_l10n::trf!("{}({})", "{} ({})", crate::core::device_label(i), e.describe()),
                None => crate::core::device_label(i),
            })
            .collect();
        let how = match (&self.cfg.instance, &self.cfg.udid) {
            // a named instance's device is its registration's: it doesn't switch
            (Some(n), _) => ictl_l10n::trf!(
                "(实例 {n} 只控制登记给它的这台)",
                " (the instance {n} controls only the device registered for it)"
            ),
            (None, Some(_)) => ictl_l10n::tr!(
                "(IPHONE_UDID 固定了设备,要换先改 ~/.config/iphone-control/env)",
                " (IPHONE_UDID pins the device; change ~/.config/iphone-control/env to switch)"
            )
            .into(),
            // every other device another instance's (or registered to one): nothing to switch to
            (None, None) if !free => String::new(),
            (None, None) => ictl_l10n::tr!(
                ";用 iphone-control select 或 iphone_select_device 工具切换",
                "; switch with iphone-control select or the iphone_select_device tool"
            )
            .into(),
        };
        let waiting_wifi =
            g.conn.missing.as_ref().filter(|m| m.link == ictl_device::Link::Wifi).map(|m| m.udid.as_str());
        match (current, &pinned, waiting_wifi) {
            (None, Some(p), _) => Some(ictl_l10n::trf!(
                "设备: 选定的 {p} 没连接{}{how}",
                "Device: the selected {p} is not connected{}{how}",
                if others.is_empty() {
                    String::new()
                } else {
                    ictl_l10n::trf!(",接着的有 {}", ", connected are {}", others.join(ictl_l10n::tr!("、", ", ")))
                }
            )),
            (None, None, Some(u)) if !others.is_empty() => Some(ictl_l10n::trf!(
                "设备: 仍在等待离线的 Wi-Fi 设备 {u},另外接着 {}{how}",
                "Device: still holding for offline Wi-Fi device {u}; also connected {}{how}",
                others.join(ictl_l10n::tr!("、", ", "))
            )),
            (Some(_), _, _) if !others.is_empty() => {
                let me = g.conn.info.as_ref().map(crate::core::device_label).unwrap_or_default();
                let mode = if pinned.is_some() {
                    ictl_l10n::tr!("选定", "selected")
                } else if sw.no_auto {
                    // beside named instances: kept, but not selected (nothing replaces it if it goes)
                    ictl_l10n::tr!("没选定", "not selected")
                } else {
                    ictl_l10n::tr!("自动选", "automatic")
                };
                Some(ictl_l10n::trf!(
                    "设备: 正在控制 {me}({mode});另外接着 {}{how}",
                    "Device: controlling {me} ({mode}); also connected {}{how}",
                    others.join(ictl_l10n::tr!("、", ", "))
                ))
            }
            _ => None,
        }
    }

    /// The status for people and agents, and the same as data for programs (the control page)
    pub(crate) async fn status(&self, g: &mut Inner) -> (String, StatusData) {
        let mut daemon_line = ictl_l10n::trf!("守护进程: {}", "Daemon: {}", self.state_describe(g));
        if let Some(issue) = self.connection_issue(g) {
            daemon_line.push_str(&format!(" · {issue}"));
        }
        if let Some(link) = g.conn.handoff {
            daemon_line.push_str(&ictl_l10n::trf!(" · 正在换到 {link}", " · Switching to {link}"));
        }
        // A sleeping Wi-Fi phone may retain its old WDA session during the grace period.
        if g.waiting() || self.usb_route_invalidated(g) {
            return (daemon_line, StatusData::default());
        }
        if let Some(d) = g.conn.device() {
            let links = g.conn.links.get(&d.udid).map(Vec::as_slice).unwrap_or_default();
            if d.link() == ictl_device::Link::Wifi || links.contains(&ictl_device::Link::Wifi) {
                daemon_line.push_str(" · ");
                daemon_line.push_str(crate::devices::link_label(d.link(), links));
            }
        }
        if let Some(l) = self.devices_line(g) {
            daemon_line = format!("{l}\n{daemon_line}");
        }
        let device = g.conn.device().cloned();
        let hid_fallback = hid_supported(g.conn.info.as_ref());
        let unlock = self.unlock_cfg(device.as_ref().map(|d| d.udid.as_str()));
        let w = match self.route(g) {
            Route::Wda { client: w, .. } => w,
            Route::Native => {
                if g.conn.state == crate::machine::DeviceState::Ready {
                    let (text, data) = Box::pin(self.native_status(g, &unlock)).await;
                    return (format!("{text}\n{daemon_line}"), data);
                }
                let text = format!("{}\n{daemon_line}", wda_down(&g.conn.state, g.conn.info.as_ref()));
                return (text, StatusData { native: true, ..Default::default() });
            }
            Route::Hid => {
                let text = format!("{}\n{}\n{daemon_line}", wda_down(&g.conn.state, g.conn.info.as_ref()), needs_wda());
                return (text, StatusData::default());
            }
            Route::Unavailable => {
                let text = format!("{}\n{daemon_line}", wda_down(&g.conn.state, g.conn.info.as_ref()));
                return (text, StatusData::default());
            }
        };
        let r = wda_status_with(async || query_passcode_locked(device.as_ref()).await, w, &unlock).await;
        match r {
            Ok((t, data)) => (format!("{t}\n{daemon_line}"), data),
            Err(e) => (wda_status_error_text(&e, hid_fallback, &daemon_line), StatusData::default()),
        }
    }

    /// Samples WDA display geometry on the screenshot path without triggering a foreground stale `/wda/screen`
    /// refresh (`allow_size_refresh = false`), while preserving `DISPLAY_SAMPLE_GRACE` (`gesture_start = false`).
    /// Reuses the sampled `(size, rotation)` directly and falls back to [`Self::screen`] only when either is missing.
    async fn wda_screenshot_screen(&self, g: &mut Inner) -> crate::error::Result<ScreenSize> {
        let (size, rotation, _) = self.sample_display_with(g, false, false, false).await;
        match size.zip(rotation) {
            Some((s, r)) => Ok(r.orient(s)),
            None => self.screen(g).await,
        }
    }

    /// Single-RTT foreground app bundle ID query without auto-unlocking (used under the device lock for
    /// `expect_app` re-verification right before executing a guarded batch step).
    pub(crate) async fn foreground_app_now(&self, g: &mut Inner) -> crate::error::Result<String> {
        let app = match self.route(g) {
            Route::Wda { client: w, .. } => w.active_app().await?,
            Route::Native => Box::pin(self.native_foreground(g)).await?,
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        let app = app.trim();
        if app.is_empty() {
            return Err(ictl_l10n::tr!("无法确定当前前台 App", "Can't determine the foreground app").into());
        }
        Ok(app.to_owned())
    }

    /// Single-RTT foreground app bundle ID query (unlocking first if configured), used to establish or refresh
    /// the `iphone_batch(stop_on_app_change=true)` baseline.
    pub(crate) async fn foreground_app(&self, g: &mut Inner) -> crate::error::Result<String> {
        self.ensure_unlocked(g).await?;
        self.foreground_app_now(g).await
    }

    #[cfg(test)]
    pub(crate) async fn screenshot(
        &self,
        g: &mut Inner,
        region: Option<(f64, f64, f64, f64)>,
        max_age: Duration,
    ) -> crate::error::Result<Response> {
        self.screenshot_with(g, region, max_age, false, false).await
    }

    pub(crate) async fn screenshot_with(
        &self,
        g: &mut Inner,
        region: Option<(f64, f64, f64, f64)>,
        max_age: Duration,
        grid: bool,
        mark_last_tap: bool,
    ) -> crate::error::Result<Response> {
        self.ensure_unlocked(g).await?;
        let overlays = imaging::OverlayOptions { grid, last_tap: mark_last_tap.then_some(g.cache.last_tap).flatten() };
        if let Some((shot, age)) = reusable_shot(&g.cache.screenshot, max_age, g.dev.unlocked.is_some()) {
            let (img, thumb, png_len, via) = (Arc::clone(&shot.img), shot.thumb.clone(), shot.png_len, shot.via);
            let screen = if via == "WDA" {
                match cached_wda_display_screen(g.dev.display.as_ref(), img.dimensions()) {
                    Some(s) => s,
                    None => self.wda_screenshot_screen(g).await?,
                }
            } else {
                self.screen(g).await?
            };
            let lang = ictl_l10n::lang();
            let processed = Instant::now();
            let (jpeg, caption, geometry) = tokio::task::spawn_blocking(move || {
                ictl_l10n::with_lang(lang, || imaging::answer_decoded_with_options(&img, screen, region, via, overlays))
            })
            .await
            .map_err(|e| ictl_l10n::trf!("图像处理任务异常：{e}", "Image processing task failed: {e}"))??;
            tracing::debug!(
                "screenshot via {via} (cached, age {} ms): {png_len} bytes of PNG, processed in {} ms",
                age.as_millis(),
                processed.elapsed().as_millis()
            );
            g.cache.seen.saw_thumb(thumb);
            return Ok(Response::image(
                base64::engine::general_purpose::STANDARD.encode(jpeg),
                caption,
                Some(geometry),
            ));
        }
        let fetched = Instant::now();
        let wda_or_after = match self.route(g) {
            Route::Wda { client: w, then } => match w.screenshot_png().await {
                Ok(p) => Ok(p),
                Err(_) => Err(then),
            },
            Route::Native => Err(After::Native),
            Route::Hid => Err(After::Hid),
            Route::Unavailable => Err(After::None),
        };
        let (png, via, screen) = match wda_or_after {
            Ok(p) => {
                // 给短暂 WDA 掉线时的 HID 留一份近期方向；不把方向永久缓存到磁盘。
                // 前台截图禁刷新过期 /wda/screen（allow_size_refresh = false），同时保持 gesture_start = false 留住
                // 30 秒 DISPLAY_SAMPLE_GRACE 宽限，并直接复用采样得到的尺寸与方向，省去冗余的 /orientation。
                let screen = self.wda_screenshot_screen(g).await?;
                (p, "WDA", screen)
            }
            Err(After::None) => return Err(wda_down(&g.conn.state, g.conn.info.as_ref()).into()),
            // the picture comes from CoreDevice's screencaptureservice either way; driven natively that is the
            // normal path, without it WDA is down and «HID» tells the agent so (taps say «via HID» too)
            Err(after @ (After::Native | After::Hid)) => {
                let png = self
                    .hid_screenshot(g)
                    .await
                    .map_err(|e| ictl_l10n::trf!("HID 命令失败: {e}", "HID command failed: {e}"))?;
                let screen = self.screen(g).await?;
                (png, if after == After::Native { "CoreDevice" } else { "HID" }, screen)
            }
        };
        // 解码、缩放、JPEG 编码是 CPU 活（1290×2796），放到阻塞线程，不卡住主循环
        // 说明文字在阻塞线程里生成：带上这个请求的语言
        let lang = ictl_l10n::lang();
        let (png_len, processed) = (png.len(), Instant::now());
        let fetch_ms = processed.duration_since(fetched).as_millis();
        let (jpeg, caption, geometry, thumb) = tokio::task::spawn_blocking(move || {
            ictl_l10n::with_lang(lang, || imaging::answer_with_options(&png, screen, region, via, overlays))
        })
        .await
        .map_err(|e| ictl_l10n::trf!("图像处理任务异常：{e}", "Image processing task failed: {e}"))??;
        tracing::debug!(
            "screenshot via {via}: {png_len} bytes of PNG in {fetch_ms} ms, processed in {} ms",
            processed.elapsed().as_millis()
        );
        // 区域放大也记整屏：下一个操作做完后比的是整个画面
        g.cache.seen.saw_thumb(thumb);
        Ok(Response::image(base64::engine::general_purpose::STANDARD.encode(jpeg), caption, Some(geometry)))
    }
}

/// Reuses the cached display geometry on a cached WDA screenshot hit when a verified `(width, height, rotation)` is
/// present and its orientation matches the cached image's aspect ratio (preventing stale portrait points on a
/// landscape frame captured during settle).
fn cached_wda_display_screen(
    display: Option<&crate::protocol::DisplayGeometry>,
    (w, h): (u32, u32),
) -> Option<ScreenSize> {
    let view = display?;
    let rotation = Rotation::from_degrees(f64::from(view.rotation))?;
    if w != h && (w > h) != rotation.is_landscape() {
        return None;
    }
    Some(rotation.orient(ScreenSize { width: view.width, height: view.height }))
}

/// Returns the cached decoded screenshot when the caller accepts cached frames (`!max_age.is_zero()`), this request
/// didn't just unlock the phone, and the frame is within `max_age`
pub(super) fn reusable_shot(
    cache: &Option<crate::core::CachedShot>,
    max_age: Duration,
    unlocked_now: bool,
) -> Option<(&crate::core::CachedShot, Duration)> {
    reusable_shot_at(cache, max_age, unlocked_now, Instant::now())
}

/// Whether the recently confirmed unlocked state is still within [`UNLOCK_CACHE_TTL`] and outside [`LOCK_SETTLE`].
fn unlock_cache_fresh(unlocked_at: Option<Instant>, last_lock: Option<Instant>, now: Instant) -> bool {
    if last_lock.is_some_and(|t| now.saturating_duration_since(t) < LOCK_SETTLE) {
        return false;
    }
    unlocked_at.is_some_and(|t| now.saturating_duration_since(t) < UNLOCK_CACHE_TTL)
}

fn reusable_shot_at(
    cache: &Option<crate::core::CachedShot>,
    max_age: Duration,
    unlocked_now: bool,
    now: Instant,
) -> Option<(&crate::core::CachedShot, Duration)> {
    if max_age.is_zero() || unlocked_now {
        return None;
    }
    let shot = cache.as_ref()?;
    let age = now.saturating_duration_since(shot.at);
    (age <= max_age).then_some((shot, age))
}

/// 只给 WDA 短暂掉线留窗口。缓存不能跨进程重启、跨设备或长期代替方向查询。
const HID_ROTATION_MAX_AGE: Duration = Duration::from_secs(30);

/// 当前截图必须能确定横竖；横屏还需近期 WDA 旋转角。仅凭宽高无法识别 WDA 离线期间的 180° 翻转，
/// 所以后备操作期间不要翻转设备；恢复 WDA 后重新确认方向。
pub(crate) fn hid_rotation(w: u32, h: u32, known: Option<(Duration, Rotation)>) -> Result<Rotation, String> {
    if w == 0 || h == 0 || w == h {
        return Err(ictl_l10n::tr!(
            "截图尺寸无效，无法核对 HID 方向，没有发送触摸",
            "Invalid screenshot size, can't check the HID orientation, no touch sent"
        )
        .into());
    }
    let recent = known.filter(|(age, _)| *age <= HID_ROTATION_MAX_AGE).map(|(_, r)| r);
    if w > h {
        return recent.filter(|r| r.is_landscape()).ok_or_else(|| {
            ictl_l10n::tr!("当前为横屏，但没有近期且匹配的 WDA 旋转角，没有发送 HID 触摸；等 WDA 恢复后重试，或转回竖屏", "The screen is landscape but there is no recent matching WDA rotation, no HID touch sent; retry once WDA is back, or rotate to portrait").into()
        });
    }
    Ok(if recent == Some(Rotation::UpsideDown) { Rotation::UpsideDown } else { Rotation::Portrait })
}

/// 判断画面动没动用的缩略图。解码是 CPU 活，放到阻塞线程
async fn thumbnail(png: Arc<Vec<u8>>) -> crate::error::Result<Vec<u8>> {
    // 阻塞线程上没有请求的语言，带过去（解码失败的报错会返回给调用方）
    let lang = ictl_l10n::lang();
    tokio::task::spawn_blocking(move || ictl_l10n::with_lang(lang, || imaging::thumbnail(&png)))
        .await
        .map_err(|e| ictl_l10n::trf!("图像处理任务异常：{e}", "Image processing task failed: {e}"))?
        .map_err(Into::into)
}

/// Decodes a settled screenshot PNG once on a blocking thread, returning both the decoded image (cached for a
/// following `then=screenshot`) and its motion-comparison thumbnail.
async fn decode_with_thumb(png: Vec<u8>) -> crate::error::Result<(ictl_imaging::DecodedImage, Vec<u8>)> {
    let lang = ictl_l10n::lang();
    tokio::task::spawn_blocking(move || ictl_l10n::with_lang(lang, || imaging::decode_with_thumb(&png)))
        .await
        .map_err(|e| ictl_l10n::trf!("图像处理任务异常：{e}", "Image processing task failed: {e}"))?
        .map_err(Into::into)
}

/// The status's lock line
pub(super) fn lock_text(locked: bool, uncertain: bool, unlock: &ictl_unlock::UnlockConfig) -> String {
    let mut lock = if uncertain {
        ictl_l10n::tr!("可能已锁屏(屏幕上是锁屏样式的界面,WDA 说没锁;配置了自动解锁时操作前会先尝试解锁)", "possibly locked (the screen looks like the lock screen though WDA says unlocked; with auto-unlock configured, actions try to unlock first)").to_owned()
    } else if !locked {
        ictl_l10n::tr!("未锁屏", "unlocked").to_owned()
    } else if unlock.disabled_by_failure() {
        ictl_l10n::tr!("已锁屏(自动解锁之前失败过已停用,需要人工解锁,核对密码后运行 iphone-control unlock-reset)", "locked (auto-unlock was disabled after an earlier failure; unlock by hand, check the passcode, then run iphone-control unlock-reset)").to_owned()
    } else if unlock.enabled() {
        ictl_l10n::tr!("已锁屏(操作时会自动解锁)", "locked (actions unlock automatically)").to_owned()
    } else {
        ictl_l10n::tr!("已锁屏(未配置自动解锁,需要人工解锁)", "locked (no auto-unlock configured; unlock by hand)")
            .to_owned()
    };
    if !locked && unlock.disabled_by_failure() {
        lock += ictl_l10n::tr!(";自动解锁已停用", "; auto-unlock disabled");
    }
    lock
}

fn needs_wda() -> &'static str {
    if ictl_l10n::is_en() { NEEDS_WDA_EN } else { NEEDS_WDA }
}

fn wda_status_error_text(e: &WdaError, hid_fallback: bool, daemon_line: &str) -> String {
    if hid_fallback { format!("{e}\n{}\n{daemon_line}", needs_wda()) } else { format!("{e}\n{daemon_line}") }
}

pub(super) async fn query_passcode_locked(device: Option<&ictl_device::Device>) -> Option<bool> {
    match device?.passcode_locked().await {
        Ok(locked) => Some(locked),
        Err(e) => {
            tracing::debug!("lockdown PasswordProtected failed during WDA lock check: {e}");
            None
        }
    }
}

/// Checks lock state on a WDA device, combining WDA's trusted fast path with lockdown's `PasswordProtected`:
/// - Reads `/wda/locked` first (unless `reported` was already fetched). When WDA's lock state is synced
///   (`lock_state_trusted`) and either WDA says unlocked (`!wda_locked`) or `strict` is set, returns directly without
///   touching lockdown — keeping unlocked `Daemon::status` (polled every 10 s by the viewer), `ensure_unlocked`, and
///   `wait_for` free of lockdown I/O.
/// - Otherwise queries lockdown's `PasswordProtected`: `Some(true)` is authoritative (never `true` for Notification
///   Center, and works on Touch ID lock screens whose SpringBoard XML lacks `call-to-action-label` when off or showing
///   notifications).
/// - `Some(false)` (unlocked, Notification Center, no passcode set, or passcode grace window) or `None` (lockdown
///   unavailable/failed) falls back to [`WdaClient::check_lock`] with `Some(wda_locked)` (reusing the `/wda/locked`
///   answer already fetched above).
pub(super) async fn check_wda_lock_with<T: ictl_wda::http::Transport>(
    passcode_locked: impl AsyncFnOnce() -> Option<bool>,
    wda: &mut WdaClient<T>,
    reported: Option<bool>,
    strict: bool,
) -> Result<ictl_wda::client::LockCheck, WdaError> {
    let wda_locked = match reported {
        Some(v) => v,
        None => wda.wda_reports_locked().await?,
    };
    if wda.lock_state_trusted() && (!wda_locked || strict) {
        return Ok(ictl_wda::client::LockCheck { locked: wda_locked, uncertain: false, tree: None });
    }
    if passcode_locked().await == Some(true) {
        return Ok(ictl_wda::client::LockCheck { locked: true, uncertain: false, tree: None });
    }
    wda.check_lock(Some(wda_locked), strict).await
}

pub(super) async fn check_wda_lock<T: ictl_wda::http::Transport>(
    device: Option<&ictl_device::Device>,
    wda: &mut WdaClient<T>,
    reported: Option<bool>,
    strict: bool,
) -> Result<ictl_wda::client::LockCheck, WdaError> {
    check_wda_lock_with(async || query_passcode_locked(device).await, wda, reported, strict).await
}

/// Wraps [`WdaClient`] for [`ictl_unlock::ensure_unlocked`] so [`ictl_unlock::Screen::check_lock`] consults lockdown's
/// `PasswordProtected` before falling back to SpringBoard XML heuristics.
struct WdaLockScreen<'a, T: ictl_wda::http::Transport, F> {
    wda: &'a mut WdaClient<T>,
    passcode_locked: F,
}

impl<'a, T: ictl_wda::http::Transport, F> WdaLockScreen<'a, T, F> {
    fn new(wda: &'a mut WdaClient<T>, passcode_locked: F) -> Self {
        Self { wda, passcode_locked }
    }
}

impl<T: ictl_wda::http::Transport, F: AsyncFnMut() -> Option<bool>> ictl_unlock::Screen for WdaLockScreen<'_, T, F> {
    type Waits = ictl_wda::IdleSettings;

    async fn reports_locked(&mut self) -> ictl_unlock::ScreenResult<bool> {
        ictl_unlock::Screen::reports_locked(self.wda).await
    }
    fn lock_state_trusted(&self) -> bool {
        ictl_unlock::Screen::lock_state_trusted(self.wda)
    }
    async fn check_lock(
        &mut self,
        reported: Option<bool>,
        strict: bool,
    ) -> ictl_unlock::ScreenResult<ictl_unlock::LockCheck> {
        Ok(check_wda_lock_with(&mut self.passcode_locked, self.wda, reported, strict).await?.into())
    }
    async fn quick_waits(&mut self) -> ictl_unlock::ScreenResult<Option<Self::Waits>> {
        ictl_unlock::Screen::quick_waits(self.wda).await
    }
    async fn restore_waits(&mut self, to: Self::Waits) -> ictl_unlock::ScreenResult<()> {
        ictl_unlock::Screen::restore_waits(self.wda, to).await
    }
    async fn press_home(&mut self, round: u32) -> ictl_unlock::ScreenResult<()> {
        ictl_unlock::Screen::press_home(self.wda, round).await
    }
    async fn view(&mut self) -> ictl_unlock::ScreenResult<elements::View> {
        ictl_unlock::Screen::view(self.wda).await
    }
    async fn swipe(&mut self, from: (f64, f64), to: (f64, f64), ms: u64) -> ictl_unlock::ScreenResult<()> {
        ictl_unlock::Screen::swipe(self.wda, from, to, ms).await
    }
    async fn tap(&mut self, x: f64, y: f64, press_ms: u64) -> ictl_unlock::ScreenResult<()> {
        ictl_unlock::Screen::tap(self.wda, x, y, press_ms).await
    }
    async fn elements(&mut self) -> ictl_unlock::ScreenResult<Vec<elements::Element>> {
        ictl_unlock::Screen::elements(self.wda).await
    }
    async fn passcode_field(&mut self) -> ictl_unlock::ScreenResult<Option<(u32, u32)>> {
        ictl_unlock::Screen::passcode_field(self.wda).await
    }
}

async fn wda_status_with<T: ictl_wda::http::Transport>(
    passcode_locked: impl AsyncFnOnce() -> Option<bool>,
    w: &mut WdaClient<T>,
    unlock: &ictl_unlock::UnlockConfig,
) -> Result<(String, StatusData), WdaError> {
    let ready = w.ready().await?;
    let app = w.active_app().await?;
    let s = w.screen_size().await?;
    let check = check_wda_lock_with(passcode_locked, w, None, false).await?;
    let locked = check.locked;
    let lock = lock_text(locked, check.uncertain, unlock);
    let data = StatusData {
        wda_ready: ready,
        locked: Some(locked || check.uncertain),
        possibly_locked: check.uncertain,
        foreground: Some(app.clone()).filter(|a| !a.is_empty()),
        width: Some(s.width),
        height: Some(s.height),
        native: false,
    };
    let ready = if ready { "True" } else { "False" };
    let text = ictl_l10n::trf!(
        "WDA 就绪: {ready}\n锁屏: {lock}\n前台 App: {app}\n屏幕: {}x{} 点",
        "WDA ready: {ready}\nLocked: {lock}\nForeground app: {app}\nScreen: {}x{} points",
        fmt_g(s.width),
        fmt_g(s.height)
    );
    Ok((text, data))
}

/// The screen video's bitrate cap for a HID session opened now: low while a page in low-bandwidth mode watches
/// (`crate::screen` opens the session again when that changes)
pub(crate) fn video_bitrate(g: &Inner) -> u32 {
    if g.session.low_bandwidth_viewers > 0 { ictl_device::LOW_BANDWIDTH_BITRATE } else { ictl_device::FULL_BITRATE }
}

#[cfg(test)]
mod tests {
    use super::input::*;
    use super::keys::*;
    use super::*;

    /// 操作前后的界面：树比树，没有树比画面，什么都没有不说
    #[test]
    fn screen_change_is_judged_by_tree_then_picture() {
        use super::observe::{Change, Seen, compare};
        let tree = |label: &str, y: i64| {
            let xml = format!(
                r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932"><XCUIElementTypeButton type="XCUIElementTypeButton" label="{label}" x="20" y="{y}" width="100" height="44"/></XCUIElementTypeApplication>"#
            );
            elements::parse_tree(
                &xml,
                elements::View { screen: ScreenSize { width: 430.0, height: 932.0 }, rotation: None },
            )
        };
        let mut before = Seen::default();
        before.saw_tree(&tree("确定", 100));
        assert_eq!(compare(&before, Some(&tree("确定", 102)), None), Change::Same, "moved within the tolerance");
        assert_eq!(compare(&before, Some(&tree("确定", 300)), None), Change::Changed);
        assert_eq!(compare(&before, Some(&tree("取消", 100)), None), Change::Changed);
        // no tree after (a game, a map): the picture, if one was taken before
        assert_eq!(compare(&before, None, Some(&[0u8; 10])), Change::Unknown);
        let n = (imaging::THUMB_W * imaging::THUMB_H) as usize;
        let mut pic = Seen::default();
        pic.saw_thumb(vec![200; n]);
        assert_eq!(compare(&pic, None, Some(&vec![200; n])), Change::Same);
        // one small area changed (a switch flipped): the mean hardly moves, the tile does
        let mut flipped = vec![200u8; n];
        for y in 0..8 {
            for x in 0..8 {
                flipped[y * imaging::THUMB_W as usize + x] = 40;
            }
        }
        assert_eq!(compare(&pic, None, Some(&flipped)), Change::Changed);
        assert_eq!(compare(&Seen::default(), Some(&tree("确定", 100)), None), Change::Unknown);
        assert!(super::observe::change_text(Change::Unknown).is_empty());
    }

    /// 边滑边找只在文字完全相同时停下：找「App」时屏幕上只有「Apple账户」，包含它但不算找到，要接着滑
    #[test]
    fn a_scroll_search_stops_only_on_an_exact_match() {
        let row = |label: &str, y: u32| {
            format!(
                r#"<XCUIElementTypeButton type="XCUIElementTypeButton" label="{label}" name="{label}" x="20" y="{y}" width="390" height="52"/>"#
            )
        };
        let xml = |rows: &str| {
            format!(
                r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932"><XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="430" height="932">{rows}</XCUIElementTypeWindow></XCUIElementTypeApplication>"#
            )
        };
        let screen = ictl_device::ScreenSize { width: 430.0, height: 932.0 };
        let top = elements::parse_tree(&xml(&row("Apple账户、iCloud+等", 200)), screen);
        assert!(input::reachable(&top, elements::Selector::text("App"), 0), "a row that contains it");
        assert!(!input::reachable_exact(&top, elements::Selector::text("App"), 0), "but not the one asked for");
        let bottom = elements::parse_tree(&xml(&(row("钱包与 Apple Pay", 300) + &row("App", 600))), screen);
        assert!(input::reachable_exact(&bottom, elements::Selector::text("App"), 0));
    }

    /// 边滑边找的一次滑动在屏幕正中竖着滑，往下找时手指往上；滑的距离不到半屏，前后两屏有重叠
    #[test]
    fn a_search_scroll_is_a_short_vertical_stroke_in_the_middle() {
        let (from, to) = input::search_stroke(375.0, 812.0, true);
        assert_eq!(from, (188.0, 552.0));
        assert_eq!(to, (188.0, 268.0));
        assert!(from.1 - to.1 < 812.0 / 2.0);
        assert_eq!(input::search_stroke(375.0, 812.0, false), (to, from));
    }

    /// 同一个操作原样重做、界面还是没变，从第二次起说是第几次；换了操作、参数不同、界面变了都重新数，
    /// 没法比（操作前没看过界面）的那次不数也不清零
    #[test]
    fn the_same_action_leaving_the_screen_unchanged_is_counted() {
        use super::observe::{Change, Repeats, repeat_text};
        use crate::protocol::Request;
        let tap = |x| Request::Tap { x, y: 640.0, count: 1 };
        let mut r = Repeats::default();
        let mut run = |req: &Request, c| {
            r.start(req);
            r.settled(c)
        };
        assert_eq!(run(&tap(232.0), Change::Same), 1);
        assert_eq!(run(&tap(232.0), Change::Same), 2);
        assert_eq!(run(&tap(232.0), Change::Unknown), 0);
        assert_eq!(run(&tap(232.0), Change::Same), 3);
        // another point is another action
        assert_eq!(run(&tap(100.0), Change::Same), 1);
        assert_eq!(run(&tap(100.0), Change::Changed), 0);
        assert_eq!(run(&tap(100.0), Change::Same), 1);
        // something else in between starts the count again
        assert_eq!(run(&Request::PressButton { button: "home".into() }, Change::Unknown), 0);
        assert_eq!(run(&tap(100.0), Change::Same), 1);
        // a settle without an action counts nothing
        assert_eq!(r.settled(Change::Same), 0);
        assert!(repeat_text(0).is_empty() && repeat_text(1).is_empty());
        assert!(repeat_text(3).contains('3'));
    }

    /// 太久以前看过的界面不拿来比；拿走以后就没了
    #[test]
    fn seen_screens_are_taken_once() {
        use super::observe::Seen;
        let mut s = Seen::default();
        assert!(s.take_fresh().is_none());
        s.saw_thumb(vec![1]);
        assert!(s.take_fresh().is_some());
        assert!(s.take_fresh().is_none());
    }

    /// 默认先短按电源键；记过这台设备上它不灵，就先用 WDA 的。两种都会试
    #[test]
    fn a_failed_lock_says_why_not_that_wda_is_down() {
        let m = lock_failed(&[
            "still not locked 3 s after pressing the power key via IOHID".into(),
            "WDA's lock returned an error: x".into(),
        ]);
        assert!(m.contains("3 s") && m.contains("WDA's lock returned an error: x"), "{m}");
        assert!(!m.contains("unavailable") && !m.contains("不可用") && !m.contains("掉线"), "{m}");
    }

    #[test]
    fn lock_order_follows_what_worked_on_this_device() {
        assert_eq!(lock_order(false), [LockWay::PowerKey, LockWay::Wda]);
        assert_eq!(lock_order(true), [LockWay::Wda, LockWay::PowerKey]);
        let mut p = crate::core::Persisted::default();
        assert!(!p.ways_for(Some("A")).lock_via_wda, "a new device starts with the power key");
        assert!(p.record_ways("A", |w| w.lock_via_wda = true));
        assert!(!p.record_ways("a", |w| w.lock_via_wda = true), "the same device, nothing new");
        assert!(
            p.ways_for(Some("a")).lock_via_wda && !p.ways_for(Some("B")).lock_via_wda && !p.ways_for(None).lock_via_wda
        );
        // kept in state.json; an older one without it reads as nothing known
        let back: crate::core::Persisted = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.ways_for(Some("A")), p.ways_for(Some("A")));
        let old: crate::core::Persisted = serde_json::from_str(r#"{"team_id":null,"selected_udid":null}"#).unwrap();
        assert!(old.button_ways.is_empty());
    }

    #[tokio::test]
    async fn missing_hid_session_allows_retry_for_down_only() {
        let d = crate::core::tests::test_daemon("touch-no-hid");
        let mut g = d.inner.lock().await;
        // Older devices cannot open a HID session. Only a Down that already passed
        // coordinate preparation can opt in to the whole-gesture fallback.
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "18.0".into(), ..Default::default() });
        for phase in [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up] {
            g.session.hid.touch_rotation = Some(Rotation::Portrait);
            let err = d.send_touch(&mut g, phase, 20., 50.).await.unwrap_err();
            assert!(
                matches!(err, Response::Error { retry_as_gesture, .. } if retry_as_gesture == (phase == TouchPhase::Down))
            );
            assert!(g.session.hid.touch_rotation.is_none());
        }
    }

    /// Below iOS 27 live keys say what they need, whether WDA is up or not: not that WDA is down
    #[tokio::test]
    async fn live_keys_below_ios_27_say_so() {
        let d = crate::core::tests::test_daemon("keys-no-hid");
        let mut g = d.inner.lock().await;
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "26.7.3".into(), ..Default::default() });
        for state in [crate::machine::DeviceState::Ready, crate::machine::DeviceState::WdaStarting { last_error: None }]
        {
            g.conn.state = state;
            for (lang, want) in [(ictl_l10n::Lang::En, "need iOS 27"), (ictl_l10n::Lang::Zh, "需要 iOS 27")] {
                let keys = vec![crate::protocol::KeyChord { key: 0x04, modifiers: vec![] }];
                let e = ictl_l10n::scope(lang, d.keys(&mut g, keys)).await.unwrap_err();
                assert!(
                    matches!(
                        &e,
                        Error::Action {
                            delivery: crate::protocol::Delivery::NotSent,
                            stage: crate::protocol::FailureStage::Preflight,
                            message,
                        } if message.contains(want) && !message.contains("WDA")
                    ),
                    "{e:?}"
                );
            }
        }
    }

    /// Without WDA, a device below iOS 27 gets the usual "no HID fallback" for taps, swipes and a finger, at once:
    /// not an orientation error after a screenshot (iPad mini 5, iPadOS 26: "turn it to portrait")
    #[tokio::test]
    async fn no_hid_fallback_is_said_before_any_orientation_check() {
        let d = crate::core::tests::test_daemon("no-hid-touch");
        let mut g = d.inner.lock().await;
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "26.7.3".into(), ..Default::default() });
        g.conn.state = crate::machine::DeviceState::WdaStarting { last_error: None };
        let down = |e: &str| e.contains("没有 HID 后备路线") || e.contains("no HID fallback");
        let tap =
            d.tap(&mut g, 20., 50., 1, None, ictl_tasks::SensitivePermit::test_permit()).await.unwrap_err().to_string();
        assert!(down(&tap), "{tap}");
        let swipe = d
            .swipe(
                &mut g,
                Stroke { from: (20., 50.), to: (20., 300.), seconds: 0.3, hold: 0.0 },
                None,
                false,
                ictl_tasks::SensitivePermit::test_permit(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(down(&swipe), "{swipe}");
        // a finger: the same, and the page may still send the whole gesture once WDA is back
        match d.touch(&mut g, TouchPhase::Down, 20., 50., None, ictl_tasks::SensitivePermit::test_permit()).await {
            Err(Response::Error { message, retry_as_gesture: true, .. }) => assert!(down(&message), "{message}"),
            other => panic!("{other:?}"),
        }
        assert!(g.session.hid.touch_rotation.is_none());
    }

    #[test]
    fn hid_rotation_requires_fresh_matching_landscape() {
        use Rotation::*;
        let fresh = |r| Some((Duration::ZERO, r));
        assert_eq!(hid_rotation(2796, 1290, fresh(TopToLeft)), Ok(TopToLeft));
        assert_eq!(hid_rotation(2796, 1290, fresh(TopToRight)), Ok(TopToRight));
        assert!(hid_rotation(2796, 1290, None).is_err());
        assert!(hid_rotation(2796, 1290, fresh(Portrait)).is_err());
        assert!(hid_rotation(2796, 1290, Some((Duration::from_secs(31), TopToLeft))).is_err());
        assert_eq!(hid_rotation(1290, 2796, fresh(TopToLeft)), Ok(Portrait));
        assert_eq!(hid_rotation(1290, 2796, fresh(UpsideDown)), Ok(UpsideDown));
        assert_eq!(hid_rotation(1290, 2796, None), Ok(Portrait));
        assert!(hid_rotation(0, 2796, fresh(Portrait)).is_err());
        assert!(hid_rotation(100, 100, fresh(Portrait)).is_err());
    }

    #[test]
    fn no_match_with_filter_names_the_filter() {
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(no_elements_text("", 0), "没有找到带文字的元素");
            assert_eq!(no_elements_text("通用", 0), "没有找到带文字的元素");
            let t = no_elements_text("通用", 12);
            assert!(t.contains("\"通用\"") && t.contains("12 个"), "{t}");
        });
    }

    #[test]
    fn input_readback_requires_new_evidence_in_the_same_field() {
        assert!(newly_typed("", "130 1234 5678", "13012345678"));
        assert!(!newly_typed("", "helloworld", "hello world"));
        assert!(!newly_typed("", "hello", "hello "));
        assert!(newly_typed("", "hello world", "hello world"));
        assert!(!newly_typed("1", "11", "11"));
        assert!(newly_typed("ab", "a测b", "测"));
        assert!(newly_typed("abc", "abcabc", "abc"));
        assert!(!newly_typed("abc", "abc", "abc"));
        assert!(!newly_typed("", "故宫博", "故宫博物院"));
    }

    #[test]
    fn input_repair_requires_a_stable_new_prefix() {
        assert_eq!(missing_suffix("abc", "abc故宫", "abc故宫", "故宫博物院"), Some("博物院"));
        assert_eq!(missing_suffix("abc故宫", "abc故宫", "abc故宫", "故宫博物院"), None);
        assert_eq!(missing_suffix("", "故", "故宫", "故宫博物院"), None);
        assert_eq!(missing_suffix("abc", "def故宫", "def故宫", "故宫博物院"), None);
        for text in ["hi\n", "hi\t", "hi ", "hi\nmore"] {
            assert_eq!(missing_suffix("", "hi", "hi", text), None);
        }
        assert_eq!(missing_suffix("", "138 0013 8", "13800138", "13800138000"), Some("000"));
        assert_eq!(missing_suffix("138 00", "138 0013 8", "13800138", "138000"), Some("000"));
        assert_eq!(missing_suffix("", "138 00", "138001", "13800138"), None);
    }

    #[test]
    fn unlock_cache_respects_ttl_and_lock_settle() {
        let t0 = Instant::now();
        assert!(!unlock_cache_fresh(None, None, t0));
        assert!(unlock_cache_fresh(Some(t0), None, t0 + Duration::from_millis(500)));
        assert!(!unlock_cache_fresh(Some(t0), None, t0 + UNLOCK_CACHE_TTL));
        // a recent lock disables the unlock cache until LOCK_SETTLE has passed
        assert!(!unlock_cache_fresh(Some(t0), Some(t0), t0 + Duration::from_millis(500)));
        assert!(unlock_cache_fresh(Some(t0 + LOCK_SETTLE), Some(t0), t0 + LOCK_SETTLE + Duration::from_millis(200)));
    }

    #[test]
    fn cached_settled_screenshot_reused_only_when_fresh_and_allowed() {
        let t0 = Instant::now();
        let img = Arc::new(ictl_imaging::solid_decoded_for_test(4, 4, [10, 20, 30, 255]));
        let shot = Some(crate::core::CachedShot { at: t0, img, thumb: vec![1, 2, 3], png_len: 123, via: "CoreDevice" });
        let max = Duration::from_millis(1500);
        // fresh and allowed
        let (hit, age) = reusable_shot_at(&shot, max, false, t0 + Duration::from_millis(200)).unwrap();
        assert_eq!(hit.via, "CoreDevice");
        assert_eq!(age, Duration::from_millis(200));
        // exact boundary still hits
        assert!(reusable_shot_at(&shot, max, false, t0 + max).is_some());
        // expired misses
        assert!(reusable_shot_at(&shot, max, false, t0 + max + Duration::from_millis(1)).is_none());
        // standalone screenshot (max_age == 0) never reuses cache
        assert!(reusable_shot_at(&shot, Duration::ZERO, false, t0).is_none());
        // request that just unlocked the phone never reuses a pre-unlock frame
        assert!(reusable_shot_at(&shot, max, true, t0).is_none());
        // empty cache misses
        assert!(reusable_shot_at(&None, max, false, t0).is_none());
    }

    #[tokio::test]
    async fn screenshot_reuses_cached_png_and_clears_it_on_drop_session() {
        let d = crate::core::tests::test_daemon("shot-cache");
        let png = ictl_imaging::solid_png_for_test(40, 80, [30, 120, 210, 255]);
        let png_len = png.len();
        let (decoded, thumb) = imaging::decode_with_thumb(&png).unwrap();
        let mut g = d.inner.lock().await;
        g.persisted = serde_json::from_str(r#"{"screen":{"width":40.0,"height":80.0}}"#).unwrap();
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: Instant::now(),
            img: Arc::new(decoded),
            thumb: thumb.clone(),
            png_len,
            via: "CoreDevice",
        });
        // max_age > 0 hits decoded cache without needing WDA, live tunnel, or unlock query, and supports region cropping
        let resp = d.screenshot(&mut g, Some((0.0, 0.0, 20.0, 40.0)), Duration::from_secs(2)).await.unwrap();
        match resp {
            Response::Image { jpeg_base64, geometry: Some(geo), .. } => {
                assert!(!jpeg_base64.is_empty());
                assert_eq!(geo.point_width, 40.0);
                assert_eq!(geo.point_height, 80.0);
                assert_eq!(geo.region.width, 20.0);
                assert_eq!(geo.region.height, 40.0);
            }
            other => panic!("expected cached image response, got {other:?}"),
        }
        assert_eq!(
            g.cache.seen.thumb.as_deref(),
            Some(thumb.as_slice()),
            "cached screenshot records exact cached thumb"
        );
        // max_age == 0 bypasses cache and fails because no device is attached
        assert!(d.screenshot(&mut g, None, Duration::ZERO).await.is_err());
        // drop_session invalidates cached screenshot and seen fingerprint
        d.drop_session(&mut g).await;
        assert!(g.cache.screenshot.is_none());
        assert!(g.cache.seen.thumb.is_none());
    }

    #[tokio::test]
    async fn wda_lock_check_prefers_lockdown_password_protected_and_falls_back_to_wda() {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MockWda {
            replies: Mutex<VecDeque<(u16, String)>>,
            calls: AtomicUsize,
        }
        impl MockWda {
            fn new(replies: &[&str]) -> Self {
                Self {
                    replies: Mutex::new(replies.iter().map(|s| (200, (*s).to_owned())).collect()),
                    calls: AtomicUsize::new(0),
                }
            }
        }
        impl ictl_wda::http::Transport for &MockWda {
            async fn send(
                &self,
                _method: &str,
                _path: &str,
                _body: Option<Vec<u8>>,
                _timeout: Duration,
            ) -> std::io::Result<(u16, Vec<u8>)> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let (code, body) = self.replies.lock().unwrap().pop_front().expect("unexpected WDA HTTP call");
                Ok((code, body.into_bytes()))
            }
        }

        let nc_xml =
            serde_json::to_string(include_str!("../../../ictl-ui/tests/fixtures/notification-center-ios27.xml"))
                .unwrap();
        let nc = format!(r#"{{"value":{nc_xml}}}"#);
        let home_xml = serde_json::to_string(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="SpringBoard" x="0" y="0" width="768" height="1024"><XCUIElementTypeIcon type="XCUIElementTypeIcon" label="设置" x="60" y="100" width="60" height="60"/></XCUIElementTypeApplication>"#,
        )
        .unwrap();
        let home = format!(r#"{{"value":{home_xml}}}"#);
        let sb = r#"{"value":{"bundleId":"com.apple.springboard"}}"#;
        let ready = r#"{"value":{"ready":true},"sessionId":"s1"}"#;
        let scr = r#"{"value":{"screenSize":{"width":768,"height":1024}}}"#;
        let orient = r#"{"value":"LANDSCAPE"}"#;
        let yes = r#"{"value":true}"#;
        let no = r#"{"value":false}"#;

        // 1) PasswordProtected=true short-circuits BEFORE /source (fixes Touch ID lock screen where SpringBoard XML
        //    lacks call-to-action-label and parses as CoverSheet::NotificationCenter):
        //    - reported=None queries /wda/locked once (1 WDA call), then PasswordProtected=true -> locked without /source;
        //    - reported=Some(true) makes 0 WDA calls, then PasswordProtected=true -> locked without /source.
        let m1 = MockWda::new(&[yes, sb, &nc]);
        let mut w1 = WdaClient::new(&m1);
        let c = check_wda_lock_with(async || Some(true), &mut w1, None, false).await.unwrap();
        assert!(c.locked && !c.uncertain && c.tree.is_none());
        assert_eq!(m1.calls.load(Ordering::SeqCst), 1, "only /wda/locked before PasswordProtected short-circuit");
        let c_rep = check_wda_lock_with(async || Some(true), &mut w1, Some(true), false).await.unwrap();
        assert!(c_rep.locked && !c_rep.uncertain && c_rep.tree.is_none());
        assert_eq!(m1.calls.load(Ordering::SeqCst), 1, "reported=Some(true) must not re-query /wda/locked");

        // 2) PasswordProtected=false falls back to WDA reusing Some(wda_locked) (no duplicate /wda/locked):
        //    unlocked Notification Center stays unlocked (non-strict), while strict=true treats CoverSheet as locked.
        let m2 = MockWda::new(&[yes, sb, &nc, yes, sb, &nc]);
        let mut w2 = WdaClient::new(&m2);
        let c_nc = check_wda_lock_with(async || Some(false), &mut w2, None, false).await.unwrap();
        assert!(!c_nc.locked && !c_nc.uncertain, "unlocked Notification Center must remain unlocked: {c_nc:?}");
        assert_eq!(m2.calls.load(Ordering::SeqCst), 3, "must reuse wda_locked without a second /wda/locked call");
        let c_strict = check_wda_lock_with(async || Some(false), &mut w2, None, true).await.unwrap();
        assert!(
            c_strict.locked && !c_strict.uncertain,
            "strict fallback must treat CoverSheet as locked: {c_strict:?}"
        );
        assert_eq!(m2.calls.load(Ordering::SeqCst), 6);

        // 3) Lockdown error (None) falls back to WDA cleanly and warms lock_state_trusted; once trusted, unlocked
        //    (and strict locked) checks return directly with 0 lockdown queries.
        let m3 = MockWda::new(&[no, sb, &home, no, yes]);
        let mut w3 = WdaClient::new(&m3);
        let c_err = check_wda_lock_with(async || None, &mut w3, None, false).await.unwrap();
        assert!(!c_err.locked && !c_err.uncertain);
        assert!(w3.lock_state_trusted());

        let trusted_pp_calls = AtomicUsize::new(0);
        let c_fast_unlocked = check_wda_lock_with(
            async || {
                trusted_pp_calls.fetch_add(1, Ordering::SeqCst);
                Some(true)
            },
            &mut w3,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(!c_fast_unlocked.locked && !c_fast_unlocked.uncertain);
        assert_eq!(trusted_pp_calls.load(Ordering::SeqCst), 0, "trusted unlocked check must not query lockdown");

        let c_fast_strict_locked = check_wda_lock_with(
            async || {
                trusted_pp_calls.fetch_add(1, Ordering::SeqCst);
                Some(false)
            },
            &mut w3,
            None,
            true,
        )
        .await
        .unwrap();
        assert!(c_fast_strict_locked.locked && !c_fast_strict_locked.uncertain);
        assert_eq!(trusted_pp_calls.load(Ordering::SeqCst), 0, "trusted strict locked check must not query lockdown");

        // 4) wda_status_with:
        //    - Touch ID locked (wda_locked=true, PasswordProtected=true) -> Locked: locked without /source;
        //    - Unlocked Notification Center (wda_locked=true, PasswordProtected=false, NC XML) -> Locked: unlocked;
        //    - Unlocked Home warms lock_state_trusted, then subsequent trusted unlocked wda_status_with makes 0
        //      lockdown queries (keeps viewer's 10 s status polling free of lockdown I/O).
        let d = crate::core::tests::test_daemon("wda-lock-check");
        let unlock = d.unlock_cfg(Some("test-ipad"));
        let m4 = MockWda::new(&[
            ready, sb, scr, ready, orient, yes, // status #1: locked via PasswordProtected=true
            ready, sb, orient, yes, sb, &nc, // status #2: unlocked NC
            ready, sb, orient, no, sb, &home, // status #3: unlocked Home -> warms lock_state_trusted
            ready, sb, orient, no, // status #4: trusted unlocked -> 0 lockdown queries
        ]);
        let mut w4 = WdaClient::new(&m4);
        let (txt_locked, data_locked) =
            ictl_l10n::scope(ictl_l10n::Lang::En, wda_status_with(async || Some(true), &mut w4, &unlock))
                .await
                .unwrap();
        assert!(txt_locked.contains("Locked: locked"), "{txt_locked}");
        assert_eq!(data_locked.locked, Some(true));
        assert!(!data_locked.possibly_locked);

        let (txt_nc, data_nc) =
            ictl_l10n::scope(ictl_l10n::Lang::En, wda_status_with(async || Some(false), &mut w4, &unlock))
                .await
                .unwrap();
        assert!(txt_nc.contains("Locked: unlocked"), "{txt_nc}");
        assert_eq!(data_nc.locked, Some(false));
        assert!(!data_nc.possibly_locked);

        let (txt_warm, data_warm) =
            ictl_l10n::scope(ictl_l10n::Lang::En, wda_status_with(async || Some(false), &mut w4, &unlock))
                .await
                .unwrap();
        assert!(txt_warm.contains("Locked: unlocked"), "{txt_warm}");
        assert_eq!(data_warm.locked, Some(false));
        assert!(w4.lock_state_trusted());

        let status_pp_calls = AtomicUsize::new(0);
        let (txt_fast, data_fast) = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            wda_status_with(
                async || {
                    status_pp_calls.fetch_add(1, Ordering::SeqCst);
                    Some(false)
                },
                &mut w4,
                &unlock,
            ),
        )
        .await
        .unwrap();
        assert!(txt_fast.contains("Locked: unlocked"), "{txt_fast}");
        assert_eq!(data_fast.locked, Some(false));
        assert_eq!(
            status_pp_calls.load(Ordering::SeqCst),
            0,
            "trusted unlocked wda_status_with must not query lockdown"
        );

        // 5) WdaLockScreen + ensure_unlocked (no passcode configured):
        //    - Touch ID locked (wda_locked=true, NC XML) with PasswordProtected=true -> refuses with NoPasscode;
        //    - Stale WDA adopted while locked (wda_locked=false, !trusted) with PasswordProtected=true -> NoPasscode;
        //    - Unlocked Notification Center (wda_locked=true, NC XML) with PasswordProtected=false -> NotLocked;
        //    - Unlocked trusted fast path skips PasswordProtected entirely (0 lockdown queries).
        let m5a = MockWda::new(&[yes, sb, &nc]);
        let mut w5a = WdaClient::new(&m5a);
        let mut s5a = WdaLockScreen::new(&mut w5a, async || Some(true));
        assert!(matches!(ictl_unlock::ensure_unlocked(&mut s5a, &unlock).await, Err(UnlockError::NoPasscode)));
        assert_eq!(m5a.calls.load(Ordering::SeqCst), 1, "PasswordProtected=true must short-circuit WDA /source");

        let m5b = MockWda::new(&[no, sb, &nc]);
        let mut w5b = WdaClient::new(&m5b);
        let mut s5b = WdaLockScreen::new(&mut w5b, async || Some(true));
        assert!(matches!(ictl_unlock::ensure_unlocked(&mut s5b, &unlock).await, Err(UnlockError::NoPasscode)));
        assert_eq!(m5b.calls.load(Ordering::SeqCst), 1, "PasswordProtected=true must short-circuit stale-WDA /source");

        let m5c = MockWda::new(&[yes, sb, &nc]);
        let mut w5c = WdaClient::new(&m5c);
        let mut s5c = WdaLockScreen::new(&mut w5c, async || Some(false));
        assert_eq!(ictl_unlock::ensure_unlocked(&mut s5c, &unlock).await.unwrap(), ictl_unlock::Outcome::NotLocked);

        // Warm lock_state_trusted on unlocked Home, then ensure_unlocked hot path must NOT query PasswordProtected.
        let m5d = MockWda::new(&[no, sb, &home, no]);
        let mut w5d = WdaClient::new(&m5d);
        assert!(!w5d.locked().await.unwrap());
        assert!(w5d.lock_state_trusted());
        let pp_calls = AtomicUsize::new(0);
        let mut s5d = WdaLockScreen::new(&mut w5d, async || {
            pp_calls.fetch_add(1, Ordering::SeqCst);
            Some(false)
        });
        assert_eq!(ictl_unlock::ensure_unlocked(&mut s5d, &unlock).await.unwrap(), ictl_unlock::Outcome::NotLocked);
        assert_eq!(pp_calls.load(Ordering::SeqCst), 0, "trusted unlocked fast path must not query lockdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_wda_lock_wiring_uses_device_passcode_locked_across_status_unlock_and_wait() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let nc_xml = include_str!("../../../ictl-ui/tests/fixtures/notification-center-ios27.xml").to_owned();
        let home_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="SpringBoard" x="0" y="0" width="768" height="1024"><XCUIElementTypeIcon type="XCUIElementTypeIcon" label="设置" x="60" y="100" width="60" height="60"/></XCUIElementTypeApplication>"#.to_owned();
        let clock_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="Clock" x="0" y="0" width="768" height="1024"><XCUIElementTypeButton type="XCUIElementTypeButton" label="闹钟" x="60" y="100" width="80" height="44"/></XCUIElementTypeApplication>"#.to_owned();

        let wda_locked = Arc::new(AtomicBool::new(false));
        let active_app = Arc::new(Mutex::new("com.apple.springboard".to_owned()));
        let source_xml = Arc::new(Mutex::new(home_xml.clone()));
        let passcode_locked = Arc::new(AtomicBool::new(false));
        let lockdown_queries = Arc::new(AtomicUsize::new(0));

        let d = crate::core::tests::test_daemon("wda-lock-wiring");
        let mux_sock = d.path().join("mux.sock");
        let listener = tokio::net::UnixListener::bind(&mux_sock).unwrap();

        let mux_task = {
            let wda_locked = wda_locked.clone();
            let active_app = active_app.clone();
            let source_xml = source_xml.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let wda_locked = wda_locked.clone();
                    let active_app = active_app.clone();
                    let source_xml = source_xml.clone();
                    tokio::spawn(async move {
                        let mut hdr = [0u8; 16];
                        if s.read_exact(&mut hdr).await.is_err() {
                            return;
                        }
                        let size = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
                        let tag = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
                        let mut req_body = vec![0u8; size.saturating_sub(16)];
                        if s.read_exact(&mut req_body).await.is_err() {
                            return;
                        }
                        let ok_plist = br#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer></dict></plist>"#;
                        let mut resp = Vec::with_capacity(16 + ok_plist.len());
                        resp.extend_from_slice(&((16 + ok_plist.len()) as u32).to_le_bytes());
                        resp.extend_from_slice(&1u32.to_le_bytes());
                        resp.extend_from_slice(&8u32.to_le_bytes());
                        resp.extend_from_slice(&tag.to_le_bytes());
                        resp.extend_from_slice(ok_plist);
                        if s.write_all(&resp).await.is_err() || s.flush().await.is_err() {
                            return;
                        }

                        // Minimal HTTP/1.1 keep-alive WDA mock server over the connected usbmuxd stream.
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 2048];
                        loop {
                            let header_end = loop {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            };
                            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                            let mut lines = head.lines();
                            let req_line = lines.next().unwrap_or("");
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET");
                            let path = parts.next().unwrap_or("/");
                            let content_len: usize = lines
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                                })
                                .unwrap_or(0);
                            while buf.len() < header_end + content_len {
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            buf.drain(..header_end + content_len);

                            let body = if path == "/status" {
                                r#"{"value":{"ready":true},"sessionId":"s1"}"#.to_owned()
                            } else if path == "/session" {
                                r#"{"value":{"sessionId":"s1"}}"#.to_owned()
                            } else if path == "/wda/activeAppInfo" {
                                let app = active_app.lock().unwrap().clone();
                                format!(r#"{{"value":{{"bundleId":{}}}}}"#, serde_json::to_string(&app).unwrap())
                            } else if path == "/wda/screen" {
                                r#"{"value":{"screenSize":{"width":768,"height":1024}}}"#.to_owned()
                            } else if path.ends_with("/orientation") {
                                r#"{"value":"LANDSCAPE"}"#.to_owned()
                            } else if path == "/wda/locked" {
                                format!(r#"{{"value":{}}}"#, wda_locked.load(Ordering::SeqCst))
                            } else if path.starts_with("/source") {
                                let xml = source_xml.lock().unwrap().clone();
                                format!(r#"{{"value":{}}}"#, serde_json::to_string(&xml).unwrap())
                            } else if path.ends_with("/appium/settings") && method == "GET" {
                                r#"{"value":{"waitForIdleTimeout":10.0,"animationCoolOffTimeout":2.0}}"#.to_owned()
                            } else if path.ends_with("/appium/settings") && method == "POST" {
                                r#"{"value":{}}"#.to_owned()
                            } else {
                                panic!("unexpected mock WDA request: {method} {path}");
                            };
                            let http = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            if s.write_all(http.as_bytes()).await.is_err() || s.flush().await.is_err() {
                                return;
                            }
                        }
                    });
                }
            })
        };

        let ep = ictl_device::Endpoint {
            udid: "TEST-IPAD-UDID".into(),
            device_id: 9,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        let device = ictl_device::Device::from_endpoint_at(
            &ep,
            ictl_device::UsbmuxdAddr::UnixSocket(mux_sock.to_string_lossy().into_owned()),
        );
        let mut lockdown_peer = device.seed_kept_lockdown_for_test();
        let lockdown_task = {
            let passcode_locked = passcode_locked.clone();
            let lockdown_queries = lockdown_queries.clone();
            tokio::spawn(async move {
                while let Ok(len) = lockdown_peer.read_u32().await {
                    let mut req = vec![0u8; len as usize];
                    if lockdown_peer.read_exact(&mut req).await.is_err() {
                        break;
                    }
                    let req_str = std::str::from_utf8(&req).unwrap_or("");
                    assert!(req_str.contains("PasswordProtected"), "unexpected lockdown request: {req_str}");
                    lockdown_queries.fetch_add(1, Ordering::SeqCst);
                    let val_tag = if passcode_locked.load(Ordering::SeqCst) { "<true/>" } else { "<false/>" };
                    let reply = format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>Value</key>{val_tag}</dict></plist>"#
                    );
                    if lockdown_peer.write_u32(reply.len() as u32).await.is_err()
                        || lockdown_peer.write_all(reply.as_bytes()).await.is_err()
                        || lockdown_peer.flush().await.is_err()
                    {
                        break;
                    }
                }
            })
        };

        let transport = DeviceTransport::new(device.usb_provider().unwrap(), ictl_wda::runner::WDA_PORT);
        let (runner, client, _) =
            ictl_wda::WdaRunner::attach(transport.clone(), Duration::from_secs(2), None).await.unwrap();

        let mut g = d.inner.lock().await;
        g.conn.set_device_for_test(Some(device));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "Lab iPad".into(),
            product_type: "iPad11,1".into(),
            product_version: "26.7.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.session.runner = Some(runner);
        g.session.wda = Some(client);

        // 1) Daemon::status cold unlocked -> warms lock_state_trusted (1 lockdown query); second unlocked status makes
        //    0 additional lockdown queries.
        let (txt1, data1) = ictl_l10n::scope(ictl_l10n::Lang::En, d.status(&mut g)).await;
        assert!(txt1.contains("Locked: unlocked"), "{txt1}");
        assert_eq!(data1.locked, Some(false));
        assert!(g.session.wda.as_ref().unwrap().lock_state_trusted());
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 1);

        let (txt2, data2) = ictl_l10n::scope(ictl_l10n::Lang::En, d.status(&mut g)).await;
        assert!(txt2.contains("Locked: unlocked"), "{txt2}");
        assert_eq!(data2.locked, Some(false));
        assert_eq!(
            lockdown_queries.load(Ordering::SeqCst),
            1,
            "trusted unlocked Daemon::status must not query lockdown"
        );

        // 2) Daemon::status on Touch ID lock screen (wda_locked=true, NC XML, PasswordProtected=true) -> Locked: locked.
        wda_locked.store(true, Ordering::SeqCst);
        passcode_locked.store(true, Ordering::SeqCst);
        *source_xml.lock().unwrap() = nc_xml.clone();
        let (txt_locked, data_locked) = ictl_l10n::scope(ictl_l10n::Lang::En, d.status(&mut g)).await;
        assert!(txt_locked.contains("Locked: locked"), "{txt_locked}");
        assert_eq!(data_locked.locked, Some(true));
        assert!(!data_locked.possibly_locked);
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 2);

        // 3) Daemon::status on unlocked Notification Center (wda_locked=true, NC XML, PasswordProtected=false) -> unlocked.
        passcode_locked.store(false, Ordering::SeqCst);
        let (txt_nc, data_nc) = ictl_l10n::scope(ictl_l10n::Lang::En, d.status(&mut g)).await;
        assert!(txt_nc.contains("Locked: unlocked"), "{txt_nc}");
        assert_eq!(data_nc.locked, Some(false));
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 3);

        // 4) Daemon::ensure_unlocked (no passcode): Touch ID locked refuses; unlocked NC passes.
        g.cache.unlocked_at = None;
        passcode_locked.store(true, Ordering::SeqCst);
        let err = ictl_l10n::scope(ictl_l10n::Lang::En, d.ensure_unlocked(&mut g)).await.unwrap_err();
        assert!(err.to_string().contains("locked"), "{err}");
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 4);

        passcode_locked.store(false, Ordering::SeqCst);
        d.ensure_unlocked(&mut g).await.unwrap();
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 5);

        // 5) Daemon::wait_for(disappeared=true) with stale WDA (!lock_state_trusted, wda_locked=false) while
        //    PasswordProtected=true and activeAppInfo still names an unlocked app: must report locked instead of
        //    falsely claiming the element disappeared.
        let (fresh_runner, fresh_client, _) =
            ictl_wda::WdaRunner::attach(transport, Duration::from_secs(2), None).await.unwrap();
        g.session.runner = Some(fresh_runner);
        g.session.wda = Some(fresh_client);
        g.cache.unlocked_at = Some(Instant::now());
        wda_locked.store(false, Ordering::SeqCst);
        *active_app.lock().unwrap() = "com.apple.mobiletimer".into();
        *source_xml.lock().unwrap() = clock_xml;
        passcode_locked.store(true, Ordering::SeqCst);

        let err_wait = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            d.wait_for(&mut g, "Target", &Default::default(), Duration::from_secs(2), true, &mut || true),
        )
        .await
        .unwrap_err();
        assert!(err_wait.to_string().contains("locked"), "{err_wait}");
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 6);

        // Once genuinely unlocked (PasswordProtected=false), wait_for confirms disappeared and warms trust,
        // so a subsequent wait_for(disappeared=true) makes 0 additional lockdown queries.
        passcode_locked.store(false, Ordering::SeqCst);
        let ok_wait = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            d.wait_for(&mut g, "Target", &Default::default(), Duration::from_secs(2), true, &mut || true),
        )
        .await
        .unwrap();
        assert!(ok_wait.contains("Target"), "{ok_wait}");
        assert!(g.session.wda.as_ref().unwrap().lock_state_trusted());
        assert_eq!(lockdown_queries.load(Ordering::SeqCst), 7);

        let ok_wait_fast = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            d.wait_for(&mut g, "Target", &Default::default(), Duration::from_secs(2), true, &mut || true),
        )
        .await
        .unwrap();
        assert!(ok_wait_fast.contains("Target"), "{ok_wait_fast}");
        assert_eq!(
            lockdown_queries.load(Ordering::SeqCst),
            7,
            "trusted unlocked Daemon::wait_for must not query lockdown"
        );

        mux_task.abort();
        lockdown_task.abort();
    }

    #[tokio::test]
    async fn status_omits_hid_fallback_hint_when_device_lacks_hid() {
        let d = crate::core::tests::test_daemon("status-hid-hint");
        let mut g = d.inner.lock().await;
        g.conn.state = crate::machine::DeviceState::WdaStarting { last_error: None };

        // iOS 26.7.3 (Route::Unavailable): must NOT append iOS 27 HID pasteboard fallback hint.
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "26.7.3".into(), ..Default::default() });
        let (txt_ios26, _) = ictl_l10n::scope(ictl_l10n::Lang::En, d.status(&mut g)).await;
        assert!(txt_ios26.contains("has no HID fallback"), "{txt_ios26}");
        assert!(
            !txt_ios26.contains("Allow Paste") && !txt_ios26.contains("pasted through the pasteboard"),
            "{txt_ios26}"
        );

        // iOS 27.2.1 forced to WDA backend (Route::Hid while WDA starting): MUST include needs_wda() hint.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::for_test(dir.path());
        cfg.ios_backend = crate::config::IosBackend::Wda;
        let d_wda = Daemon::new(cfg);
        let mut g_wda = d_wda.inner.lock().await;
        g_wda.conn.state = crate::machine::DeviceState::WdaStarting { last_error: None };
        g_wda.conn.info = Some(ictl_device::DeviceInfo { product_version: "27.2.1".into(), ..Default::default() });
        let (txt_ios27, _) = ictl_l10n::scope(ictl_l10n::Lang::En, d_wda.status(&mut g_wda)).await;
        assert!(txt_ios27.contains("Allow Paste"), "{txt_ios27}");

        // Error formatting helper obeys hid_fallback too.
        let err = WdaError::Unavailable(ictl_l10n::text!("断开了", "gone"));
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            let no_hid = wda_status_error_text(&err, false, "Daemon: Ready");
            assert!(!no_hid.contains("Allow Paste"), "{no_hid}");
            let with_hid = wda_status_error_text(&err, true, "Daemon: Ready");
            assert!(with_hid.contains("Allow Paste"), "{with_hid}");
        });
    }

    /// Folding or unfolding a foldable phone must update the recorded screen size even when HID is closed,
    /// invalidate any cached display view, and reject a stale viewer touch carrying the previous display's view token.
    #[tokio::test]
    async fn foldable_display_change_invalidates_view_and_rejects_stale_touch() {
        use ictl_device::display::{DeviceDisplay, DisplayWish};

        // Per-daemon display wish (no process-global state).
        let dir1 = tempfile::tempdir().unwrap();
        let mut cfg1 = crate::config::Config::for_test(dir1.path());
        cfg1.display = Some("2".into());
        let d_override = Daemon::new(cfg1);
        assert_eq!(d_override.display_wish(), DisplayWish::Id(2));

        let d = crate::core::tests::test_daemon("foldable-display");
        assert_eq!(d.display_wish(), DisplayWish::Auto);
        *d.test_interface_rotation.lock().unwrap() = Some(Arc::new(|| Some(Rotation::Portrait)));

        let ep = ictl_device::Endpoint {
            udid: "TEST-FOLDABLE-UDID".into(),
            device_id: 11,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        let cover_size = ScreenSize { width: 466.0, height: 678.0 };
        let inner_size = ScreenSize { width: 669.0, height: 951.0 };
        let duo = |inner_active: bool| {
            vec![
                DeviceDisplay {
                    id: 1,
                    unique_id: "987-654-321".into(),
                    active: !inner_active,
                    primary: true,
                    name: Some("Cover".into()),
                    integrated: Some(true),
                    points: Some(cover_size),
                },
                DeviceDisplay {
                    id: 2,
                    unique_id: "123-456-789".into(),
                    active: inner_active,
                    primary: false,
                    name: Some("Inner".into()),
                    integrated: Some(true),
                    points: Some(inner_size),
                },
            ]
        };

        let (mut tunnel, _peer) = ictl_device::Tunnel::for_test_duplex();
        let mut g = d.inner.lock().await;
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "Foldable".into(),
            product_type: "iPhone19,4".into(),
            product_version: "27.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.cache.unlocked_at = Some(Instant::now());

        // 1) Even with no persisted screen size yet and HID closed, refresh_active_display records the active display.
        tunnel.seed_displays_for_test(&duo(false));
        g.session.tunnel = Some(tunnel);
        assert!(d.refresh_active_display(&mut g).await);
        assert_eq!(d.screen(&mut g).await.unwrap(), cover_size);

        // Publish a cover display view token (simulating the viewer watching the cover display).
        assert!(d.update_display(&mut g, Some((cover_size, Rotation::Portrait))).await);
        let cover_view_id = g.dev.display.as_ref().unwrap().id.clone();

        // 2) Phone unfolds to inner display while rotation stays Portrait and HID is closed:
        //    a viewer touch carrying the cover display's view token must be rejected and update geometry + view token.
        g.session.tunnel.as_mut().unwrap().seed_displays_for_test(&duo(true));
        let err = d.prepare_coordinates(&mut g, Some(&cover_view_id), true).await.unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(g.persisted.screen_for(Some(&ep.udid)), Some(inner_size));
        let inner_view = g.dev.display.as_ref().expect("new display view minted");
        assert_ne!(inner_view.id, cover_view_id);
        assert_eq!((inner_view.width, inner_view.height), (inner_size.width, inner_size.height));

        // A touch with the new inner view token succeeds.
        let inner_view_id = inner_view.id.clone();
        assert_eq!(d.prepare_coordinates(&mut g, Some(&inner_view_id), true).await.unwrap(), Some(Rotation::Portrait));

        // 3) Direct record_display_size after folding back invalidates g.dev.display and updates persisted screen once.
        g.session.tunnel.as_mut().unwrap().seed_displays_for_test(&duo(false));
        assert!(d.record_display_size(&mut g).await);
        assert_eq!(g.persisted.screen_for(Some(&ep.udid)), Some(cover_size));
        assert!(g.dev.display.is_none(), "record_display_size must invalidate stale DisplayView");
        assert!(!d.record_display_size(&mut g).await, "unchanged display size is a no-op");
    }

    #[tokio::test]
    async fn wda_screenshot_reuses_sampled_and_cached_display_without_redundant_orientation_or_stale_screen() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let portrait_png = ictl_imaging::solid_png_for_test(40, 80, [10, 80, 160, 255]);
        let landscape_png = ictl_imaging::solid_png_for_test(80, 40, [20, 140, 90, 255]);
        let png_b64 = Arc::new(Mutex::new(base64::engine::general_purpose::STANDARD.encode(&portrait_png)));
        let rotation_reply = Arc::new(Mutex::new((200u16, r#"{"value":{"z":0.0}}"#.to_owned())));
        let screen_reply = Arc::new(Mutex::new(r#"{"value":{"screenSize":{"width":768,"height":1024}}}"#.to_owned()));
        let orientation_reply = Arc::new(Mutex::new(r#"{"value":"LANDSCAPE"}"#.to_owned()));
        let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let png_b64 = png_b64.clone();
            let rotation_reply = rotation_reply.clone();
            let screen_reply = screen_reply.clone();
            let orientation_reply = orientation_reply.clone();
            let seen_paths = seen_paths.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let png_b64 = png_b64.clone();
                    let rotation_reply = rotation_reply.clone();
                    let screen_reply = screen_reply.clone();
                    let orientation_reply = orientation_reply.clone();
                    let seen_paths = seen_paths.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 2048];
                        loop {
                            let header_end = loop {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            };
                            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                            let mut lines = head.lines();
                            let req_line = lines.next().unwrap_or("");
                            let mut parts = req_line.split_whitespace();
                            let _method = parts.next().unwrap_or("GET");
                            let path = parts.next().unwrap_or("/").to_owned();
                            let content_len: usize = lines
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                                })
                                .unwrap_or(0);
                            while buf.len() < header_end + content_len {
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            buf.drain(..header_end + content_len);
                            seen_paths.lock().unwrap().push(path.clone());

                            let (status, body) = if path == "/status" {
                                (200, r#"{"value":{"ready":true},"sessionId":"s1"}"#.to_owned())
                            } else if path == "/session" {
                                (200, r#"{"value":{"sessionId":"s1"}}"#.to_owned())
                            } else if path == "/screenshot" {
                                let b64 = png_b64.lock().unwrap().clone();
                                (200, format!(r#"{{"value":"{b64}"}}"#))
                            } else if path.ends_with("/rotation") {
                                rotation_reply.lock().unwrap().clone()
                            } else if path == "/wda/screen" {
                                (200, screen_reply.lock().unwrap().clone())
                            } else if path.ends_with("/orientation") {
                                (200, orientation_reply.lock().unwrap().clone())
                            } else {
                                panic!("unexpected mock WDA path: {path}");
                            };
                            let reason = if status == 200 { "OK" } else { "Not Found" };
                            let http = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            if s.write_all(http.as_bytes()).await.is_err() || s.flush().await.is_err() {
                                return;
                            }
                        }
                    });
                }
            })
        };

        let d = crate::core::tests::test_daemon("wda-screenshot-sample");
        let mut g = d.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "00008020-00BB00BB00BB00BB".into(),
            device_id: 7,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.state = crate::protocol::DeviceState::Ready;
        g.cache.unlocked_at = Some(Instant::now());
        let (runner, mut wda, _) =
            ictl_wda::WdaRunner::attach(DeviceTransport::for_test_tcp(addr), Duration::from_secs(2), None)
                .await
                .unwrap();
        wda.seed_stale_screen_for_test(ScreenSize { width: 768.0, height: 1024.0 });
        g.session.runner = Some(runner);
        g.session.wda = Some(wda);
        assert!(
            d.update_display(&mut g, Some((ScreenSize { width: 768.0, height: 1024.0 }, Rotation::Portrait))).await
        );

        // 1. Fresh WDA screenshot after idle (>60s stale screen, acting_now == false):
        //    must NOT call `/wda/screen` (allow_size_refresh = false) and must NOT call `/orientation`.
        seen_paths.lock().unwrap().clear();
        let resp = d.screenshot(&mut g, None, Duration::ZERO).await.unwrap();
        let Response::Image { geometry: Some(geo), .. } = resp else { panic!("expected image response") };
        assert_eq!((geo.point_width, geo.point_height), (768.0, 1024.0));
        {
            let paths = seen_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p == "/screenshot"), "{paths:?}");
            assert!(paths.iter().any(|p| p.ends_with("/rotation")), "{paths:?}");
            assert!(
                !paths.iter().any(|p| p == "/wda/screen"),
                "foreground screenshot must skip stale /wda/screen: {paths:?}"
            );
            assert!(
                !paths.iter().any(|p| p.ends_with("/orientation")),
                "must reuse sampled rotation instead of /orientation: {paths:?}"
            );
        }

        // 2. Fresh WDA screenshot when screen actually rotated Portrait -> LandscapeLeft (90°):
        //    measures `/wda/screen`, updates `g.dev.display`, and returns landscape points without `/orientation`.
        g.cache.unlocked_at = Some(Instant::now());
        *png_b64.lock().unwrap() = base64::engine::general_purpose::STANDARD.encode(&landscape_png);
        *rotation_reply.lock().unwrap() = (200, r#"{"value":{"z":90.0}}"#.to_owned());
        *screen_reply.lock().unwrap() = r#"{"value":{"screenSize":{"width":1024,"height":768}}}"#.to_owned();
        seen_paths.lock().unwrap().clear();
        let resp = d.screenshot(&mut g, None, Duration::ZERO).await.unwrap();
        let Response::Image { geometry: Some(geo), .. } = resp else { panic!("expected image response") };
        assert_eq!((geo.point_width, geo.point_height), (1024.0, 768.0));
        assert_eq!(g.dev.display.as_ref().map(|v| v.rotation), Some(90));
        {
            let paths = seen_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p == "/wda/screen"), "actual rotation must measure /wda/screen: {paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with("/orientation")), "must not call /orientation: {paths:?}");
        }

        // 3. Cached WDA screenshot hit with matching landscape aspect ratio: 0 WDA HTTP requests!
        g.cache.unlocked_at = Some(Instant::now());
        let (land_decoded, land_thumb) = imaging::decode_with_thumb(&landscape_png).unwrap();
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: Instant::now(),
            img: Arc::new(land_decoded),
            thumb: land_thumb,
            png_len: landscape_png.len(),
            via: "WDA",
        });
        seen_paths.lock().unwrap().clear();
        let resp = d.screenshot(&mut g, None, Duration::from_secs(2)).await.unwrap();
        let Response::Image { geometry: Some(geo), .. } = resp else { panic!("expected cached image response") };
        assert_eq!((geo.point_width, geo.point_height), (1024.0, 768.0));
        assert!(
            seen_paths.lock().unwrap().is_empty(),
            "cached WDA hit matching display aspect ratio must make 0 WDA HTTP calls: {:?}",
            seen_paths.lock().unwrap()
        );

        // 4. Cached WDA screenshot hit whose image rotated back to portrait (aspect ratio mismatch vs landscape display):
        //    resamples via `sample_display_with(false, false)` (updates display, 0 `/orientation`).
        g.cache.unlocked_at = Some(Instant::now());
        let (port_decoded, port_thumb) = imaging::decode_with_thumb(&portrait_png).unwrap();
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: Instant::now(),
            img: Arc::new(port_decoded),
            thumb: port_thumb,
            png_len: portrait_png.len(),
            via: "WDA",
        });
        *rotation_reply.lock().unwrap() = (200, r#"{"value":{"z":0.0}}"#.to_owned());
        *screen_reply.lock().unwrap() = r#"{"value":{"screenSize":{"width":768,"height":1024}}}"#.to_owned();
        seen_paths.lock().unwrap().clear();
        let resp = d.screenshot(&mut g, None, Duration::from_secs(2)).await.unwrap();
        let Response::Image { geometry: Some(geo), .. } = resp else { panic!("expected cached image response") };
        assert_eq!((geo.point_width, geo.point_height), (768.0, 1024.0));
        assert_eq!(g.dev.display.as_ref().map(|v| v.rotation), Some(0));
        {
            let paths = seen_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p.ends_with("/rotation")), "{paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with("/orientation")), "{paths:?}");
        }

        // 5. Fresh WDA screenshot when `/rotation` fails (404 unknown command):
        //    `gesture_start = false` keeps `g.dev.display` alive within `DISPLAY_SAMPLE_GRACE` (never clears it!),
        //    and missing rotation falls back to `self.screen(g)` (`/orientation`).
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.screenshot = None;
        *png_b64.lock().unwrap() = base64::engine::general_purpose::STANDARD.encode(&landscape_png);
        *rotation_reply.lock().unwrap() =
            (404, r#"{"value":{"error":"unknown command","message":"no /rotation"}}"#.to_owned());
        *orientation_reply.lock().unwrap() = r#"{"value":"LANDSCAPE"}"#.to_owned();
        let view_before = g.dev.display.clone().expect("display present before fallback");
        seen_paths.lock().unwrap().clear();
        let resp = d.screenshot(&mut g, None, Duration::ZERO).await.unwrap();
        let Response::Image { geometry: Some(geo), .. } = resp else { panic!("expected fallback image response") };
        assert_eq!((geo.point_width, geo.point_height), (1024.0, 768.0));
        assert_eq!(
            g.dev.display.as_ref().map(|v| &v.id),
            Some(&view_before.id),
            "passive screenshot sample must preserve g.dev.display during DISPLAY_SAMPLE_GRACE"
        );
        {
            let paths = seen_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p.ends_with("/orientation")), "must fall back to /orientation: {paths:?}");
        }

        // 6. Direct orientation + stale-refresh checks closing `#470` surviving mutants 1, 2, and 5:
        //    - `wda_screenshot_screen` must orient portrait `display_sample` output to landscape (1024x768), NOT 768x1024.
        //    - `cached_wda_display_screen` must orient portrait `DisplayGeometry` (768x1024, rot=90) to 1024x768.
        //    - `sample_display(g, false)` passes `allow_size_refresh = true` so idle stale screen DOES call `/wda/screen`,
        //      while `sample_display(g, true)` passes `allow_size_refresh = false` and skips `/wda/screen`.
        *rotation_reply.lock().unwrap() = (200, r#"{"value":{"z":90.0}}"#.to_owned());
        *screen_reply.lock().unwrap() = r#"{"value":{"screenSize":{"width":768,"height":1024}}}"#.to_owned();
        let (runner2, mut wda2, _) =
            ictl_wda::WdaRunner::attach(DeviceTransport::for_test_tcp(addr), Duration::from_secs(2), None)
                .await
                .unwrap();
        wda2.seed_stale_screen_for_test(ScreenSize { width: 768.0, height: 1024.0 });
        g.session.runner = Some(runner2);
        g.session.wda = Some(wda2);
        assert!(
            d.update_display(&mut g, Some((ScreenSize { width: 768.0, height: 1024.0 }, Rotation::TopToRight))).await
        );
        let oriented = d.wda_screenshot_screen(&mut g).await.unwrap();
        assert_eq!(
            oriented,
            ScreenSize { width: 1024.0, height: 768.0 },
            "wda_screenshot_screen must orient portrait size by landscape rotation"
        );

        let land_view =
            crate::protocol::DisplayGeometry { id: "v-land".into(), width: 768.0, height: 1024.0, rotation: 90 };
        assert_eq!(
            cached_wda_display_screen(Some(&land_view), (80, 40)),
            Some(ScreenSize { width: 1024.0, height: 768.0 }),
            "cached_wda_display_screen must orient portrait DisplayGeometry to landscape"
        );
        assert_eq!(
            cached_wda_display_screen(Some(&land_view), (40, 80)),
            None,
            "aspect ratio mismatch must return None"
        );
        assert_eq!(
            cached_wda_display_screen(Some(&land_view), (64, 64)),
            Some(ScreenSize { width: 1024.0, height: 768.0 }),
            "square image must accept and orient cached geometry"
        );

        // `sample_display(g, false)` with stale screen and idle daemon MUST trigger `/wda/screen`.
        g.session.wda.as_mut().unwrap().seed_stale_screen_for_test(ScreenSize { width: 768.0, height: 1024.0 });
        seen_paths.lock().unwrap().clear();
        let (rot, _) = d.sample_display(&mut g, false).await;
        assert_eq!(rot, Some(Rotation::TopToRight));
        assert!(
            seen_paths.lock().unwrap().iter().any(|p| p == "/wda/screen"),
            "passive sample_display(false) must allow stale /wda/screen refresh when idle: {:?}",
            seen_paths.lock().unwrap()
        );

        // `sample_display(g, true)` (gesture start) with stale screen must NOT trigger `/wda/screen`.
        g.session.wda.as_mut().unwrap().seed_stale_screen_for_test(ScreenSize { width: 768.0, height: 1024.0 });
        seen_paths.lock().unwrap().clear();
        let (rot, _) = d.sample_display(&mut g, true).await;
        assert_eq!(rot, Some(Rotation::TopToRight));
        assert!(
            !seen_paths.lock().unwrap().iter().any(|p| p == "/wda/screen"),
            "gesture-start sample_display(true) must never trigger stale /wda/screen refresh: {:?}",
            seen_paths.lock().unwrap()
        );

        server.abort();
    }

    #[tokio::test]
    async fn last_tap_lifecycle_screenshot_overlays_and_foreground_app_via_dispatch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let png = imaging::solid_png_for_test(430, 932, [40, 80, 120, 255]);
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let active_bundle = Arc::new(std::sync::Mutex::new("com.apple.Preferences".to_owned()));
        let active_bundle_srv = Arc::clone(&active_bundle);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let png_b64 = png_b64.clone();
                let active_bundle_srv = Arc::clone(&active_bundle_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                            match s.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let first = head.lines().next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        let content_len: usize = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + content_len {
                            match s.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        buf.drain(..header_end + content_len);
                        let body = if path == "/status" {
                            r#"{"value":{"ready":true},"sessionId":"sid-1"}"#.to_owned()
                        } else if path == "/session" && method == "POST" {
                            r#"{"value":{"sessionId":"sid-1"}}"#.to_owned()
                        } else if path.ends_with("/wda/locked") {
                            r#"{"value":false}"#.to_owned()
                        } else if path.ends_with("/wda/screen") {
                            r#"{"value":{"screenSize":{"width":430,"height":932}}}"#.to_owned()
                        } else if path.ends_with("/rotation") {
                            r#"{"value":{"z":0.0}}"#.to_owned()
                        } else if path.ends_with("/orientation") {
                            r#"{"value":"PORTRAIT"}"#.to_owned()
                        } else if path.ends_with("/screenshot") {
                            format!(r#"{{"value":"{png_b64}"}}"#)
                        } else if path.ends_with("/wda/activeAppInfo") {
                            let bid = active_bundle_srv.lock().unwrap().clone();
                            format!(r#"{{"value":{{"bundleId":"{bid}","pid":100}}}}"#)
                        } else if path.ends_with("/alert/text") {
                            r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_owned()
                        } else {
                            r#"{"value":null}"#.to_owned()
                        };
                        let status = if path.ends_with("/alert/text") { "404 Not Found" } else { "200 OK" };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if s.write_all(resp.as_bytes()).await.is_err() || s.flush().await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let d = crate::core::tests::test_daemon("last-tap-overlay-fg");
        let (runner, wda, _) =
            ictl_wda::WdaRunner::attach(DeviceTransport::for_test_tcp(addr), Duration::from_secs(2), None)
                .await
                .unwrap();
        {
            let mut g = d.inner.lock().await;
            let ep = ictl_device::Endpoint {
                udid: "00008020-00CC00CC00CC00CC".into(),
                device_id: 9,
                link: ictl_device::Link::Usb,
                network_address: None,
            };
            g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
            g.conn.state = crate::protocol::DeviceState::Ready;
            g.session.runner = Some(runner);
            g.session.wda = Some(wda);
            g.cache.unlocked_at = Some(Instant::now());
        }

        // 1. ForegroundApp returns current active bundle ID; empty bundle fails closed.
        let resp =
            d.handle(crate::protocol::Request::ForegroundApp, Instant::now(), crate::core::CallCtx::default()).await;
        assert!(matches!(&resp, Response::Text { text, .. } if text == "com.apple.Preferences"), "{resp:?}");
        *active_bundle.lock().unwrap() = String::new();
        let err =
            d.handle(crate::protocol::Request::ForegroundApp, Instant::now(), crate::core::CallCtx::default()).await;
        assert!(matches!(err, Response::Error { .. }), "empty foreground must error: {err:?}");
        *active_bundle.lock().unwrap() = "com.apple.Preferences".to_owned();

        // 2. Tap records last_tap; Screenshot with mark_last_tap + grid notes both in caption and preserves geometry.
        let tap_resp = d
            .handle(
                crate::protocol::Request::Tap { x: 120.0, y: 340.0, count: 1 },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(tap_resp, Response::Text { .. }), "{tap_resp:?}");
        assert_eq!(d.inner.lock().await.cache.last_tap, Some((120.0, 340.0)));

        let shot = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            d.handle(
                crate::protocol::Request::Screenshot { region: None, max_age_ms: 0, grid: true, mark_last_tap: true },
                Instant::now(),
                crate::core::CallCtx::default(),
            ),
        )
        .await;
        let Response::Image { caption, geometry: Some(geo), .. } = shot else { panic!("expected image: {shot:?}") };
        assert_eq!((geo.width, geo.height), (430, 932));
        assert!(caption.contains("50 pt grid"), "{caption}");
        assert!(caption.contains("last tap (120,340)"), "{caption}");

        // Default screenshot (grid=false, mark_last_tap=false) omits overlay notes.
        let plain = ictl_l10n::scope(
            ictl_l10n::Lang::En,
            d.handle(
                crate::protocol::Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false },
                Instant::now(),
                crate::core::CallCtx::default(),
            ),
        )
        .await;
        let Response::Image { caption: plain_cap, .. } = plain else { panic!("expected image: {plain:?}") };
        assert!(!plain_cap.contains("grid") && !plain_cap.contains("last tap"), "{plain_cap}");

        // 3. LongPress and TapSequence update last_tap; expect_app rejects mismatched foreground under lock;
        //    TerminateApp, locked_now, and cache reset clear last_tap.
        let lp = d
            .handle(
                crate::protocol::Request::LongPress { x: 200.0, y: 500.0, seconds: 0.5 },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(lp, Response::Text { .. }), "{lp:?}");
        assert_eq!(d.inner.lock().await.cache.last_tap, Some((200.0, 500.0)));

        let seq = d
            .handle(
                crate::protocol::Request::TapSequence { points: vec![(10.0, 20.0), (88.0, 99.0)] },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(seq, Response::Text { .. }), "{seq:?}");
        assert_eq!(d.inner.lock().await.cache.last_tap, Some((88.0, 99.0)), "TapSequence must record final point");

        // Under-lock expect_app mismatch rejects tap with Delivery::NotSent and preserves last_tap.
        *active_bundle.lock().unwrap() = "com.apple.mobilesafari".to_owned();
        let rejected = d
            .handle(
                crate::protocol::Request::Tap { x: 300.0, y: 400.0, count: 1 },
                Instant::now(),
                crate::core::CallCtx { expect_app: Some("com.apple.Preferences".into()), ..Default::default() },
            )
            .await;
        assert!(
            matches!(
                &rejected,
                Response::Error {
                    message,
                    failure: Some(crate::protocol::ActionFailure {
                        delivery: Delivery::NotSent,
                        stage: FailureStage::Preflight,
                    }),
                    ..
                } if message.contains("com.apple.mobilesafari") && message.contains("com.apple.Preferences")
            ),
            "expect_app mismatch must reject preflight under lock: {rejected:?}"
        );
        assert_eq!(d.inner.lock().await.cache.last_tap, Some((88.0, 99.0)), "rejected tap must not overwrite last_tap");
        *active_bundle.lock().unwrap() = "com.apple.Preferences".to_owned();

        let term = d
            .handle(
                crate::protocol::Request::TerminateApp { app: "com.apple.Preferences".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(term, Response::Text { .. }), "{term:?}");
        assert_eq!(d.inner.lock().await.cache.last_tap, None, "TerminateApp must clear last_tap");

        // Re-record and verify locked_now clears last_tap.
        {
            let mut g = d.inner.lock().await;
            g.cache.last_tap = Some((50.0, 60.0));
            d.locked_now(&mut g).unwrap();
            assert_eq!(g.cache.last_tap, None, "lock screen must clear last_tap");
            g.cache.last_tap = Some((50.0, 60.0));
            g.cache.reset();
            assert_eq!(g.cache.last_tap, None, "cache reset / device switch must clear last_tap");
        }

        server.abort();
    }
}
