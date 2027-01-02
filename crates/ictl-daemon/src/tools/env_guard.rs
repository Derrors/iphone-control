//! Real-device environment guards (`1E`):
//! - `call_guard` (`IPHONE_CONTROL_CALL_GUARD`): detects incoming/active calls (`com.apple.InCallService` or paired
//!   top incoming-call banner controls), blocks device actions preflight (`Delivery::NotSent`), pauses active AI tasks
//!   atomically (`Task::pause_by_system`), and pushes a PII-free `Event::CallPaused`.
//! - `banner_guard` (`IPHONE_CONTROL_BANNER_GUARD`): blocks or automatically swipes away top push notification banners
//!   when a coordinate or element tap lands in the top 30% hot zone (zero extra RTT for middle/lower screen taps;
//!   `Swipe` inspects `from` only).
//! - `wait_auth` (`Request::WaitAuth` / `iphone_wait_auth`): off-lock human-in-the-loop authentication handoff that
//!   closes idle HID sessions, sends redacted `Event::AuthRequired`, tolerates `Takeover`/`Paused`, wakes immediately
//!   on `stop`/`say`/`ctx.gone`, respects `1A` privacy isolation, and refreshes `screen_gen` + `Task::observed()`.

use std::time::{Duration, Instant};

use ictl_device::ScreenSize;
use ictl_tasks::{Task, TaskPermit, TaskWaitState};
use ictl_ui::{Element, Rect, Tree};
use ictl_wda::client::SPRINGBOARD;

use crate::config::BannerGuardMode;
use crate::core::{Daemon, Inner, Route, close_hid};
use crate::error::Error;
use crate::notify::Event;
use crate::protocol::{Delivery, FailureStage, Request, Response, TouchPhase};

use super::privacy::{classify_ax_secret_input, contains_rect};

/// iOS phone call / incoming-call UI process bundle ID.
pub(crate) const INCALL_SERVICE_BUNDLE: &str = "com.apple.InCallService";
/// iOS system biometric / passcode authentication UI process bundle ID.
pub(crate) const CORE_AUTH_UI_BUNDLE: &str = "com.apple.CoreAuthUI";
/// Top screen height fraction checked by `banner_guard` and Condition B native overlay probes.
pub(crate) const TOP_GUARD_ZONE_RATIO: f64 = 0.30;
/// Bounded timeout for lightweight Native SpringBoard overlay probes shared by `call_guard` and `banner_guard`.
pub(crate) const OVERLAY_PROBE_BUDGET: Duration = Duration::from_millis(400);
/// Maximum age of a post-action cached tree (`g.cache.elements`) reused at zero RTT by `call_guard` / `banner_guard`.
pub(crate) const GUARD_CACHE_MAX_AGE: Duration = Duration::from_millis(500);
/// Settle pause after `BannerGuardMode::Dismiss` swipes a banner upward before rechecking overlays.
pub(crate) const BANNER_DISMISS_SETTLE: Duration = Duration::from_millis(350);
/// Default poll interval for `Request::WaitAuth`.
pub(crate) const WAIT_AUTH_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Per-lock-iteration probe cache shared across `call_guard`, `scope_recheck`, `check_expected_app`,
/// `check_privacy_gate`, and `banner_guard` so one `Lane::Device` lock hold avoids duplicate RTTs.
#[derive(Default)]
pub(crate) struct LockProbeCache {
    /// Live foreground app bundle ID resolved during this lock hold (never populated from stale element caches).
    pub foreground_live: Option<String>,
    /// Shared SpringBoard overlay / fresh tree snapshot: `(tree, overlays_only, springboard_front)`.
    pub overlay: Option<(Tree, bool, bool)>,
}

/// Outcome of running `call_guard` (Condition B) + `banner_guard` on a resolved `TapElement` target point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapElementGuardOutcome {
    /// Safe to continue to `sensitive_guard` and tap.
    Clean,
    /// A top notification banner was swiped away (`BannerGuardMode::Dismiss`); caller must re-read the screen and
    /// re-locate the element once before tapping.
    Dismissed,
}

/// Returns `true` when `bundle` is Apple's incoming/active call UI (`com.apple.InCallService`).
pub(crate) fn is_incall_bundle(bundle: &str) -> bool {
    bundle.trim().eq_ignore_ascii_case(INCALL_SERVICE_BUNDLE)
}

/// Returns `true` when `bundle` is Apple's system authentication UI (`com.apple.CoreAuthUI`).
pub(crate) fn is_core_auth_bundle(bundle: &str) -> bool {
    bundle.trim().eq_ignore_ascii_case(CORE_AUTH_UI_BUNDLE)
}

/// Callers exempted from `call_guard` and `banner_guard`: human supervisor (`Takeover`) and watched/background viewer
/// actions without a task token.
pub(crate) fn env_guard_exempt(admission: &TaskPermit, watched: bool, background: bool) -> bool {
    admission.is_supervisor() || (admission.is_free() && (watched || background))
}

/// Requests subject to `call_guard` in `Lane::Device`: all device actions except `Touch { phase: Up }` (escape hatch
/// so a held finger can always be released).
pub(crate) fn req_subject_to_call_guard(req: &Request) -> bool {
    req.is_device_action() && !matches!(req, Request::Touch { phase: TouchPhase::Up, .. })
}

/// Coordinate points checked by `banner_guard` (and Condition B top-zone overlay probes) in `Lane::Device`.
///
/// Strictly aligns with `check_sensitive_coords`: `Swipe` checks **only** `from` (iOS binds touch targets on
/// touch-down, so scrolling upward from the lower screen toward `to_y < 0.30 * sh` never hits a top banner).
/// For [`Request::Pinch`], prefer [`req_banner_points_with_screen`] so both starting fingers and the full rotated
/// trajectory are checked against the top 30% banner zone.
pub(crate) fn req_banner_points(req: &Request) -> Vec<(f64, f64)> {
    match req {
        Request::Tap { x, y, .. }
        | Request::LongPress { x, y, .. }
        | Request::Touch { phase: TouchPhase::Down, x, y }
        | Request::Pinch { x, y, .. } => vec![(*x, *y)],
        Request::Swipe { from, .. } => vec![*from],
        Request::TapSequence { points } => points.clone(),
        _ => Vec::new(),
    }
}

/// Screen-aware version of [`req_banner_points`]: for [`Request::Pinch`], expands into [`ictl_protocol::PinchPlan::guard_points`]
/// (center + both starting fingers + every sampled point along the pinch/rotation trajectory).
pub(crate) fn req_banner_points_with_screen(req: &Request, screen: ScreenSize) -> Vec<(f64, f64)> {
    if let Request::Pinch { x, y, scale, rotation_deg, duration_ms } = req {
        return match ictl_protocol::PinchPlan::compute((*x, *y), screen, *scale, *rotation_deg, *duration_ms) {
            Ok(plan) => plan.guard_points(),
            Err(_) => vec![(*x, *y)],
        };
    }
    req_banner_points(req)
}

fn is_excluded_banner_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Alert"
            | "Dialog"
            | "Sheet"
            | "Popover"
            | "NavigationBar"
            | "TabBar"
            | "SearchField"
            | "StatusBar"
            | "Toolbar"
            | "Keyboard"
            | "Key"
            | "Icon"
    )
}

fn is_scrollable_container_kind(kind: &str) -> bool {
    matches!(kind, "ScrollView" | "Table" | "CollectionView" | "Outline" | "WebView")
}

fn is_banner_identifier(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("notification") || l.contains("shortlook") || l.contains("bulletin") || l.contains("banner")
}

fn has_notification_text_cue(s: &str) -> bool {
    let lower = s.to_lowercase();
    lower.contains("通知")
        || lower.contains("notification")
        || lower.contains("刚刚")
        || lower.contains("分钟前")
        || lower.contains("小时前")
        || lower.contains("m ago")
        || lower.contains("h ago")
        || lower.contains("s ago")
        || lower.ends_with(", now")
        || lower.ends_with(" now")
        || lower.contains("· now")
}

fn is_call_accept_label(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 24 {
        return false;
    }
    let lower = trimmed.to_lowercase();
    matches!(
        lower.as_str(),
        "接听" | "接受" | "语音接听" | "视频接听" | "accept" | "answer" | "accept audio" | "accept video"
    ) || lower.starts_with("接听")
        || lower.starts_with("accept ")
        || lower.starts_with("answer ")
}

fn is_call_decline_label(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 24 {
        return false;
    }
    let lower = trimmed.to_lowercase();
    matches!(
        lower.as_str(),
        "拒绝" | "挂断" | "忽略" | "decline" | "ignore" | "hang up" | "decline call" | "end & accept"
    ) || lower.starts_with("拒绝")
        || lower.starts_with("挂断")
        || lower.starts_with("decline ")
        || lower.starts_with("ignore ")
}

fn element_matches_call_control(el: &Element, pred: fn(&str) -> bool) -> bool {
    if is_excluded_banner_kind(&el.kind) {
        return false;
    }
    pred(&el.label) || pred(&el.name)
}

/// High-confidence Condition B detector for an incoming-call banner hovering at the top of an app or the SpringBoard
/// Home Screen: requires BOTH an accept control (`接听`/`接受`/`Accept`/`Answer`) AND a decline control
/// (`拒绝`/`挂断`/`Decline`/`Ignore`) in the top 30% band within the same vertical banner strip, while excluding
/// system modals (`Alert`/`Dialog`/`Sheet`), Home icons (`Icon`), navigation/status bars, and scrollable list rows
/// (e.g. Spotlight results).
pub(crate) fn detect_incoming_call_banner(tree: &Tree) -> bool {
    let (sw, sh) = tree.screen.map(|s| (s.width, s.height)).unwrap_or((390.0, 844.0));
    if sw <= 0.0 || sh <= 0.0 {
        return false;
    }
    let top_limit = TOP_GUARD_ZONE_RATIO * sh;
    let bottom_limit = 0.38 * sh;
    let max_vertical_gap = 0.16 * sh;

    let mut accepts: Vec<(usize, Rect)> = Vec::new();
    let mut declines: Vec<(usize, Rect)> = Vec::new();
    for (idx, el) in tree.elements.iter().enumerate() {
        let r = el.visible;
        if r.w <= 0.0 || r.h <= 0.0 || r.y >= top_limit || r.y + r.h > bottom_limit {
            continue;
        }
        if enclosed_by_excluded_container(el, tree) || enclosed_by_scrollable(el, tree) {
            continue;
        }
        if element_matches_call_control(el, is_call_accept_label) {
            accepts.push((idx, r));
        }
        if element_matches_call_control(el, is_call_decline_label) {
            declines.push((idx, r));
        }
    }
    for &(ai, ar) in &accepts {
        for &(di, dr) in &declines {
            if ai != di && (ar.y - dr.y).abs() <= max_vertical_gap {
                return true;
            }
        }
    }
    false
}

fn enclosed_by_excluded_container(el: &Element, tree: &Tree) -> bool {
    tree.containers()
        .iter()
        .chain(tree.anchors().iter())
        .any(|c| !std::ptr::eq(c, el) && is_excluded_banner_kind(&c.kind) && contains_rect(c.visible, el.visible))
}

fn enclosed_by_scrollable(el: &Element, tree: &Tree) -> bool {
    tree.containers()
        .iter()
        .chain(tree.anchors().iter())
        .any(|c| !std::ptr::eq(c, el) && is_scrollable_container_kind(&c.kind) && contains_rect(c.visible, el.visible))
}

fn expand_banner_container(el: &Element, tree: &Tree, sw: f64, sh: f64, screen_area: f64) -> (Rect, bool) {
    let mut best = el.visible;
    let el_area = (el.visible.w * el.visible.h).max(0.0);
    let mut best_area = el_area;
    let mut found_container = false;
    let mut container_has_ident = false;

    for c in tree.containers().iter().chain(tree.anchors().iter()).chain(tree.elements.iter()) {
        if std::ptr::eq(c, el) || is_excluded_banner_kind(&c.kind) || is_scrollable_container_kind(&c.kind) {
            continue;
        }
        let r = c.visible;
        let area = r.w * r.h;
        if r.w <= 0.0 || r.h <= 0.0 || area <= el_area + 1.0 {
            continue;
        }
        if r.y >= 0.26 * sh || r.h >= 0.28 * sh || area >= 0.35 * screen_area || r.w > sw + 2.0 {
            continue;
        }
        if !contains_rect(r, el.visible) {
            continue;
        }
        let has_id = is_banner_identifier(&c.name) || is_banner_identifier(&c.label);
        if !found_container || (has_id && !container_has_ident) || (has_id == container_has_ident && area < best_area) {
            best = r;
            best_area = area;
            found_container = true;
            container_has_ident = has_id;
        }
    }
    (best, container_has_ident)
}

fn is_valid_banner_geometry(r: Rect, sw: f64, sh: f64) -> bool {
    r.y < 0.26 * sh && r.h >= 24.0 && r.h < 0.28 * sh && r.w >= 0.45 * sw
}

fn push_dedup_rect(out: &mut Vec<Rect>, r: Rect) {
    if r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    if out.iter().any(|existing| contains_rect(*existing, r)) {
        return;
    }
    out.retain(|existing| !contains_rect(r, *existing));
    out.push(r);
}

/// Pure detector for top push notification banner rectangles (`1E` §3.3).
///
/// Explicitly excludes system modals (`Alert`, `Dialog`, `Sheet`, `Popover`), navigation/tab/status/tool bars,
/// search fields, keyboard keys, and icons, and never classifies ordinary multi-line app cells or scrollable list
/// rows as top banners. All geometry checks use the oriented logical `(sw, sh)` stored on `tree.screen`.
pub(crate) fn detect_top_banner_rects(tree: &Tree, overlays_only: bool, springboard_front: bool) -> Vec<Rect> {
    let (sw, sh) = tree.screen.map(|s| (s.width, s.height)).unwrap_or((390.0, 844.0));
    if sw <= 0.0 || sh <= 0.0 {
        return Vec::new();
    }
    let screen_area = sw * sh;
    let mut rects = Vec::new();

    for el in tree.elements.iter().chain(tree.containers().iter()) {
        if is_excluded_banner_kind(&el.kind) || is_scrollable_container_kind(&el.kind) {
            continue;
        }
        if el.visible.w <= 0.0 || el.visible.h <= 0.0 || el.visible.y >= 0.28 * sh {
            continue;
        }
        if enclosed_by_excluded_container(el, tree) {
            continue;
        }
        let (expanded, container_ident) = expand_banner_container(el, tree, sw, sh, screen_area);
        if !is_valid_banner_geometry(expanded, sw, sh) {
            continue;
        }
        let self_ident = is_banner_identifier(&el.name) || is_banner_identifier(&el.label);
        let has_ident = self_ident || container_ident;
        let has_text = !el.label.trim().is_empty() || !el.name.trim().is_empty() || !el.value.trim().is_empty();
        let has_cue = has_notification_text_cue(&el.label)
            || has_notification_text_cue(&el.name)
            || has_notification_text_cue(&el.value);

        let confirmed = if overlays_only && !springboard_front {
            // Native SpringBoard overlay over another foreground app: excluded modals/status bars are already filtered,
            // so a wide top card carrying text or banner traits is a floating notification banner.
            has_ident || has_cue || has_text
        } else if springboard_front {
            // Home / Lock Screen: require explicit notification banner identifier so Home widgets/clocks never trip.
            has_ident
        } else {
            // Full app tree (warm cache or WDA): require explicit banner identifier, OR explicit notification cue
            // outside any scrollable list/table/collection view.
            has_ident || (has_cue && !enclosed_by_scrollable(el, tree))
        };

        if confirmed {
            push_dedup_rect(&mut rects, expanded);
        }
    }
    rects
}

/// Returns the first detected top banner rectangle covering `(x, y)`.
pub(crate) fn point_hits_banner(banners: &[Rect], x: f64, y: f64) -> Option<Rect> {
    banners.iter().copied().find(|r| x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h)
}

/// Computes the fast upward dismiss gesture `(from, to)` for a detected top notification banner.
pub(crate) fn banner_dismiss_stroke(rect: Rect) -> ((f64, f64), (f64, f64)) {
    let cx = rect.x + rect.w * 0.5;
    let from_y = (rect.y + rect.h - 6.0).max(rect.y + 8.0);
    ((cx, from_y), (cx, 4.0))
}

/// Returns `true` when `tree` displays an active system authentication prompt (Face ID / Touch ID / Apple Pay /
/// Passcode sheet), ignoring ordinary scrollable Settings cells such as `"面容 ID 与密码"`.
pub(crate) fn is_system_auth_overlay(tree: &Tree, overlays_only: bool) -> bool {
    let has_auth_cue = |s: &str| {
        let lower = s.to_lowercase();
        lower.contains("coreauthui")
            || lower.contains("lauipasscode")
            || lower.contains("face id")
            || lower.contains("touch id")
            || lower.contains("面容 id")
            || lower.contains("面容id")
            || lower.contains("触控 id")
            || lower.contains("触控id")
            || lower.contains("enter passcode")
            || lower.contains("使用密码")
            || lower.contains("double click to pay")
            || lower.contains("按两下侧边按钮")
            || lower.contains("apple pay")
    };
    for el in tree.elements.iter().chain(tree.containers().iter()) {
        if !has_auth_cue(&el.label) && !has_auth_cue(&el.name) && !has_auth_cue(&el.value) {
            continue;
        }
        let is_modal = matches!(el.kind.as_str(), "Alert" | "Sheet" | "Dialog" | "Popover")
            || enclosed_by_excluded_container(el, tree);
        if overlays_only || is_modal || !enclosed_by_scrollable(el, tree) {
            return true;
        }
    }
    false
}

fn is_springboard_tree(tree: &Tree, g: &Inner) -> bool {
    tree.app_bundle.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(SPRINGBOARD))
        || tree.app_pid.and_then(|pid| g.dev.bundles.get(pid)).is_some_and(|b| b.eq_ignore_ascii_case(SPRINGBOARD))
}

fn fresh_guard_cache(g: &Inner) -> Option<(Tree, bool)> {
    let (at, tree) = g.cache.elements.as_ref()?;
    if at.elapsed() > GUARD_CACHE_MAX_AGE || tree.incomplete {
        return None;
    }
    if g.cache.acted_at.is_some_and(|acted| *at < acted) {
        return None;
    }
    Some((tree.clone(), is_springboard_tree(tree, g)))
}

fn banner_blocked_text() -> String {
    ictl_l10n::trf!(
        "屏幕顶部有通知横幅遮挡，已阻止本次点击以防误触；请稍候其自动收起，或设置 {}=dismiss 自动上滑收起",
        "A top notification banner covers the target point; action was blocked to prevent accidental taps. Wait for it to clear or set {}=dismiss to swipe it away automatically",
        ictl_protocol::env::BANNER_GUARD
    )
}

fn banner_dismiss_failed_text(why: &str) -> String {
    ictl_l10n::trf!(
        "已尝试上滑收起顶部通知横幅但失败（{why}）；原目标操作未发送，请重新查看屏幕后再试",
        "Attempted to swipe away the top notification banner but failed ({why}); the original target action was not sent — inspect the screen again first"
    )
}

fn banner_dismiss_app_changed_text() -> String {
    ictl_l10n::tr!(
        "上滑收起顶部通知横幅后前台应用发生变化，原目标操作未发送，请重新查看屏幕后再试",
        "Foreground app changed while dismissing the top notification banner; the original target action was not sent — inspect the screen again first"
    )
    .to_owned()
}

/// Returns `true` when `tree` displays lock-screen indicators (matching [`ictl_ui::cover_sheet`]'s `Locked` cues),
/// used by `banner_guard` to avoid blocking or swiping lock-screen notification cards before `ensure_unlocked`.
pub(crate) fn tree_looks_locked(tree: &Tree) -> bool {
    tree.locked_cover || ictl_ui::passcode_field(&tree.elements).is_some()
}

/// Returns `true` when `Request::WaitAuth` Phase 1 should release an open native HID session so iOS shows the
/// software keyboard and Face ID prompt without disrupting any active screen viewer.
pub(crate) fn should_release_hid_for_wait_auth(is_native: bool, screen_viewers: usize, hid_open: bool) -> bool {
    is_native && screen_viewers == 0 && hid_open
}

fn banner_dismiss_fg_unreadable_text() -> String {
    ictl_l10n::tr!(
        "上滑收起顶部通知横幅后无法确认当前前台应用，原目标操作未发送，请重新查看屏幕后再试",
        "Could not verify the foreground app after dismissing the top notification banner; the original target action was not sent — inspect the screen again first"
    )
    .to_owned()
}

fn banner_dismiss_recheck_unreadable_text() -> String {
    ictl_l10n::tr!(
        "上滑收起顶部通知横幅后无法重新检查顶部浮层，原目标操作未发送，请重新查看屏幕后再试",
        "Could not recheck top overlays after dismissing the top notification banner; the original target action was not sent — inspect the screen again first"
    )
    .to_owned()
}

fn banner_dismiss_still_covered_text() -> String {
    ictl_l10n::tr!(
        "已尝试上滑收起顶部通知横幅，但横幅仍在遮挡目标区域；原目标操作未发送，请重新查看屏幕后再试",
        "Attempted to swipe away the top notification banner, but it still covers the target area; the original target action was not sent — inspect the screen again first"
    )
    .to_owned()
}

fn wait_auth_shutdown_refusal() -> Response {
    Response::error(ictl_l10n::tr!(
        "守护进程正在停止，停止等待人工认证",
        "Daemon is stopping; stopped waiting for manual authentication"
    ))
    .with_failure(Delivery::NotSent, FailureStage::Preflight)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthFingerprint {
    foreground: String,
    elements: Vec<(String, String)>,
}

struct AuthProbe {
    lock_known: bool,
    screen_readable: bool,
    locked: bool,
    in_auth: bool,
    in_unapproved_protected: bool,
    fg_bundle: String,
    secret_field: bool,
    loading: bool,
    expect_matched: bool,
    fingerprint: AuthFingerprint,
}

fn tree_fingerprint(fg: &str, tree: &Tree) -> AuthFingerprint {
    let elements = tree
        .elements
        .iter()
        .take(16)
        .map(|e| {
            let text = if !e.label.is_empty() {
                e.label.clone()
            } else if !e.name.is_empty() {
                e.name.clone()
            } else {
                e.value.clone()
            };
            (e.kind.clone(), text)
        })
        .collect();
    AuthFingerprint { foreground: fg.to_ascii_lowercase(), elements }
}

impl Daemon {
    /// Resolves and caches the live foreground app bundle ID within one `Lane::Device` lock acquisition.
    pub(crate) async fn live_foreground_cached(&self, g: &mut Inner, probe: &mut LockProbeCache) -> Option<String> {
        if let Some(fg) = probe.foreground_live.as_ref() {
            return Some(fg.clone());
        }
        let fg = self.foreground_app_now(g).await.ok().filter(|s| !s.trim().is_empty())?;
        probe.foreground_live = Some(fg.clone());
        Some(fg)
    }

    /// Best-effort oriented screen height without triggering unnecessary device RTTs.
    pub(crate) async fn oriented_screen_size(&self, g: &mut Inner, probe: &LockProbeCache) -> ScreenSize {
        if let Some((t, _, _)) = probe.overlay.as_ref()
            && let Some(s) = t.screen
            && s.width > 0.0
            && s.height > 0.0
        {
            return s;
        }
        if let Some((_, t)) = g.cache.elements.as_ref()
            && let Some(s) = t.screen
            && s.width > 0.0
            && s.height > 0.0
        {
            return s;
        }
        if let Some(s) = g.persisted.screen_for(g.conn.device().map(|d| d.udid.as_str()))
            && s.width > 0.0
            && s.height > 0.0
        {
            let landscape = g.dev.last_rotation().is_some_and(|(_, r)| r.is_landscape());
            return if landscape { ScreenSize { width: s.height, height: s.width } } else { s };
        }
        if let Ok(s) = self.screen(g).await
            && s.width > 0.0
            && s.height > 0.0
        {
            return s;
        }
        ScreenSize { width: 390.0, height: 844.0 }
    }

    /// Triggers the `call_guard` enforcement path: pauses an active AI task atomically (`Task::pause_by_system`),
    /// emits a PII-free `Event::CallPaused` notification, and returns a `Delivery::NotSent` preflight refusal.
    pub(crate) fn trigger_call_guard(&self, g: &mut Inner, task: Option<&Task>, is_banner: bool) -> Response {
        let title = if let Some(t) = task {
            t.pause_by_system("call_guard");
            t.title().to_owned()
        } else {
            ictl_l10n::tr!("独立操作", "Standalone action").into()
        };
        self.notify(g, Event::CallPaused { title });
        let msg = if task.is_some() {
            if is_banner {
                ictl_l10n::tr!(
                    "检测到顶部来电横幅，已自动暂停当前 AI 任务并拒绝本次操作（未发送），避免误点接听/挂断；请等通话结束后在控制台恢复任务",
                    "Detected a top incoming-call banner; paused the active AI task and blocked this action (not sent) to avoid accidental taps. Resume the task in the viewer after the call"
                )
            } else {
                ictl_l10n::tr!(
                    "检测到手机正在来电或通话中（InCallService），已自动暂停当前 AI 任务并拒绝本次操作（未发送）；请等通话结束后在控制台恢复任务",
                    "Detected an incoming or active phone call (InCallService); paused the active AI task and blocked this action (not sent). Resume the task in the viewer after the call"
                )
            }
        } else if is_banner {
            ictl_l10n::tr!(
                "检测到顶部来电横幅，已拒绝本次操作（未发送），避免误点接听/挂断；请等通话结束后再试",
                "Detected a top incoming-call banner; action was blocked (not sent) to avoid accidental taps. Try again after the call"
            )
        } else {
            ictl_l10n::tr!(
                "检测到手机正在来电或通话中（InCallService），已拒绝本次操作（未发送）；请等通话结束后再试",
                "Detected an incoming or active phone call (InCallService); action was blocked (not sent). Try again after the call"
            )
        };
        Response::error(msg).with_failure(Delivery::NotSent, FailureStage::Preflight)
    }

    /// Pre-confirmation `call_guard` check inside `complete_gate` (`ScopeGate::Foreground`, `Launch`, `Url`), so an
    /// incoming call immediately pauses the AI task instead of popping an out-of-scope confirmation dialog for
    /// `com.apple.InCallService`.
    pub(crate) async fn check_call_guard_in_complete_gate(
        &self,
        g: &mut Inner,
        task: &Task,
        pre_fg: Option<&str>,
    ) -> Result<(), Response> {
        if !self.cfg.call_guard {
            return Ok(());
        }
        let fg = match pre_fg {
            Some(s) if !s.is_empty() => Some(s.to_owned()),
            _ => self.foreground_app_now(g).await.ok().filter(|s| !s.is_empty()),
        };
        if fg.as_deref().is_some_and(is_incall_bundle) {
            return Err(self.trigger_call_guard(g, Some(task), false));
        }
        if let Some((cached, _)) = fresh_guard_cache(g)
            && detect_incoming_call_banner(&cached)
        {
            return Err(self.trigger_call_guard(g, Some(task), true));
        }
        Ok(())
    }

    /// Captures a bounded Native SpringBoard overlay tree into `probe.overlay` (at most once per lock hold).
    async fn capture_native_overlay(&self, g: &mut Inner, probe: &mut LockProbeCache) -> Option<(Tree, bool, bool)> {
        if let Some(existing) = probe.overlay.as_ref() {
            return Some(existing.clone());
        }
        if !matches!(self.route(g), Route::Native) {
            return None;
        }
        let screen = Box::pin(self.ax_alert_snapshot_bounded_opt(g, OVERLAY_PROBE_BUDGET)).await?;
        let sb_front = screen.springboard_front;
        let tree = Box::pin(self.snapshot_tree(g, &screen)).await.ok()?;
        let item = (tree, true, sb_front);
        probe.overlay = Some(item.clone());
        Some(item)
    }

    /// Execution-time `call_guard` check in `Lane::Device` (runs right after `check_screen_gen`, before
    /// `scope_recheck` / `check_expected_app` / `privacy_gate` / `sensitive_gate`).
    pub(crate) async fn check_call_guard_in_lock(
        &self,
        g: &mut Inner,
        req: &Request,
        admission: &TaskPermit,
        watched: bool,
        background: bool,
        probe: &mut LockProbeCache,
    ) -> Result<(), Response> {
        if !self.cfg.call_guard || !req_subject_to_call_guard(req) || env_guard_exempt(admission, watched, background) {
            return Ok(());
        }
        // Condition A: live foreground bundle ID (`com.apple.InCallService`). Result is cached in `probe` and reused
        // by `scope_recheck` / `check_expected_app` / `check_privacy_gate` at zero extra RTT.
        let actor = admission.actor().map(std::sync::Arc::as_ref);
        if let Some(fg) = self.live_foreground_cached(g, probe).await
            && is_incall_bundle(&fg)
        {
            return Err(self.trigger_call_guard(g, actor, false));
        }
        // Condition B1: fresh, complete post-action element cache (zero RTT).
        if let Some((cached, _)) = fresh_guard_cache(g) {
            if detect_incoming_call_banner(&cached) {
                return Err(self.trigger_call_guard(g, actor, true));
            }
            return Ok(());
        }
        // Condition B2: Native coordinate actions landing in the top 30% hot zone run one bounded 400 ms overlay probe
        // (and share that exact snapshot with `banner_guard` so both guards pay at most one lightweight walk).
        if !req_banner_points(req).is_empty() && matches!(self.route(g), Route::Native) {
            let screen = self.oriented_screen_size(g, probe).await;
            let points = req_banner_points_with_screen(req, screen);
            if points.iter().any(|&(_, y)| y < TOP_GUARD_ZONE_RATIO * screen.height)
                && let Some((tree, _, _)) = self.capture_native_overlay(g, probe).await
                && detect_incoming_call_banner(&tree)
            {
                return Err(self.trigger_call_guard(g, actor, true));
            }
        }
        Ok(())
    }

    /// Execution-time `banner_guard` check for coordinate actions (`Tap`, `LongPress`, `Swipe` start point only,
    /// `Pinch` full trajectory, `TapSequence`, `Touch(Down)`), strictly BEFORE `sensitive_gate`.
    ///
    /// Returns `Ok(true)` if `BannerGuardMode::Dismiss` successfully swiped a banner away (caller must anchor
    /// `expect_screen_gen` to `g.screen_gen`), `Ok(false)` when no banner interfered.
    pub(crate) async fn check_banner_guard_coords(
        &self,
        g: &mut Inner,
        req: &Request,
        admission: &TaskPermit,
        watched: bool,
        background: bool,
        probe: &mut LockProbeCache,
    ) -> Result<bool, Response> {
        if env_guard_exempt(admission, watched, background) {
            return Ok(false);
        }
        let actor = admission.actor().map(std::sync::Arc::as_ref);
        self.check_banner_guard_coords_inner(g, req, actor, true, probe).await
    }

    /// Zero-side-effect `banner_guard` check for `dry_run` rehearsals: detects top banners and blocks, NEVER swiping
    /// the phone even when `IPHONE_CONTROL_BANNER_GUARD=dismiss` (`2E`).
    pub(crate) async fn check_banner_guard_coords_dry_run(
        &self,
        g: &mut Inner,
        req: &Request,
        probe: &mut LockProbeCache,
    ) -> Result<(), Response> {
        self.check_banner_guard_coords_inner(g, req, None, false, probe).await.map(|_| ())
    }

    async fn check_banner_guard_coords_inner(
        &self,
        g: &mut Inner,
        req: &Request,
        actor: Option<&Task>,
        allow_dismiss: bool,
        probe: &mut LockProbeCache,
    ) -> Result<bool, Response> {
        if self.cfg.banner_guard == BannerGuardMode::Off {
            return Ok(false);
        }
        if req_banner_points(req).is_empty() {
            return Ok(false);
        }
        let screen = self.oriented_screen_size(g, probe).await;
        let points = req_banner_points_with_screen(req, screen);
        let top_points: Vec<(f64, f64)> =
            points.iter().copied().filter(|&(_, y)| y < TOP_GUARD_ZONE_RATIO * screen.height).collect();
        if top_points.is_empty() {
            // Middle / lower screen taps pay ZERO extra RTT.
            return Ok(false);
        }
        let Some((tree, overlays_only, sb_front)) = self.acquire_banner_tree(g, probe).await else {
            return Ok(false);
        };
        let banners = detect_top_banner_rects(&tree, overlays_only, sb_front);
        let Some(hit_rect) = top_points.iter().find_map(|&(x, y)| point_hits_banner(&banners, x, y)) else {
            return Ok(false);
        };
        // `check_banner_guard_coords` runs before `ensure_unlocked`: never block or swipe lock-screen notification
        // cards while the phone is locked; let execution fall through to `ensure_unlocked` first.
        if tree_looks_locked(&tree) {
            return Ok(false);
        }
        let sb_live = sb_front || probe.foreground_live.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(SPRINGBOARD));
        if (sb_live || (tree.app_bundle.is_none() && probe.foreground_live.is_none()))
            && !super::unlock_cache_fresh(g.cache.unlocked_at, g.dev.last_lock, Instant::now())
        {
            let locked = match self.route(g) {
                Route::Wda { client: w, .. } => matches!(w.locked().await, Ok(true)),
                Route::Native => matches!(self.native_locked(g).await, Ok(true)),
                Route::Hid | Route::Unavailable => false,
            };
            if locked {
                g.cache.unlocked_at = None;
                return Ok(false);
            }
        }
        match self.cfg.banner_guard {
            BannerGuardMode::Off => Ok(false),
            BannerGuardMode::Block => {
                Err(Response::error(banner_blocked_text()).with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
            BannerGuardMode::Dismiss if !allow_dismiss => {
                Err(Response::error(banner_blocked_text()).with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
            BannerGuardMode::Dismiss => {
                self.dismiss_banner_and_recheck(g, hit_rect, &top_points, actor, probe).await?;
                Ok(true)
            }
        }
    }

    /// Runs Condition B `call_guard` + `banner_guard` on a resolved `TapElement` target point `(x, y)` inside
    /// `tap_element`, strictly BEFORE `sensitive_guard` and tapping.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn check_tap_element_guards(
        &self,
        g: &mut Inner,
        tree: &Tree,
        x: f64,
        y: f64,
        from_cache_or_known: bool,
        env_guard_active: bool,
        actor_task: Option<&Task>,
        allow_dismiss: bool,
    ) -> crate::error::Result<TapElementGuardOutcome> {
        if !env_guard_active {
            return Ok(TapElementGuardOutcome::Clean);
        }
        let sh = tree.screen.map(|s| s.height).filter(|h| *h > 0.0).unwrap_or(844.0);
        let in_top_zone = y < TOP_GUARD_ZONE_RATIO * sh;
        let sb_front = is_springboard_tree(tree, g);
        let mut probe = LockProbeCache::default();

        // 1. Condition B incoming-call banner check on `TapElement`'s own tree (zero RTT), plus a bounded native
        //    overlay probe when the tree came from cache/`by_known` and the tap lands in the top 30% zone.
        if self.cfg.call_guard {
            if detect_incoming_call_banner(tree) {
                let r = self.trigger_call_guard(g, actor_task, true);
                let msg = match r {
                    Response::Error { message, .. } => message,
                    _ => String::new(),
                };
                return Err(Error::preflight(msg));
            }
            if from_cache_or_known
                && in_top_zone
                && matches!(self.route(g), Route::Native)
                && let Some((ov_tree, _, _)) = self.capture_native_overlay(g, &mut probe).await
                && detect_incoming_call_banner(&ov_tree)
            {
                let r = self.trigger_call_guard(g, actor_task, true);
                let msg = match r {
                    Response::Error { message, .. } => message,
                    _ => String::new(),
                };
                return Err(Error::preflight(msg));
            }
        }

        // 2. Top notification banner guard (only in top 30% hot zone).
        if self.cfg.banner_guard == BannerGuardMode::Off || !in_top_zone {
            return Ok(TapElementGuardOutcome::Clean);
        }
        let (check_tree, overlays_only, check_sb) = if from_cache_or_known && matches!(self.route(g), Route::Native) {
            if let Some(ov) = self.capture_native_overlay(g, &mut probe).await {
                ov
            } else {
                (tree.clone(), false, sb_front)
            }
        } else {
            (tree.clone(), false, sb_front)
        };
        let banners = detect_top_banner_rects(&check_tree, overlays_only, check_sb);
        let Some(hit_rect) = point_hits_banner(&banners, x, y) else {
            return Ok(TapElementGuardOutcome::Clean);
        };
        match self.cfg.banner_guard {
            BannerGuardMode::Off => Ok(TapElementGuardOutcome::Clean),
            BannerGuardMode::Block => Err(Error::preflight(banner_blocked_text())),
            BannerGuardMode::Dismiss => {
                if !allow_dismiss {
                    return Err(Error::preflight(banner_dismiss_still_covered_text()));
                }
                if let Err(resp) = self.dismiss_banner_and_recheck(g, hit_rect, &[(x, y)], actor_task, &mut probe).await
                {
                    let msg = match resp {
                        Response::Error { message, .. } => message,
                        _ => String::new(),
                    };
                    return Err(Error::preflight(msg));
                }
                Ok(TapElementGuardOutcome::Dismissed)
            }
        }
    }

    async fn acquire_banner_tree(&self, g: &mut Inner, probe: &mut LockProbeCache) -> Option<(Tree, bool, bool)> {
        if let Some(ov) = probe.overlay.as_ref() {
            return Some(ov.clone());
        }
        if let Some((cached, sb_front)) = fresh_guard_cache(g) {
            return Some((cached, false, sb_front));
        }
        match self.route(g) {
            Route::Native => self.capture_native_overlay(g, probe).await,
            Route::Wda { client: w, .. } => {
                let tree = w.tree().await.ok()?;
                let sb_front = is_springboard_tree(&tree, g)
                    || probe.foreground_live.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(SPRINGBOARD));
                Some((tree, false, sb_front))
            }
            Route::Hid | Route::Unavailable => None,
        }
    }

    async fn dismiss_banner_and_recheck(
        &self,
        g: &mut Inner,
        banner_rect: Rect,
        points: &[(f64, f64)],
        actor_task: Option<&Task>,
        probe: &mut LockProbeCache,
    ) -> Result<(), Response> {
        let fg_before = self.live_foreground_cached(g, probe).await;
        let (from, to) = banner_dismiss_stroke(banner_rect);
        let swipe_res = self.raw_banner_dismiss_swipe(g, from, to, 0.15).await;
        g.cache.elements = None;
        g.cache.screenshot = None;
        g.cache.swiped_tree = None;
        g.cache.swiped_snap = None;
        g.cache.acted_at = Some(Instant::now());
        g.bump_screen_gen();
        probe.overlay = None;
        probe.foreground_live = None;
        if let Err(e) = swipe_res {
            return Err(Response::error(banner_dismiss_failed_text(&e.to_string()))
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        tokio::time::sleep(BANNER_DISMISS_SETTLE).await;

        let fg_after = self.live_foreground_cached(g, probe).await;
        if self.cfg.call_guard && fg_after.as_deref().is_some_and(is_incall_bundle) {
            return Err(self.trigger_call_guard(g, actor_task, false));
        }
        if let Some(before) = fg_before {
            match fg_after {
                Some(after) if after.eq_ignore_ascii_case(&before) => {}
                Some(_) => {
                    return Err(Response::error(banner_dismiss_app_changed_text())
                        .with_failure(Delivery::NotSent, FailureStage::Preflight));
                }
                None => {
                    return Err(Response::error(banner_dismiss_fg_unreadable_text())
                        .with_failure(Delivery::NotSent, FailureStage::Preflight));
                }
            }
        }
        let Some((tree, overlays_only, sb_front)) = self.acquire_banner_tree(g, probe).await else {
            return Err(Response::error(banner_dismiss_recheck_unreadable_text())
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        };
        if self.cfg.call_guard && detect_incoming_call_banner(&tree) {
            return Err(self.trigger_call_guard(g, actor_task, true));
        }
        let banners = detect_top_banner_rects(&tree, overlays_only, sb_front);
        if points.iter().any(|&(x, y)| point_hits_banner(&banners, x, y).is_some()) {
            return Err(Response::error(banner_dismiss_still_covered_text())
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        Ok(())
    }

    /// Lightweight read-only authentication probe for `Request::WaitAuth`.
    /// NEVER calls `ensure_unlocked`, NEVER reads or echoes an unapproved protected app's tree/bundle ID, and fails
    /// closed (`lock_known = false` / `screen_readable = false`) on read errors, incomplete trees, unknown foreground
    /// under `privacy_active`, or `Route::Hid | Route::Unavailable`.
    async fn probe_auth_state(
        &self,
        g: &mut Inner,
        privacy_active: bool,
        approved_task: Option<&Task>,
        expect_text: Option<&str>,
    ) -> AuthProbe {
        let fg = self.foreground_app_now(g).await.unwrap_or_default();
        let in_unapproved_protected = privacy_active
            && !fg.is_empty()
            && self
                .cfg
                .privacy_policy
                .match_bundle(&fg)
                .is_some_and(|m| !approved_task.is_some_and(|t| t.is_protected_approved(&m.bundle_id)));

        // 1A isolation: never read an unapproved protected app's element tree (even indirectly via WDA `cover_tree`),
        // never match `expect_text`, and never echo its bundle ID.
        if in_unapproved_protected {
            return AuthProbe {
                lock_known: false,
                screen_readable: false,
                locked: false,
                in_auth: false,
                in_unapproved_protected: true,
                fg_bundle: String::new(),
                secret_field: false,
                loading: false,
                expect_matched: false,
                fingerprint: AuthFingerprint { foreground: "protected".into(), elements: Vec::new() },
            };
        }
        if is_core_auth_bundle(&fg) {
            return AuthProbe {
                lock_known: false,
                screen_readable: false,
                locked: false,
                in_auth: true,
                in_unapproved_protected: false,
                fg_bundle: fg.clone(),
                secret_field: false,
                loading: false,
                expect_matched: false,
                fingerprint: AuthFingerprint { foreground: fg.to_ascii_lowercase(), elements: Vec::new() },
            };
        }
        // Must-Fix #2: when privacy guard is active and foreground app could not be identified (`fg == ""`), fail
        // closed without reading any UI tree or matching `expect_text` (only check raw lock status without `/source`).
        if privacy_active && fg.is_empty() {
            let (lock_known, locked) = match self.route(g) {
                Route::Wda { client: w, .. } => match w.wda_reports_locked().await {
                    Ok(l) => (true, l),
                    Err(_) => (false, false),
                },
                Route::Native => match self.native_locked(g).await {
                    Ok(l) => (true, l),
                    Err(_) => (false, false),
                },
                Route::Hid | Route::Unavailable => (false, false),
            };
            return AuthProbe {
                lock_known,
                screen_readable: false,
                locked,
                in_auth: false,
                in_unapproved_protected: false,
                fg_bundle: String::new(),
                secret_field: false,
                loading: false,
                expect_matched: false,
                fingerprint: AuthFingerprint {
                    foreground: if locked { "locked".into() } else { String::new() },
                    elements: Vec::new(),
                },
            };
        }

        let (lock_known, locked) = match self.route(g) {
            Route::Wda { client: w, .. } => match w.check_lock(None, false).await {
                Ok(c) => (!c.uncertain, c.locked),
                Err(_) => (false, false),
            },
            Route::Native => match self.native_locked(g).await {
                Ok(l) => (true, l),
                Err(_) => (false, false),
            },
            Route::Hid | Route::Unavailable => (false, false),
        };
        if locked {
            return AuthProbe {
                lock_known: true,
                screen_readable: false,
                locked: true,
                in_auth: false,
                in_unapproved_protected: false,
                fg_bundle: fg,
                secret_field: false,
                loading: false,
                expect_matched: false,
                fingerprint: AuthFingerprint { foreground: "locked".into(), elements: Vec::new() },
            };
        }

        let mut screen_readable = false;
        let mut in_auth = false;
        let mut secret_field = false;
        let mut loading = false;
        let mut expect_matched = false;
        let mut fingerprint = AuthFingerprint { foreground: fg.to_ascii_lowercase(), elements: Vec::new() };

        match self.route(g) {
            Route::Native => {
                if let Ok(screen) = Box::pin(self.ax_snapshot_with(g, self.ax_wait(), true, false)).await {
                    if expect_text.is_none() {
                        secret_field = screen
                            .app
                            .iter()
                            .chain(screen.overlays.iter())
                            .any(|e| classify_ax_secret_input(e).is_some());
                    }
                    if let Ok(raw_tree) = Box::pin(self.snapshot_tree(g, &screen)).await {
                        let complete = !raw_tree.incomplete;
                        let view = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree };
                        in_auth = is_system_auth_overlay(&view, false);
                        loading = view.loading;
                        if complete {
                            screen_readable = true;
                            if let Some(exp) = expect_text
                                && !in_auth
                            {
                                let sel = ictl_ui::Selector::text(exp);
                                expect_matched = !view.find_shown_matching(sel).is_empty();
                            }
                            fingerprint = tree_fingerprint(&fg, &view);
                        }
                    }
                }
            }
            Route::Wda { client: w, .. } => {
                if expect_text.is_none()
                    && let Ok(Some(field)) = w.focused_field().await
                {
                    if field.kind.eq_ignore_ascii_case("SecureTextField")
                        || ictl_tasks::classify_secret_input_field(&field.kind, &field.placeholder, "", "").is_some()
                    {
                        secret_field = true;
                    } else if matches!(field.kind.as_str(), "TextField" | "TextView" | "SearchField") {
                        let label = w.attribute(&field.id, "label").await.unwrap_or_default();
                        let name = w.attribute(&field.id, "name").await.unwrap_or_default();
                        if ictl_tasks::classify_secret_input_field(&field.kind, &label, &name, &field.placeholder)
                            .is_some()
                        {
                            secret_field = true;
                        }
                    }
                }
                if let Ok(raw_tree) = w.tree().await {
                    let complete = !raw_tree.incomplete;
                    let view = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree };
                    in_auth = is_system_auth_overlay(&view, false);
                    loading = view.loading;
                    if complete {
                        screen_readable = true;
                        if let Some(exp) = expect_text
                            && !in_auth
                        {
                            let sel = ictl_ui::Selector::text(exp);
                            expect_matched = !view.find_shown_matching(sel).is_empty();
                        }
                        fingerprint = tree_fingerprint(&fg, &view);
                    }
                }
            }
            Route::Hid | Route::Unavailable => {}
        }

        AuthProbe {
            lock_known,
            screen_readable,
            locked: false,
            in_auth,
            in_unapproved_protected: false,
            fg_bundle: fg,
            secret_field,
            loading,
            expect_matched,
            fingerprint,
        }
    }

    /// A task's current WaitAuth state, consuming a pending `say` as its refusal and allowing a consumed note to run again.
    fn wait_auth_task_state(
        task: Option<&Task>,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<TaskWaitState, Response> {
        let Some(task) = task else { return Ok(TaskWaitState::Running) };
        match task.wait_state() {
            TaskWaitState::Ended => {
                Err(ictl_tasks::ended_refusal().with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
            TaskWaitState::Said => match task.said_refusal(gone) {
                Some(r) => Err(r.with_failure(Delivery::NotSent, FailureStage::Preflight)),
                None => Ok(TaskWaitState::Running),
            },
            state => Ok(state),
        }
    }

    /// Off-lock implementation of `Request::WaitAuth` (`Lane::WaitAuth`).
    ///
    /// Never holds `self.inner` or a `gate` `Pass` across sleep intervals, wakes with zero latency on client
    /// disconnect (`ctx.gone`) or task `stop`/`say`/`handback`, and updates `screen_gen` + `Task::observed()` on
    /// successful completion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_wait_auth(
        &self,
        req: &Request,
        reason: &str,
        timeout: Duration,
        poll_interval: Duration,
        expect_text: Option<&str>,
        queued_at: Instant,
        received_gen: u64,
        ctx: &mut crate::core::CallCtx,
        admission: &TaskPermit,
        privacy_exempt_caller: bool,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Response {
        if self.shutting_down() {
            return wait_auth_shutdown_refusal();
        }
        let privacy_active = self.cfg.privacy_policy.enabled
            && (admission.is_actor() || (admission.is_free() && !privacy_exempt_caller));
        let approved_task = admission.actor().map(std::sync::Arc::as_ref);
        let deadline = Instant::now() + timeout;

        // Phase 1: short lock acquisition for validation, task-state check, releasing idle HID, initial probe, and
        // `Event::AuthRequired`.
        let (mut baseline_fp, mut saw_auth, mut saw_held) = {
            let t_lock = Instant::now();
            let mut g = match crate::core::acquire_inner(&self.inner, &mut ctx.gone).await {
                Ok(g) => g,
                Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
            };
            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
            if self.shutting_down() {
                return wait_auth_shutdown_refusal();
            }
            self.maybe_block_identity(&mut g).await;
            if let Err(r) = self.preflight_wait_auth_lock(&g, req, queued_at, received_gen, ctx, true) {
                return r;
            }
            let phase1_held = match Self::wait_auth_task_state(approved_task, &mut ctx.gone) {
                Err(r) => return r,
                Ok(TaskWaitState::Held) => true,
                Ok(_) => false,
            };
            if phase1_held {
                (None, false, true)
            } else {
                // Release idle native HID media stream when no viewer watches so iOS shows the software keyboard /
                // Face ID.
                let is_native = matches!(self.route(&mut g), Route::Native);
                #[cfg(test)]
                let hid_open = g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open)
                    || self.test_wait_auth_hid_open.load(std::sync::atomic::Ordering::Acquire);
                #[cfg(not(test))]
                let hid_open = g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
                if should_release_hid_for_wait_auth(is_native, g.session.screen_viewers, hid_open) {
                    close_hid(&mut g).await;
                    #[cfg(test)]
                    {
                        self.test_wait_auth_hid_open.store(false, std::sync::atomic::Ordering::Release);
                        self.test_wait_auth_hid_closes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let t_obs = Instant::now();
                let init = self.probe_auth_state(&mut g, privacy_active, approved_task, expect_text).await;
                timing.observe = timing.observe.saturating_add(t_obs.elapsed());

                match Self::wait_auth_task_state(approved_task, &mut ctx.gone) {
                    Err(r) => return r,
                    Ok(TaskWaitState::Held) => (None, false, true),
                    Ok(_) => {
                        if expect_text.is_some()
                            && init.lock_known
                            && init.screen_readable
                            && !init.locked
                            && !init.in_auth
                            && !init.in_unapproved_protected
                            && init.expect_matched
                        {
                            return self.finish_wait_auth(
                                &mut g,
                                received_gen,
                                approved_task,
                                &init.fg_bundle,
                                privacy_active,
                                Duration::ZERO,
                            );
                        }

                        let title = approved_task
                            .map(|t| t.title().to_owned())
                            .unwrap_or_else(|| ictl_l10n::tr!("独立操作", "Standalone action").into());
                        let clean_reason = ictl_ui::redact::redact_diagnostics(reason).0;
                        self.notify(&mut g, Event::AuthRequired { title, reason: clean_reason });

                        let saw = init.in_auth || init.secret_field || init.locked || init.in_unapproved_protected;
                        let base = init.screen_readable.then_some(init.fingerprint);
                        (base, saw, false)
                    }
                }
            }
        };

        // Phase 2: off-lock polling loop (never holds `self.inner` or a `gate::Pass` while sleeping).
        let started = Instant::now();
        let mut consecutive_clear: u8 = 0;

        loop {
            if self.shutting_down() {
                return wait_auth_shutdown_refusal();
            }
            // Prepare task change waiter BEFORE checking `wait_state()` so no stop/say/handback notification is lost.
            let task_notified = approved_task.map(|t| t.change_notified());
            tokio::pin!(task_notified);
            if let Some(n) = task_notified.as_mut().as_pin_mut() {
                n.enable();
            }

            let held_now = if let Some(t) = approved_task {
                match t.wait_state() {
                    TaskWaitState::Ended => {
                        return ictl_tasks::ended_refusal().with_failure(Delivery::NotSent, FailureStage::Preflight);
                    }
                    TaskWaitState::Said => {
                        if let Some(r) = t.said_refusal(&mut ctx.gone) {
                            return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                        }
                        false
                    }
                    TaskWaitState::Held => {
                        saw_held = true;
                        consecutive_clear = 0;
                        true
                    }
                    TaskWaitState::Running => false,
                }
            } else {
                false
            };

            let now = Instant::now();
            if now >= deadline {
                return Response::error(ictl_l10n::trf!(
                    "等待人工认证超时（已等待 {:.0} 秒），认证尚未完成；可重新调用 iphone_wait_auth 继续等待或结束当前步骤",
                    "Timed out waiting for manual authentication after {:.0} s; call iphone_wait_auth again to keep waiting or stop the step",
                    started.elapsed().as_secs_f64()
                ))
                .with_failure(Delivery::NotSent, FailureStage::Preflight);
            }

            let step_sleep = poll_interval.min(deadline.saturating_duration_since(now));
            let t_sleep = Instant::now();
            let shutdown = self.bg.token();
            let woke_early = tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    let dt = t_sleep.elapsed();
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                    return wait_auth_shutdown_refusal();
                }
                () = wait_gone_opt(&mut ctx.gone) => {
                    let dt = t_sleep.elapsed();
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                    return Response::error(ictl_l10n::tr!(
                        "调用方已取消，停止等待人工认证",
                        "Caller cancelled while waiting for manual authentication"
                    ))
                    .with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
                () = wait_opt_notified(task_notified.as_mut()) => true,
                () = tokio::time::sleep(step_sleep) => false,
            };
            let dt = t_sleep.elapsed();
            timing.admit = timing.admit.saturating_add(dt);
            timing.human_wait = timing.human_wait.saturating_add(dt);

            if self.shutting_down() {
                return wait_auth_shutdown_refusal();
            }
            if woke_early {
                // Immediately re-evaluate task state (`Ended` / `Said` / `Running` / `Held`) with zero sleep delay.
                continue;
            }
            if held_now {
                // Skip device probing while human is in `Takeover` or task is `Paused`.
                continue;
            }
            if let Some(t) = approved_task {
                match t.wait_state() {
                    TaskWaitState::Ended => {
                        return ictl_tasks::ended_refusal().with_failure(Delivery::NotSent, FailureStage::Preflight);
                    }
                    TaskWaitState::Said => {
                        if let Some(r) = t.said_refusal(&mut ctx.gone) {
                            return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                        }
                    }
                    TaskWaitState::Held => {
                        saw_held = true;
                        consecutive_clear = 0;
                        continue;
                    }
                    TaskWaitState::Running => {}
                }
            }

            // Race a busy inner lock against task state changes: stop/say must not wait for another request to finish.
            let t_lock = Instant::now();
            let acquired = tokio::select! {
                biased;
                g = crate::core::acquire_inner(&self.inner, &mut ctx.gone) => Some(g),
                () = wait_opt_notified(task_notified.as_mut()) => None,
            };
            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
            let Some(acquired) = acquired else { continue };
            let mut g = match acquired {
                Ok(g) => g,
                Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
            };
            if self.shutting_down() {
                return wait_auth_shutdown_refusal();
            }
            self.maybe_block_identity(&mut g).await;
            if let Err(r) = self.preflight_wait_auth_lock(&g, req, queued_at, received_gen, ctx, false) {
                return r;
            }
            match Self::wait_auth_task_state(approved_task, &mut ctx.gone) {
                Err(r) => return r,
                Ok(TaskWaitState::Held) => {
                    saw_held = true;
                    consecutive_clear = 0;
                    continue;
                }
                Ok(_) => {}
            }
            let t_obs = Instant::now();
            let probe = self.probe_auth_state(&mut g, privacy_active, approved_task, expect_text).await;
            timing.observe = timing.observe.saturating_add(t_obs.elapsed());

            match Self::wait_auth_task_state(approved_task, &mut ctx.gone) {
                Err(r) => return r,
                Ok(TaskWaitState::Held) => {
                    saw_held = true;
                    consecutive_clear = 0;
                    continue;
                }
                Ok(_) => {}
            }
            if probe.locked || probe.in_auth || probe.in_unapproved_protected {
                saw_auth = true;
                consecutive_clear = 0;
                continue;
            }
            // Must-Fix #1 & #2: fail closed whenever lock status or complete UI tree could not be verified.
            if !probe.lock_known || !probe.screen_readable {
                consecutive_clear = 0;
                continue;
            }

            if expect_text.is_some() {
                if probe.expect_matched {
                    return self.finish_wait_auth(
                        &mut g,
                        received_gen,
                        approved_task,
                        &probe.fg_bundle,
                        privacy_active,
                        started.elapsed(),
                    );
                }
                consecutive_clear = 0;
                continue;
            }

            if probe.secret_field {
                saw_auth = true;
                consecutive_clear = 0;
                continue;
            }
            if probe.loading {
                consecutive_clear = 0;
                continue;
            }
            let changed = match baseline_fp.as_ref() {
                Some(base) => probe.fingerprint != *base,
                None => {
                    // First readable post-start snapshot becomes the baseline instead of falsely counting as changed.
                    baseline_fp = Some(probe.fingerprint);
                    false
                }
            };
            if saw_auth || saw_held || changed {
                consecutive_clear = consecutive_clear.saturating_add(1);
                if consecutive_clear >= 2 {
                    return self.finish_wait_auth(
                        &mut g,
                        received_gen,
                        approved_task,
                        &probe.fg_bundle,
                        privacy_active,
                        started.elapsed(),
                    );
                }
            } else {
                consecutive_clear = 0;
            }
        }
    }

    fn finish_wait_auth(
        &self,
        g: &mut Inner,
        received_gen: u64,
        approved_task: Option<&Task>,
        fg_bundle: &str,
        privacy_active: bool,
        elapsed: Duration,
    ) -> Response {
        g.cache.elements = None;
        g.bump_screen_gen();
        let sg = g.screen_gen;
        let resp_dev = crate::core::response_device_pub(g);
        if self.gate.generation() == received_gen
            && g.conn.device().is_some()
            && !self.usb_route_invalidated(g)
            && let Some(t) = approved_task
        {
            t.observed();
        }
        self.publish(g);
        let safe_fg = (!fg_bundle.is_empty()
            && !(privacy_active && self.cfg.privacy_policy.match_bundle(fg_bundle).is_some()))
        .then_some(fg_bundle);
        let secs = elapsed.as_secs_f64();
        let msg = match safe_fg {
            Some(fg) => ictl_l10n::trf!(
                "人工认证已完成（耗时 {secs:.1} 秒，当前前台：{fg}）；请继续下一步操作",
                "Manual authentication completed ({secs:.1} s, foreground: {fg}); ready for next step"
            ),
            None => ictl_l10n::trf!(
                "人工认证已完成（耗时 {secs:.1} 秒）；请重新查看屏幕后继续下一步操作",
                "Manual authentication completed ({secs:.1} s); inspect the screen before continuing"
            ),
        };
        Response::text(msg).with_device(resp_dev).with_screen_gen(sg)
    }
}

async fn wait_gone_opt(gone: &mut Option<tokio::sync::oneshot::Receiver<()>>) {
    match gone {
        Some(rx) => {
            let _ = rx.await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_opt_notified(notified: std::pin::Pin<&mut Option<tokio::sync::futures::Notified<'_>>>) {
    match notified.as_pin_mut() {
        Some(n) => n.await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ictl_ui::parse_tree;

    const PORTRAIT: ScreenSize = ScreenSize { width: 390.0, height: 844.0 };
    const LANDSCAPE: ScreenSize = ScreenSize { width: 844.0, height: 390.0 };

    #[test]
    fn call_guard_bundle_and_condition_b_banner_detection() {
        assert!(is_incall_bundle("com.apple.InCallService"));
        assert!(is_incall_bundle("  COM.APPLE.INCALLSERVICE "));
        assert!(!is_incall_bundle("com.apple.Preferences"));
        assert!(is_core_auth_bundle("com.apple.CoreAuthUI"));

        // Paired Chinese Accept + Decline buttons in top 30% -> true (including when SpringBoard is frontmost).
        let zh_call = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" x="0" y="0" width="390" height="844">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="拒绝" x="260" y="64" width="44" height="44"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="接听" x="320" y="64" width="44" height="44"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(detect_incoming_call_banner(&zh_call), "SpringBoard top incoming-call banner must be detected");

        // Paired English Accept + Decline -> true.
        let en_call = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Decline" x="260" y="64" width="44" height="44"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Accept" x="320" y="64" width="44" height="44"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(detect_incoming_call_banner(&en_call));

        // Home screen icons, Spotlight scrollable lists, and system Alerts MUST NOT trigger Condition B.
        let home_icons = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" x="0" y="0" width="390" height="844">
                <XCUIElementTypeIcon type="XCUIElementTypeIcon" label="Accept" x="40" y="80" width="60" height="60"/>
                <XCUIElementTypeIcon type="XCUIElementTypeIcon" label="Decline" x="120" y="80" width="60" height="60"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!detect_incoming_call_banner(&home_icons), "Home icons must not trigger Condition B");

        let spotlight_list = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" x="0" y="0" width="390" height="844">
                <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="60" width="390" height="600">
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="接听" x="20" y="80" width="120" height="44"/>
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="拒绝" x="160" y="80" width="120" height="44"/>
                </XCUIElementTypeTable>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(
            !detect_incoming_call_banner(&spotlight_list),
            "scrollable Spotlight rows must not trigger Condition B"
        );

        let top_alert = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="Terms" x="40" y="50" width="310" height="160">
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Decline" x="50" y="150" width="130" height="44"/>
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Accept" x="200" y="150" width="130" height="44"/>
                </XCUIElementTypeAlert>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!detect_incoming_call_banner(&top_alert), "system Alert buttons must not trigger Condition B");

        // Single word alone MUST NOT trigger (prevents false positives on ordinary screens).
        let single_accept = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Accept" x="300" y="64" width="60" height="44"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!detect_incoming_call_banner(&single_accept));

        // Paired Accept + Decline in the lower half of the screen (e.g. a terms dialog) MUST NOT trigger.
        let lower_pair = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Decline" x="40" y="650" width="120" height="44"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Accept" x="220" y="650" width="120" height="44"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!detect_incoming_call_banner(&lower_pair));

        // Request scope: Touch(Up) and non-actions are exempt from call_guard.
        assert!(req_subject_to_call_guard(&Request::Tap { x: 10.0, y: 10.0, count: 1 }));
        assert!(req_subject_to_call_guard(&Request::LaunchApp { app: "Safari".into() }));
        assert!(!req_subject_to_call_guard(&Request::Touch { phase: TouchPhase::Up, x: 10.0, y: 10.0 }));
        assert!(!req_subject_to_call_guard(&Request::WaitAuth {
            reason: "Face ID".into(),
            timeout_ms: 120_000,
            expect_text: None,
        }));
    }

    #[test]
    fn banner_guard_detection_exclusions_swipe_from_only_and_landscape() {
        // 1. Swipe checks ONLY `from`, NEVER `to`.
        let swipe = Request::Swipe { from: (200.0, 650.0), to: (200.0, 80.0), seconds: 0.3, hold: 0.0 };
        assert_eq!(req_banner_points(&swipe), vec![(200.0, 650.0)]);

        // 2. WDA / full tree explicit NotificationShortLookView banner is detected.
        let banner_tree = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Messages: Hey now" x="16" y="54" width="358" height="84"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        let rects = detect_top_banner_rects(&banner_tree, false, false);
        assert_eq!(rects.len(), 1, "expected 1 banner rect: {rects:?}");
        assert!(point_hits_banner(&rects, 180.0, 90.0).is_some());
        assert!(point_hits_banner(&rects, 180.0, 300.0).is_none());
        let (from, to) = banner_dismiss_stroke(rects[0]);
        assert!((from.0 - 195.0).abs() < 1.0 && from.1 > 100.0 && to.1 == 4.0);

        // 3. System Alert (and children inside Alert) MUST be excluded so alerts are never treated as push banners.
        let alert_tree = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeAlert type="XCUIElementTypeAlert" name="NotificationAlert" label="Allow Notifications?" x="50" y="60" width="290" height="140">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="App wants to send notifications" x="60" y="80" width="270" height="40"/>
                </XCUIElementTypeAlert>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(
            detect_top_banner_rects(&alert_tree, true, false).is_empty(),
            "Alert and its children must never trigger banner_guard"
        );

        // 4. Ordinary multi-line app header (contains `\n`, no banner identifier/cue) and scrollable chat row ("5分钟前")
        //    MUST NOT trigger banner_guard.
        let normal_app = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeNavigationBar type="XCUIElementTypeNavigationBar" label="Messages" x="0" y="44" width="390" height="44"/>
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Account\nSubtitle" x="16" y="96" width="358" height="52"/>
                <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="90" width="390" height="700">
                    <XCUIElementTypeCell type="XCUIElementTypeCell" label="Alice 5分钟前 你好" x="0" y="100" width="390" height="68"/>
                </XCUIElementTypeTable>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(
            detect_top_banner_rects(&normal_app, false, false).is_empty(),
            "ordinary multi-line headers, nav bars, and scrollable rows must not trigger banner_guard"
        );

        // 5. Landscape orientation uses oriented `sh = 390` (y=130 is > 0.26*390=101.4, so only true top card matches).
        let landscape_tree = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="844" height="390">
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Mail" x="200" y="16" width="444" height="72"/>
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Lower" x="200" y="150" width="444" height="72"/>
            </XCUIElementTypeApplication>"#,
            LANDSCAPE,
        );
        let lrects = detect_top_banner_rects(&landscape_tree, false, false);
        assert_eq!(lrects.len(), 1, "only top 26% of landscape sh=390 should match: {lrects:?}");
        assert!(lrects[0].y < 50.0);
    }

    #[test]
    fn system_auth_overlay_ignores_scrollable_settings_rows() {
        let settings_row = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="90" width="390" height="700">
                    <XCUIElementTypeCell type="XCUIElementTypeCell" label="面容 ID 与密码" x="0" y="200" width="390" height="44"/>
                </XCUIElementTypeTable>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!is_system_auth_overlay(&settings_row, false));

        let face_id_sheet = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
                <XCUIElementTypeSheet type="XCUIElementTypeSheet" label="Face ID" x="30" y="250" width="330" height="220">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Face ID" x="120" y="300" width="150" height="30"/>
                </XCUIElementTypeSheet>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(is_system_auth_overlay(&face_id_sheet, false));
    }

    #[test]
    fn wait_auth_hid_release_matrix_and_lock_tree_detection() {
        // All 8 combinations of (is_native, screen_viewers, hid_open).
        assert!(should_release_hid_for_wait_auth(true, 0, true));
        assert!(!should_release_hid_for_wait_auth(true, 1, true));
        assert!(!should_release_hid_for_wait_auth(true, 2, true));
        assert!(!should_release_hid_for_wait_auth(true, 0, false));
        assert!(!should_release_hid_for_wait_auth(true, 1, false));
        assert!(!should_release_hid_for_wait_auth(false, 0, true));
        assert!(!should_release_hid_for_wait_auth(false, 1, true));
        assert!(!should_release_hid_for_wait_auth(false, 0, false));
        assert!(!should_release_hid_for_wait_auth(false, 1, false));

        let locked = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" x="0" y="0" width="390" height="844">
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="proud-lock" x="175" y="40" width="40" height="40"/>
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Mail" x="16" y="100" width="358" height="84"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(tree_looks_locked(&locked));

        let unlocked_home = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" x="0" y="0" width="390" height="844">
                <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Mail" x="16" y="54" width="358" height="84"/>
            </XCUIElementTypeApplication>"#,
            PORTRAIT,
        );
        assert!(!tree_looks_locked(&unlocked_home));
    }
}
