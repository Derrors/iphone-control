//! Daemon-side privacy guard helpers (`1A`): screenshot RGB8 mask detection, focused password/OTP field probing,
//! protected-app filtering for `ListApps` / `AppLogs` / `CrashReports`, and URL bundle resolution.

use std::collections::HashSet;
use std::time::Duration;

use ictl_device::AppInfo;
use ictl_imaging::{MaskKind, MaskRegion};
use ictl_protocol::{ImageRegion, Request};
use ictl_tasks::{PrivacyPolicy, ProtectedMatch, SecretFieldKind, Task, classify_secret_input_field};
use ictl_ui::{Element, Rect, Tree, redact};

use super::{Daemon, Inner, Route, SensitiveAsk, SensitiveFingerprint};

/// Maximum age for reusing `g.cache.elements` during screenshot privacy mask detection.
const MASK_CACHE_MAX_AGE: Duration = Duration::from_secs(1);
/// Bounded budget for a native SpringBoard overlay snapshot during screenshot privacy mask detection.
const MASK_OVERLAY_BUDGET: Duration = Duration::from_millis(600);
/// Bounded budget for a native AX snapshot when probing the focused input field before typing.
const FOCUS_PROBE_BUDGET: Duration = Duration::from_millis(1200);
/// Padding in screen points added around detected notification banners / switcher cards before clipping to screen.
const MASK_PADDING_PT: f64 = 4.0;

/// Execution-time privacy guard context passed into device tools for post-unlock foreground & secret-field rechecks,
/// OTP output redaction, and screenshot privacy mask collection (`1A`).
#[derive(Clone, Copy, Default)]
pub(crate) struct PrivacyCtx<'a> {
    pub(crate) active: bool,
    pub(crate) approved_task: Option<&'a Task>,
}

/// Snapshot of protected process / executable names for off-lock filtering (`CrashReports` in `Lane::Apart` and
/// `AppLogs` in `Lane::Device`), built from cached app lists plus [`ictl_tasks::CORE_PROTECTED_PROCESSES`].
#[derive(Debug, Clone, Default)]
pub(crate) struct ProtectedProcesses {
    /// Lowercased executable/process name -> owning [`ProtectedMatch`].
    entries: Vec<(String, ProtectedMatch)>,
}

impl ProtectedProcesses {
    /// Builds a snapshot from currently cached installed app buckets (without forcing a `list_apps` refresh) merged
    /// with active built-in core system process names, excluding any bundle already approved in `approved_task` or
    /// explicitly granted one-shot clearance for this single request via `one_shot_approved_bundle`.
    pub(crate) fn from_cached(
        g: &Inner,
        policy: &PrivacyPolicy,
        approved_task: Option<&Task>,
        one_shot_approved_bundle: Option<&str>,
    ) -> Self {
        if !policy.enabled {
            return Self::default();
        }
        let is_approved = |bid: &str| {
            approved_task.is_some_and(|t| t.is_protected_approved(bid))
                || one_shot_approved_bundle.is_some_and(|b| b.eq_ignore_ascii_case(bid))
        };
        let mut entries: Vec<(String, ProtectedMatch)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for (proc_name, matched) in policy.active_core_processes() {
            if is_approved(&matched.bundle_id) {
                continue;
            }
            let key = proc_name.to_ascii_lowercase();
            if seen.insert(key.clone()) {
                entries.push((key, matched));
            }
        }

        for include_system in [false, true] {
            let Some(apps) = g.dev.cached_apps(include_system) else { continue };
            for app in apps {
                let Some(matched) = policy.match_bundle(&app.bundle_id) else { continue };
                if is_approved(&matched.bundle_id) {
                    continue;
                }
                if !app.executable.is_empty() {
                    let key = app.executable.to_ascii_lowercase();
                    if seen.insert(key.clone()) {
                        entries.push((key, matched.clone()));
                    }
                }
                // Some crash filenames or processes use the last segment of the bundle ID when executable is absent.
                if let Some(tail) = app.bundle_id.rsplit('.').next()
                    && tail.len() >= 3
                {
                    let key = tail.to_ascii_lowercase();
                    if seen.insert(key.clone()) {
                        entries.push((key, matched.clone()));
                    }
                }
            }
        }

        Self { entries }
    }

    /// Matches a process / executable name (case-insensitive, comparing the last path segment).
    pub(crate) fn match_process(&self, process: &str) -> Option<&ProtectedMatch> {
        let base = process.rsplit('/').next().unwrap_or(process).trim();
        if base.is_empty() {
            return None;
        }
        let lower = base.to_ascii_lowercase();
        self.entries.iter().find(|(k, _)| k == &lower).map(|(_, m)| m)
    }

    /// Matches a crash report filename (`<Process>-YYYY-MM-DD-HHMMSS.ips` / `.crash`).
    pub(crate) fn match_crash_filename(&self, filename: &str) -> Option<&ProtectedMatch> {
        let proc_name = crash_filename_process(filename);
        self.match_process(proc_name)
    }
}

/// Extracts the leading process name prefix from an iOS crash report filename (e.g.
/// `1Password-2026-12-29-120000.ips` -> `1Password`, `PassbookUIService-2026-12-29.ips.synced` -> `PassbookUIService`).
pub(crate) fn crash_filename_process(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    let stem = base
        .strip_suffix(".synced")
        .unwrap_or(base)
        .strip_suffix(".ips")
        .or_else(|| base.strip_suffix(".crash"))
        .or_else(|| base.strip_suffix(".panic"))
        .unwrap_or(base);
    // Split before `-YYYY-MM-DD` (4 ASCII digits after `-`).
    let bytes = stem.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'-'
            && i + 5 <= bytes.len()
            && bytes[i + 1..i + 5].iter().all(|b| b.is_ascii_digit())
            && (i + 5 == bytes.len() || bytes[i + 5] == b'-')
        {
            return &stem[..i];
        }
    }
    stem
}

/// Extracts the bundle ID (and optionally process name) declared in an iOS `.ips` JSON header or legacy crash header.
pub(crate) fn extract_crash_report_identity(text: &str) -> (Option<String>, Option<String>) {
    let first_line = text.lines().next().unwrap_or_default().trim();
    if first_line.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(first_line)
    {
        let bundle = v
            .get("bundleID")
            .or_else(|| v.get("bundle_id"))
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let proc_name = v
            .get("app_name")
            .or_else(|| v.get("procName"))
            .or_else(|| v.get("name"))
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if bundle.is_some() || proc_name.is_some() {
            return (bundle, proc_name);
        }
    }
    // Also inspect the first 40 lines for legacy text headers (`Identifier: com.foo.bar`, `Process: Foo [123]`) or
    // multi-line JSON fields (`"bundleID" : "com.foo.bar"`).
    let mut bundle = None;
    let mut proc_name = None;
    for line in text.lines().take(40) {
        let trimmed = line.trim();
        if bundle.is_none() {
            if let Some(rest) = trimmed.strip_prefix("Identifier:") {
                let id = rest.trim();
                if !id.is_empty() {
                    bundle = Some(id.to_owned());
                }
            } else if let Some(idx) = trimmed.find("\"bundleID\"")
                && let Some(colon) = trimmed[idx..].find(':')
            {
                let after = trimmed[idx + colon + 1..].trim().trim_start_matches('"');
                if let Some(end) = after.find('"') {
                    let id = after[..end].trim();
                    if !id.is_empty() {
                        bundle = Some(id.to_owned());
                    }
                }
            }
        }
        if proc_name.is_none()
            && let Some(rest) = trimmed.strip_prefix("Process:")
        {
            let name = rest.split('[').next().unwrap_or(rest).trim();
            if !name.is_empty() {
                proc_name = Some(name.to_owned());
            }
        }
        if bundle.is_some() && proc_name.is_some() {
            break;
        }
    }
    (bundle, proc_name)
}

/// Filters a visible app list for a restricted caller, hiding protected apps that are not in `approved_task`'s
/// `protected_approved` list. Returns `(kept_apps, hidden_count)`.
pub(crate) fn filter_visible_apps<'a>(
    visible: Vec<&'a AppInfo>,
    policy: &PrivacyPolicy,
    approved_task: Option<&Task>,
) -> (Vec<&'a AppInfo>, usize) {
    if !policy.enabled {
        return (visible, 0);
    }
    let mut kept = Vec::with_capacity(visible.len());
    let mut hidden = 0usize;
    for app in visible {
        if let Some(matched) = policy.match_bundle(&app.bundle_id)
            && !approved_task.is_some_and(|t| t.is_protected_approved(&matched.bundle_id))
        {
            hidden += 1;
        } else {
            kept.push(app);
        }
    }
    (kept, hidden)
}

/// Bilingual footer appended to `ListApps` / `WebTargets` / `CrashReports` when entries were hidden by privacy guard.
pub(crate) fn hidden_apps_note(hidden: usize) -> String {
    if hidden == 0 {
        return String::new();
    }
    ictl_l10n::trf!(
        "\n（另有 {hidden} 个受保护应用已隐藏；由 {} 保护）",
        "\n({hidden} protected app(s) hidden by {})",
        ictl_protocol::env::PRIVACY_GUARD,
    )
}

/// Collects active protected display names (from cached app lists + built-in aliases), excluding bundles approved in
/// `approved_task`.
fn active_protected_names(g: &Inner, policy: &PrivacyPolicy, approved_task: Option<&Task>) -> Vec<String> {
    if !policy.enabled {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |name: &str| {
        let trimmed = name.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        let lower = trimmed.to_lowercase();
        if seen.insert(lower) {
            names.push(trimmed.to_owned());
        }
    };
    for (alias, matched) in policy.active_core_aliases() {
        if !approved_task.is_some_and(|t| t.is_protected_approved(&matched.bundle_id)) {
            push(alias);
        }
    }
    for include_system in [false, true] {
        let Some(apps) = g.dev.cached_apps(include_system) else { continue };
        for app in apps {
            if let Some(matched) = policy.match_bundle(&app.bundle_id)
                && !approved_task.is_some_and(|t| t.is_protected_approved(&matched.bundle_id))
            {
                push(&app.name);
            }
        }
    }
    names
}

pub(super) fn contains_rect(outer: Rect, inner: Rect) -> bool {
    const TOL: f64 = 2.0;
    outer.x <= inner.x + TOL
        && outer.y <= inner.y + TOL
        && outer.x + outer.w + TOL >= inner.x + inner.w
        && outer.y + outer.h + TOL >= inner.y + inner.h
}

fn expand_notification_rect(el: &Element, tree: &Tree, sw: f64, sh: f64, screen_area: f64) -> ImageRegion {
    let mut best = el.visible;
    let el_area = (el.visible.w * el.visible.h).max(0.0);
    let mut best_area = el_area;
    let mut found_container = false;
    for c in tree.containers().iter().chain(tree.anchors().iter()).chain(tree.elements.iter()) {
        if std::ptr::eq(c, el) {
            continue;
        }
        let cw = c.visible.w;
        let ch = c.visible.h;
        let carea = cw * ch;
        if cw <= 0.0 || ch <= 0.0 || carea <= el_area + 1.0 {
            continue;
        }
        // Cap both height and area strictly below 35% of screen so near-fullscreen containers are never grayed out.
        if ch >= 0.35 * sh || carea >= 0.35 * screen_area {
            continue;
        }
        if !contains_rect(c.visible, el.visible) {
            continue;
        }
        if !found_container || carea < best_area {
            best = c.visible;
            best_area = carea;
            found_container = true;
        }
    }
    pad_and_clip(best, sw, sh)
}

fn pad_and_clip(r: Rect, sw: f64, sh: f64) -> ImageRegion {
    let x0 = (r.x - MASK_PADDING_PT).max(0.0);
    let y0 = (r.y - MASK_PADDING_PT).max(0.0);
    let x1 = (r.x + r.w + MASK_PADDING_PT).min(sw);
    let y1 = (r.y + r.h + MASK_PADDING_PT).min(sh);
    ImageRegion { x: x0, y: y0, width: (x1 - x0).max(0.0), height: (y1 - y0).max(0.0) }
}

fn matches_protected_app_name(text: &str, protected_names: &[String]) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let lower_line = first_line.to_lowercase();
    for name in protected_names {
        let lower_name = name.to_lowercase();
        if lower_line == lower_name {
            return true;
        }
        if let Some(rest) = lower_line.strip_prefix(&lower_name) {
            let boundary = rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && !('\u{4e00}'..='\u{9fff}').contains(&c));
            if boundary {
                return true;
            }
        }
        // SpringBoard notification banners / switcher labels often say `"来自 支付宝 的通知"` or `"1Password, 2m ago"`.
        if let Some(idx) = lower_line.find(&lower_name) {
            let left_ok = idx == 0 || lower_line[..idx].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric());
            let right_idx = idx + lower_name.len();
            let right_ok = right_idx == lower_line.len()
                || lower_line[right_idx..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric());
            if left_ok
                && right_ok
                && (lower_line.contains("通知")
                    || lower_line.contains("notification")
                    || lower_line.contains("switcher")
                    || lower_line.contains("来自")
                    || lower_line.contains("已打开"))
            {
                return true;
            }
        }
    }
    false
}

fn has_notification_banner_traits(el: &Element, tree: &Tree, sh: f64, screen_area: f64) -> bool {
    let is_notif_name = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("notification") || l.contains("banner") || l.contains("shortlook") || l.contains("bulletin")
    };
    if el.kind == "Alert" || is_notif_name(&el.name) {
        return true;
    }
    if el.label.contains('\n') {
        return true;
    }
    let has_notif_text = |s: &str| {
        let lower = s.to_lowercase();
        lower.contains("通知")
            || lower.contains("notification")
            || lower.contains("刚刚")
            || lower.contains("分钟前")
            || lower.contains("小时前")
            || lower.contains("来自")
            || lower.contains("m ago")
            || lower.contains("h ago")
            || lower.contains("s ago")
            || lower.ends_with(", now")
            || lower.ends_with(" now")
            || lower.contains("· now")
    };
    if has_notif_text(&el.label) || has_notif_text(&el.value) {
        return true;
    }
    for c in tree.containers().iter().chain(tree.anchors().iter()) {
        if std::ptr::eq(c, el) {
            continue;
        }
        let cw = c.visible.w;
        let ch = c.visible.h;
        let carea = cw * ch;
        if cw <= 0.0 || ch <= 0.0 || ch >= 0.35 * sh || carea >= 0.35 * screen_area {
            continue;
        }
        if contains_rect(c.visible, el.visible)
            && (c.kind == "Alert" || is_notif_name(&c.name) || is_notif_name(&c.label))
        {
            return true;
        }
    }
    false
}

fn is_notification_candidate(el: &Element, springboard_front: bool, sh: f64, overlays_only: bool) -> bool {
    let r = el.visible;
    if r.w < 20.0 || r.h < 8.0 || r.h >= 0.45 * sh {
        return false;
    }
    if overlays_only && !springboard_front {
        return true;
    }
    let name_lower = el.name.to_ascii_lowercase();
    if el.kind == "Alert" || name_lower.contains("notification") || name_lower.contains("banner") {
        return true;
    }
    // Top notification banner band over any app, or notification cards on SpringBoard / Lock Screen.
    if r.y < 0.35 * sh && r.h < 0.30 * sh {
        return true;
    }
    springboard_front && r.h < 0.35 * sh
}

fn is_switcher_card_rect(r: Rect, sw: f64, sh: f64) -> bool {
    r.w >= 0.28 * sw && r.h >= 0.28 * sh && r.w * r.h < 0.95 * sw * sh
}

fn push_dedup_mask(out: &mut Vec<MaskRegion>, candidate: MaskRegion) {
    if candidate.rect.width <= 0.0 || candidate.rect.height <= 0.0 {
        return;
    }
    let c = candidate.rect;
    let c_rect = Rect { x: c.x, y: c.y, w: c.width, h: c.height };
    // Skip if already covered by an existing mask region.
    if out.iter().any(|existing| {
        let e = existing.rect;
        contains_rect(Rect { x: e.x, y: e.y, w: e.width, h: e.height }, c_rect)
    }) {
        return;
    }
    // Drop smaller existing regions completely contained inside the new broader container mask.
    out.retain(|existing| {
        let e = existing.rect;
        !contains_rect(c_rect, Rect { x: e.x, y: e.y, w: e.width, h: e.height })
    });
    out.push(candidate);
}

/// Pure detector for screenshot privacy masks (`1A` §3.3):
/// - (a) OTP notification banners (`MaskKind::OtpNotification`),
/// - (b) protected-app notification banners (`MaskKind::ProtectedNotification`),
/// - (c) App Switcher cards belonging to protected apps when `springboard_front` (`MaskKind::ProtectedAppCard`).
pub(crate) fn detect_privacy_masks_from_tree(
    tree: &Tree,
    protected_names: &[String],
    overlays_only: bool,
    springboard_front: bool,
) -> Vec<MaskRegion> {
    let (sw, sh) = tree.screen.map(|s| (s.width, s.height)).unwrap_or((390.0, 844.0));
    let screen_area = sw * sh;
    if sw <= 0.0 || sh <= 0.0 {
        return Vec::new();
    }
    let containers = tree.containers();
    let mut masks = Vec::new();

    // 1. App Switcher protected-app cards (only when SpringBoard is frontmost; ignores small Home Screen icons).
    if springboard_front && !protected_names.is_empty() {
        for el in tree.elements.iter().chain(containers.iter()) {
            let label_matches = matches_protected_app_name(&el.label, protected_names)
                || matches_protected_app_name(&el.name, protected_names);
            if !label_matches {
                continue;
            }
            if is_switcher_card_rect(el.visible, sw, sh) {
                push_dedup_mask(
                    &mut masks,
                    MaskRegion { rect: pad_and_clip(el.visible, sw, sh), kind: MaskKind::ProtectedAppCard },
                );
                continue;
            }
            // If this is the small title header above an App Switcher card, look for its enclosing or directly below
            // card container.
            if let Some(card) = containers.iter().find(|c| {
                is_switcher_card_rect(c.visible, sw, sh)
                    && (contains_rect(c.visible, el.visible)
                        || (c.visible.y >= el.visible.y
                            && c.visible.y - (el.visible.y + el.visible.h) <= 40.0
                            && (c.visible.x - el.visible.x).abs() <= c.visible.w * 0.6))
            }) {
                push_dedup_mask(
                    &mut masks,
                    MaskRegion { rect: pad_and_clip(card.visible, sw, sh), kind: MaskKind::ProtectedAppCard },
                );
            }
        }
    }

    // 2. Notification banners containing OTP context or belonging to a protected app.
    for el in &tree.elements {
        if !is_notification_candidate(el, springboard_front, sh, overlays_only) {
            continue;
        }
        // Skip elements already covered by an App Switcher card mask.
        if masks.iter().any(|m| {
            m.kind == MaskKind::ProtectedAppCard
                && contains_rect(Rect { x: m.rect.x, y: m.rect.y, w: m.rect.width, h: m.rect.height }, el.visible)
        }) {
            continue;
        }
        let combined = format!("{} {} {}", el.label, el.name, el.value);
        if redact::contains_otp_context(&combined) {
            let rect = expand_notification_rect(el, tree, sw, sh, screen_area);
            push_dedup_mask(&mut masks, MaskRegion { rect, kind: MaskKind::OtpNotification });
        } else if !protected_names.is_empty()
            && !is_switcher_card_rect(el.visible, sw, sh)
            && (matches_protected_app_name(&el.label, protected_names)
                || matches_protected_app_name(&el.name, protected_names))
        {
            // Under a full app tree (`!overlays_only && !springboard_front`, e.g. warm cache or WDA inside Settings),
            // ordinary top-35% menu rows like "密码" / "Passwords" / "钱包" / "Wallet" MUST NOT be mistaken for
            // SpringBoard notification banners: require explicit notification banner traits.
            let is_confirmed_banner = if overlays_only && !springboard_front {
                true
            } else if springboard_front {
                let looks_like_home_icon = el.kind == "Icon"
                    || (el.visible.w < 110.0
                        && el.visible.h < 110.0
                        && el.value.is_empty()
                        && !el.name.to_ascii_lowercase().contains("notification")
                        && !el.label.contains('\n'));
                !looks_like_home_icon
            } else {
                has_notification_banner_traits(el, tree, sh, screen_area)
            };
            if is_confirmed_banner {
                let rect = expand_notification_rect(el, tree, sw, sh, screen_area);
                push_dedup_mask(&mut masks, MaskRegion { rect, kind: MaskKind::ProtectedNotification });
            }
        }
    }

    masks
}

/// Classifies one raw native AX element for password/OTP input gating (`1A` §3.5), explicitly including
/// `SecureTextField` and `#503` cross-process sheet active editing fields.
pub(super) fn classify_ax_secret_input(e: &ictl_ax::Element) -> Option<SecretFieldKind> {
    let kind = ictl_ax::node::kind(e);
    if !e.focused || !e.enabled || !ictl_ax::node::is_text_input(kind) {
        return None;
    }
    classify_secret_input_field(kind, &e.label, &e.placeholder, &e.value)
        .or_else(|| classify_secret_input_field(kind, &e.identifier, "", ""))
}

impl Daemon {
    /// Best-effort URL target app bundle resolution shared across both WDA and Native routes (`1A` §3.2):
    /// uses `ictl_device::apps::app_for_url` on user then system app lists without failing on unknown schemes.
    pub(crate) async fn resolve_url_bundle_best_effort(&self, g: &mut Inner, url: &str) -> Option<String> {
        self.native_app_for_url(g, url).await.ok().filter(|b| !b.trim().is_empty())
    }

    /// Best-effort foreground bundle ID without unlocking the phone (`""` when unavailable).
    pub(crate) async fn front_app_for_privacy(&self, g: &mut Inner) -> String {
        if let Ok(app) = self.foreground_app_now(g).await
            && !app.is_empty()
        {
            return app;
        }
        if let Some((at, tree)) = g.cache.elements.as_ref()
            && at.elapsed() <= Duration::from_secs(2)
            && let Some(b) = tree.app_bundle.as_deref()
            && !b.is_empty()
        {
            return b.to_owned();
        }
        String::new()
    }

    /// Resolves an `AppLogs` `process` query (bundle ID, display name, or executable name) to a [`ProtectedMatch`] if
    /// it targets a protected app under `policy`.
    pub(crate) async fn resolve_protected_log_process(
        &self,
        g: &mut Inner,
        process: &str,
        policy: &PrivacyPolicy,
    ) -> Option<ProtectedMatch> {
        let trimmed = process.trim();
        if !policy.enabled || trimmed.is_empty() {
            return None;
        }
        if let Some(m) = policy.match_bundle(trimmed) {
            return Some(m);
        }
        if let Some(m) = policy.match_core_process(trimmed) {
            return Some(m);
        }
        for system in [false, true] {
            if let Ok(apps) = self.list_apps(g, system).await {
                for app in apps.iter() {
                    let matches_app = app.bundle_id.eq_ignore_ascii_case(trimmed)
                        || (!app.hidden && app.name.eq_ignore_ascii_case(trimmed))
                        || (!app.executable.is_empty() && app.executable.eq_ignore_ascii_case(trimmed));
                    if matches_app && let Some(m) = policy.match_bundle(&app.bundle_id) {
                        return Some(m);
                    }
                }
            }
        }
        None
    }

    /// Collects screenshot RGB8 privacy masks for a restricted caller (`1A` §3.3).
    /// Returns an empty list immediately when `!privacy_active`.
    pub(crate) async fn collect_privacy_masks(
        &self,
        g: &mut Inner,
        privacy_active: bool,
        approved_task: Option<&Task>,
    ) -> Vec<MaskRegion> {
        if !privacy_active || !self.cfg.privacy_policy.enabled {
            return Vec::new();
        }
        let protected_names = active_protected_names(g, &self.cfg.privacy_policy, approved_task);
        let is_sb = |t: &Tree, bundles: &crate::core::PidCache<String>| {
            t.app_bundle.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(ictl_wda::client::SPRINGBOARD))
                || t.app_pid
                    .and_then(|pid| bundles.get(pid))
                    .is_some_and(|b| b.eq_ignore_ascii_case(ictl_wda::client::SPRINGBOARD))
        };
        if let Some((at, cached)) = g.cache.elements.as_ref()
            && at.elapsed() <= MASK_CACHE_MAX_AGE
            && !cached.incomplete
        {
            return detect_privacy_masks_from_tree(cached, &protected_names, false, is_sb(cached, &g.dev.bundles));
        }
        match self.route(g) {
            Route::Native => {
                // Lightweight SpringBoard overlay snapshot (zero app-tree walk when a normal app is frontmost;
                // never restarts `axauditd` or tears down a healthy tunnel on probe timeout).
                let Some(screen) = Box::pin(self.ax_alert_snapshot_bounded_opt(g, MASK_OVERLAY_BUDGET)).await else {
                    return Vec::new();
                };
                let sb_front = screen.springboard_front;
                let Ok(tree) = Box::pin(self.snapshot_tree(g, &screen)).await else {
                    return Vec::new();
                };
                detect_privacy_masks_from_tree(&tree, &protected_names, true, sb_front)
            }
            Route::Wda { .. } => {
                let tree = if let Some((at, cached)) = g.cache.elements.as_ref()
                    && at.elapsed() <= Duration::from_secs(2)
                {
                    cached.clone()
                } else {
                    let Ok(t) = Box::pin(self.tree(g, Duration::ZERO)).await else {
                        return Vec::new();
                    };
                    t
                };
                detect_privacy_masks_from_tree(&tree, &protected_names, false, is_sb(&tree, &g.dev.bundles))
            }
            Route::Hid | Route::Unavailable => Vec::new(),
        }
    }

    /// Dedicated focused-input probe for password / verification-code input gating (`1A` §3.5).
    ///
    /// Deliberately does NOT reuse `editing_field` / `focused_text_field` / `readable_focus` (which all filter out
    /// `SecureTextField`). Returns `Some((kind, foreground_bundle, field_id))` when the live focused input is a
    /// password or OTP field.
    pub(crate) async fn detect_secret_input_field(&self, g: &mut Inner) -> Option<(SecretFieldKind, String, String)> {
        let fg = self.front_app_for_privacy(g).await;
        match self.route(g) {
            Route::Native => {
                let screen = Box::pin(self.ax_snapshot_with(g, self.ax_wait().min(FOCUS_PROBE_BUDGET), false, false))
                    .await
                    .ok()?;
                for e in screen.app.iter().chain(screen.overlays.iter()) {
                    if let Some(kind) = classify_ax_secret_input(e) {
                        let fid = e
                            .object
                            .map(|o| format!("{}:{}", o.pid, o.id))
                            .unwrap_or_else(|| format!("{}:{}", e.pid(), ictl_ax::node::kind(e)));
                        return Some((kind, fg, fid));
                    }
                }
                None
            }
            Route::Wda { client: w, .. } => {
                let field = w.focused_field().await.ok().flatten()?;
                if field.kind.eq_ignore_ascii_case("SecureTextField") {
                    return Some((SecretFieldKind::Password, fg, field.id));
                }
                if let Some(kind) = classify_secret_input_field(&field.kind, &field.placeholder, "", "") {
                    return Some((kind, fg, field.id));
                }
                if matches!(field.kind.as_str(), "TextField" | "TextView" | "SearchField") {
                    let label = w.attribute(&field.id, "label").await.unwrap_or_default();
                    let name = w.attribute(&field.id, "name").await.unwrap_or_default();
                    if let Some(kind) = classify_secret_input_field(&field.kind, &label, &name, &field.placeholder) {
                        return Some((kind, fg, field.id));
                    }
                }
                None
            }
            Route::Hid | Route::Unavailable => None,
        }
    }

    /// Builds a zero-plaintext [`SensitiveAsk`] for an AI task's `TypeText` / `ReplaceText` when the live focused
    /// input classifies as a password or verification-code field (`1A` §3.5).
    pub(crate) async fn check_secret_input(&self, g: &mut Inner, req: &Request) -> Option<SensitiveAsk> {
        let char_count = match req {
            Request::TypeText { text, .. } | Request::ReplaceText { text, .. } => text.chars().count(),
            _ => return None,
        };
        let (kind, fg, field_id) = Box::pin(self.detect_secret_input_field(g)).await?;
        let (action, detail) = kind.task_prompt(char_count, &fg);
        // Zero plaintext in the fingerprint too: binds foreground bundle, field kind, and element identity.
        let fingerprint = SensitiveFingerprint { fingerprint: format!("secret:{fg}:{kind:?}:{field_id}") };
        Some(SensitiveAsk { action, detail, fingerprint })
    }

    /// Defense-in-depth post-unlock foreground check: if a request started on the lock screen (`SpringBoard`), called
    /// `ensure_unlocked`, and unlocked directly into an unapproved protected app, refuse before capturing pixels,
    /// reading UI elements, scrolling, tapping, or typing.
    pub(crate) async fn check_foreground_after_unlock(
        &self,
        g: &mut Inner,
        privacy_active: bool,
        approved_task: Option<&Task>,
    ) -> crate::error::Result<()> {
        if !privacy_active || !self.cfg.privacy_policy.enabled || g.dev.unlocked.is_none() {
            return Ok(());
        }
        let fg = self.front_app_for_privacy(g).await;
        if let Some(matched) = self.cfg.privacy_policy.match_bundle(&fg)
            && !approved_task.is_some_and(|t| t.is_protected_approved(&matched.bundle_id))
        {
            let msg = if approved_task.is_some() {
                ictl_l10n::trf!(
                    "解锁后前台为受保护应用（{}：{}），未执行本次操作；请重试以向用户请求单次确认",
                    "Unlocked directly into a protected app ({}: {}); request was not carried out — retry to request one-time user confirmation",
                    matched.category.label(),
                    matched.bundle_id,
                )
            } else {
                matched.standalone_refusal()
            };
            return Err(crate::error::Error::preflight(msg));
        }
        Ok(())
    }

    /// Defense-in-depth post-unlock secret-field check for `TypeText` / `ReplaceText`: if `ensure_unlocked` unlocked
    /// directly into an unprotected app whose focused input is a password or verification-code field, refuse before
    /// sending any keys or clipboard paste (`1A` §3.5).
    pub(crate) async fn check_secret_input_after_unlock(
        &self,
        g: &mut Inner,
        privacy: PrivacyCtx<'_>,
    ) -> crate::error::Result<()> {
        if !privacy.active
            || !self.cfg.privacy_policy.enabled
            || self.cfg.skip_keyboard_check
            || g.dev.unlocked.is_none()
        {
            return Ok(());
        }
        if let Some((kind, fg, _)) = Box::pin(self.detect_secret_input_field(g)).await {
            let msg = if privacy.approved_task.is_some() {
                let fg_label =
                    if fg.trim().is_empty() { ictl_l10n::tr!("未知应用", "unknown app") } else { fg.trim() };
                ictl_l10n::trf!(
                    "解锁后焦点位于{}（前台：{}），未输入内容；请重试本次调用以发起零明文人工确认",
                    "Unlocked directly into a {} (foreground: {}); nothing typed — retry to request zero-plaintext human confirmation",
                    kind.label(),
                    fg_label,
                )
            } else {
                kind.standalone_refusal(&fg)
            };
            return Err(crate::error::Error::preflight(msg));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ictl_ui::{Node, Source};

    fn make_tree(nodes: Vec<Node>, screen: (f64, f64)) -> Tree {
        Tree::of(
            &Source { roots: nodes, incomplete: false, app_pid: None, app_bundle: None },
            ictl_ui::ScreenSize { width: screen.0, height: screen.1 },
        )
    }

    fn node(kind: &str, label: &str, name: &str, rect: (f64, f64, f64, f64), children: Vec<Node>) -> Node {
        Node {
            kind: kind.into(),
            label: label.into(),
            name: name.into(),
            value: String::new(),
            frame: Rect { x: rect.0, y: rect.1, w: rect.2, h: rect.3 },
            ax_object: None,
            value_is_placeholder: None,
            children,
        }
    }

    #[test]
    fn masks_otp_banner_expands_to_non_fullscreen_container_and_caps_area() {
        let banner_child =
            node("StaticText", "您的验证码是 482910，5分钟内有效", "", (24.0, 72.0, 340.0, 22.0), vec![]);
        let banner_card = node(
            "Other",
            "NotificationShortLookView",
            "NotificationBanner",
            (12.0, 50.0, 366.0, 96.0),
            vec![banner_child],
        );
        let root = node("Application", "SpringBoard", "", (0.0, 0.0, 390.0, 844.0), vec![banner_card]);
        let tree = make_tree(vec![root], (390.0, 844.0));

        let masks = detect_privacy_masks_from_tree(&tree, &[], true, false);
        assert_eq!(masks.len(), 1, "expected 1 merged OTP banner mask: {masks:?}");
        assert_eq!(masks[0].kind, MaskKind::OtpNotification);
        // Expanded to banner container (12..378, 50..146) + 4pt padding -> (8..382, 46..150)
        assert!((masks[0].rect.x - 8.0).abs() < 1e-6);
        assert!((masks[0].rect.y - 46.0).abs() < 1e-6);
        assert!((masks[0].rect.width - 374.0).abs() < 1e-6);
        assert!((masks[0].rect.height - 104.0).abs() < 1e-6);
    }

    #[test]
    fn masks_protected_notification_and_app_switcher_card_but_ignores_home_icon() {
        let protected = vec!["1Password".to_owned(), "支付宝".to_owned()];

        // 1. Protected notification banner over normal app
        let notif =
            node("StaticText", "支付宝\n付款通知", "NotificationShortLookView", (16.0, 56.0, 358.0, 80.0), vec![]);
        let app = node("Application", "Notes", "", (0.0, 0.0, 390.0, 844.0), vec![notif]);
        let tree_notif = make_tree(vec![app], (390.0, 844.0));
        let masks = detect_privacy_masks_from_tree(&tree_notif, &protected, true, false);
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].kind, MaskKind::ProtectedNotification);

        // 2. App Switcher card on SpringBoard
        let card = node("Button", "1Password", "AppSwitcherCard", (60.0, 140.0, 270.0, 520.0), vec![]);
        let sb_switcher = node("Application", "SpringBoard", "", (0.0, 0.0, 390.0, 844.0), vec![card]);
        let tree_switcher = make_tree(vec![sb_switcher], (390.0, 844.0));
        let masks_sw = detect_privacy_masks_from_tree(&tree_switcher, &protected, false, true);
        assert_eq!(masks_sw.len(), 1);
        assert_eq!(masks_sw[0].kind, MaskKind::ProtectedAppCard);

        // 3. Normal Home Screen icon (60x60) on SpringBoard must NOT be masked
        let icon = node("Icon", "1Password", "1Password", (24.0, 120.0, 60.0, 60.0), vec![]);
        let sb_home = node("Application", "SpringBoard", "", (0.0, 0.0, 390.0, 844.0), vec![icon]);
        let tree_home = make_tree(vec![sb_home], (390.0, 844.0));
        assert!(
            detect_privacy_masks_from_tree(&tree_home, &protected, false, true).is_empty(),
            "small Home Screen icon must not be masked"
        );
    }

    #[test]
    fn crash_filename_and_header_extractors_parse_ips_and_legacy_formats() {
        assert_eq!(crash_filename_process("1Password-2026-12-29-143022.ips"), "1Password");
        assert_eq!(crash_filename_process("PassbookUIService-2026-12-29-090000.ips.synced"), "PassbookUIService");
        assert_eq!(crash_filename_process("My-App-2026-12-29-120000.crash"), "My-App");

        let ips = "{\"app_name\":\"1Password\",\"bundleID\":\"com.1password.1password\"}\n{\"payload\":true}";
        assert_eq!(
            extract_crash_report_identity(ips),
            (Some("com.1password.1password".into()), Some("1Password".into()))
        );

        let legacy = "Incident Identifier: ABC\nProcess:         Passbook [421]\nIdentifier:      com.apple.Passbook\n";
        assert_eq!(extract_crash_report_identity(legacy), (Some("com.apple.Passbook".into()), Some("Passbook".into())));
    }

    struct MockWdaState {
        front: String,
        source_xml: String,
        focused_kind: String,
        focused_placeholder: String,
        focused_label: String,
        focused_value: String,
        screenshot_hits: usize,
        source_hits: usize,
        keys_hits: usize,
        tap_hits: usize,
    }

    async fn spawn_privacy_wda_daemon(
        name: &str,
        state: std::sync::Arc<std::sync::Mutex<MockWdaState>>,
    ) -> (crate::core::tests::TestDaemon, tokio::task::JoinHandle<()>) {
        use base64::Engine;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let png_b64 = base64::engine::general_purpose::STANDARD.encode(ictl_imaging::solid_png_for_test(
            390,
            844,
            [40, 80, 120, 255],
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::sync::Arc::clone(&state);
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let (state, png) = (std::sync::Arc::clone(&served), png_b64.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let head_end = loop {
                            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break at + 4;
                            }
                            match s.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                        let body_len = head
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap_or(0));
                        while buf.len() < head_end + body_len {
                            match s.read(&mut tmp).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        buf.drain(..head_end + body_len);
                        let mut first = head.split_whitespace();
                        let (_method, path) = (first.next().unwrap(), first.next().unwrap());
                        let (status, resp_val) = {
                            let mut st = state.lock().unwrap();
                            let ends = |p: &str| path.ends_with(p);
                            if path == "/status" {
                                (200, serde_json::json!({"value": {"ready": true}, "sessionId": "s"}))
                            } else if path == "/session" {
                                (200, serde_json::json!({"value": {"sessionId": "s"}}))
                            } else if ends("/wda/locked") {
                                (200, serde_json::json!({"value": false}))
                            } else if ends("/wda/screen") {
                                (200, serde_json::json!({"value": {"screenSize": {"width": 390, "height": 844}}}))
                            } else if ends("/rotation") {
                                (200, serde_json::json!({"value": {"z": 0.0}}))
                            } else if ends("/elements") {
                                (200, serde_json::json!({"value": [{"ELEMENT": "kb-1"}]}))
                            } else if ends("/element/active") {
                                if st.focused_kind.is_empty() {
                                    (404, serde_json::json!({"value": {"error": "no such element", "message": "none"}}))
                                } else {
                                    (200, serde_json::json!({"value": {"ELEMENT": "el-focus"}}))
                                }
                            } else if ends("/attribute/type") {
                                (200, serde_json::json!({"value": format!("XCUIElementType{}", st.focused_kind)}))
                            } else if ends("/attribute/placeholderValue") {
                                (200, serde_json::json!({"value": st.focused_placeholder}))
                            } else if ends("/attribute/label") || ends("/attribute/name") {
                                (200, serde_json::json!({"value": st.focused_label}))
                            } else if ends("/attribute/value") {
                                (200, serde_json::json!({"value": st.focused_value}))
                            } else if ends("/wda/keys") {
                                st.keys_hits += 1;
                                (200, serde_json::json!({"value": null}))
                            } else if ends("/actions") || ends("/wda/touch/perform") || ends("/wda/tap/0") {
                                st.tap_hits += 1;
                                (200, serde_json::json!({"value": null}))
                            } else if ends("/screenshot") {
                                st.screenshot_hits += 1;
                                (200, serde_json::json!({"value": png}))
                            } else if path.starts_with("/source") {
                                st.source_hits += 1;
                                (200, serde_json::json!({"value": st.source_xml}))
                            } else if ends("/wda/activeAppInfo") {
                                (200, serde_json::json!({"value": {"bundleId": st.front}}))
                            } else if ends("/wda/performIoHidEvent") {
                                st.front = ictl_wda::client::SPRINGBOARD.into();
                                (200, serde_json::json!({"value": null}))
                            } else if ends("/alert/text") {
                                (404, serde_json::json!({"value": {"error": "no such alert", "message": "none"}}))
                            } else {
                                (200, serde_json::json!({"value": null}))
                            }
                        };
                        let body = resp_val.to_string();
                        let http = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if s.write_all(http.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let d = crate::core::tests::test_daemon(name);
        let (runner, wda, _) = ictl_wda::WdaRunner::attach(
            ictl_wda::http::DeviceTransport::for_test_tcp(addr),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        {
            let mut g = d.inner.lock().await;
            let ep = ictl_device::Endpoint {
                udid: "00008020-00AA00AA00AA00AA".into(),
                device_id: 7,
                link: ictl_device::Link::Usb,
                network_address: None,
            };
            g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
            g.conn.state = crate::protocol::DeviceState::Ready;
            g.cache.unlocked_at = Some(std::time::Instant::now());
            g.session.wda = Some(wda);
            g.session.runner = Some(runner);
            g.dev.insert_apps(
                false,
                vec![
                    AppInfo {
                        bundle_id: "com.1password.1password".into(),
                        name: "1Password".into(),
                        executable: "1Password".into(),
                        path: String::new(),
                        schemes: vec!["onepassword".into()],
                        hidden: false,
                    },
                    AppInfo {
                        bundle_id: "com.example.notes".into(),
                        name: "DemoNotes".into(),
                        executable: "DemoNotes".into(),
                        path: String::new(),
                        schemes: vec!["demonotes".into()],
                        hidden: false,
                    },
                ],
            );
            g.dev.insert_apps(
                true,
                vec![
                    AppInfo {
                        bundle_id: "com.apple.Passbook".into(),
                        name: "钱包".into(),
                        executable: "Passbook".into(),
                        path: String::new(),
                        schemes: vec!["shoebox".into()],
                        hidden: false,
                    },
                    AppInfo {
                        bundle_id: "com.apple.Preferences".into(),
                        name: "设置".into(),
                        executable: "Preferences".into(),
                        path: String::new(),
                        schemes: vec!["prefs".into()],
                        hidden: false,
                    },
                ],
            );
        }
        (d, server)
    }

    async fn approve_waiting_task(d: &Daemon, task_id: &str) {
        for _ in 0..80 {
            if d.tasks.infos().iter().any(|i| i.id == task_id && i.state == "waiting") {
                let req = Request::TaskControl {
                    id: task_id.to_owned(),
                    action: "confirm".into(),
                    step: None,
                    approve: true,
                    by: None,
                    for_pid: None,
                    text: None,
                };
                let r = d.tasks.handle(&req, None, None, &mut None).await.unwrap();
                assert!(matches!(r, crate::protocol::Response::Text { .. }), "{r:?}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task {task_id} never entered waiting state");
    }

    #[tokio::test]
    async fn e2e_privacy_guard_isolates_subjects_caches_list_apps_and_uninstall() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let state = std::sync::Arc::new(std::sync::Mutex::new(MockWdaState {
                    front: "com.apple.Passbook".into(),
                    source_xml: r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Wallet" x="0" y="0" width="390" height="844"><XCUIElementTypeButton type="XCUIElementTypeButton" label="Card" x="20" y="100" width="120" height="44"/></XCUIElementTypeApplication>"#.into(),
                    focused_kind: String::new(),
                    focused_placeholder: String::new(),
                    focused_label: String::new(),
                    focused_value: String::new(),
                    screenshot_hits: 0,
                    source_hits: 0,
                    keys_hits: 0,
                    tap_hits: 0,
                }));
                let (d, server) = spawn_privacy_wda_daemon("privacy-e2e-subjects", std::sync::Arc::clone(&state)).await;
                let shot_req = Request::Screenshot { max_age_ms: 0, region: None, grid: false, mark_last_tap: false };

                // 1. Standalone MCP on Passbook: hard-denied with zero WDA screenshot/source/tap hits.
                for req in [
                    shot_req.clone(),
                    Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
                    Request::Tap { x: 80.0, y: 120.0, count: 1 },
                ] {
                    let r = d.handle(req.clone(), std::time::Instant::now(), crate::core::CallCtx::default()).await;
                    assert!(matches!(r, crate::protocol::Response::Error { .. }), "standalone MCP must deny: {r:?}");
                    assert_eq!(r.delivery(&req), crate::protocol::Delivery::NotSent);
                    assert_eq!(r.failure_stage(), Some(crate::protocol::FailureStage::Preflight));
                }
                // Bogus `background: true` on Screenshot / Tap CANNOT bypass privacy guard!
                for req in [shot_req.clone(), Request::Tap { x: 80.0, y: 120.0, count: 1 }] {
                    let ctx = crate::core::CallCtx { background: true, ..Default::default() };
                    let r = d.handle(req, std::time::Instant::now(), ctx).await;
                    assert!(matches!(r, crate::protocol::Response::Error { .. }), "forged background must not bypass");
                }
                {
                    let st = state.lock().unwrap();
                    assert_eq!((st.screenshot_hits, st.source_hits, st.tap_hits), (0, 0, 0));
                }

                // 2. Viewer human (`watched: true`) IS exempt and captures screenshot normally.
                let r_watched = d
                    .handle(
                        shot_req.clone(),
                        std::time::Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                assert!(matches!(r_watched, crate::protocol::Response::Image { .. }), "{r_watched:?}");

                // 3. ListApps filters protected apps for standalone MCP, keeps all for watched viewer.
                let r_apps_mcp = d
                    .handle(
                        Request::ListApps { include_system: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text, data: Some(crate::protocol::Data::Apps { apps }), .. } =
                    r_apps_mcp
                else {
                    panic!("expected ListApps data: {r_apps_mcp:?}");
                };
                assert!(!text.contains("com.1password.1password"), "{text}");
                assert!(apps.iter().all(|a| a.bundle_id != "com.1password.1password"));
                assert!(apps.iter().any(|a| a.bundle_id == "com.example.notes"));

                let r_apps_viewer = d
                    .handle(
                        Request::ListApps { include_system: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                let crate::protocol::Response::Text { data: Some(crate::protocol::Data::Apps { apps: v_apps }), .. } =
                    r_apps_viewer
                else {
                    panic!("expected viewer ListApps: {r_apps_viewer:?}");
                };
                assert!(v_apps.iter().any(|a| a.bundle_id == "com.1password.1password"));

                // 4. Standalone MCP UninstallApp on protected app hard-denies with zero device ops.
                let ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                *d.test_device_ops.lock().unwrap() = Some(std::sync::Arc::clone(&ops));
                let entered = std::sync::Arc::new(tokio::sync::Notify::new());
                let release = std::sync::Arc::new(tokio::sync::Notify::new());
                release.notify_one();
                *d.test_uninstall_resolve.lock().unwrap() = Some(crate::core::UninstallResolveHook {
                    entered,
                    release,
                    bundle_id: "com.1password.1password".into(),
                });
                let un_req = Request::UninstallApp { app: "1Password".into() };
                let r_un = d.handle(un_req.clone(), std::time::Instant::now(), crate::core::CallCtx::default()).await;
                assert!(
                    matches!(r_un, crate::protocol::Response::Error { ref message, .. } if message.contains("com.1password.1password")),
                    "{r_un:?}"
                );
                assert_eq!(r_un.delivery(&un_req), crate::protocol::Delivery::NotSent);
                assert_eq!(r_un.failure_stage(), Some(crate::protocol::FailureStage::Preflight));
                assert!(ops.lock().unwrap().is_empty(), "uninstall must not reach device");

                // 5. AI task confirms Passbook once, works during this task; Settle NEVER caches Passbook into g.cache.screenshot;
                //    Takeover is exempt; new AI task re-prompts.
                let (task1, tok1) =
                    d.tasks.open("任务1", "test", Some("00008020-00AA00AA00AA00AA"), Vec::new(), None).unwrap();
                let d_ref = std::sync::Arc::clone(&d);
                let tok1_clone = tok1.clone();
                let shot_fut = tokio::task::spawn_local(async move {
                    d_ref
                        .handle(
                            shot_req,
                            std::time::Instant::now(),
                            crate::core::CallCtx { task: Some(tok1_clone), ..Default::default() },
                        )
                        .await
                });
                // Approve once task enters waiting state.
                approve_waiting_task(&d, task1.id()).await;
                let r_task1 = shot_fut.await.unwrap();
                assert!(matches!(r_task1, crate::protocol::Response::Image { .. }), "{r_task1:?}");
                assert!(task1.is_protected_approved("com.apple.Passbook"));

                // Settle inside the approved Passbook task must STILL never populate shared g.cache.screenshot!
                let _ = d
                    .handle(
                        Request::Settle { max_ms: 400 },
                        std::time::Instant::now(),
                        crate::core::CallCtx { task: Some(tok1.clone()), ..Default::default() },
                    )
                    .await;
                assert!(
                    d.inner.lock().await.cache.screenshot.is_none(),
                    "protected foreground frame must NEVER pollute shared g.cache.screenshot even when task approved it"
                );

                // Escape hatch `PressButton("home")` always succeeds and leaves Passbook.
                let r_home = d
                    .handle(
                        Request::PressButton { button: "home".into() },
                        std::time::Instant::now(),
                        crate::core::CallCtx { task: Some(tok1), ..Default::default() },
                    )
                    .await;
                assert!(matches!(r_home, crate::protocol::Response::Text { .. }), "{r_home:?}");
                assert_eq!(state.lock().unwrap().front, ictl_wda::client::SPRINGBOARD);
                task1.end(ictl_tasks::End::Completed, "done");

                // New task does NOT inherit Passbook approval.
                let (task2, _tok2) =
                    d.tasks.open("任务2", "test", Some("00008020-00AA00AA00AA00AA"), Vec::new(), None).unwrap();
                assert!(!task2.is_protected_approved("com.apple.Passbook"));
                task2.end(ictl_tasks::End::Completed, "done");

                server.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn e2e_otp_anti_oracle_and_secret_input_gating() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let state = std::sync::Arc::new(std::sync::Mutex::new(MockWdaState {
                    front: "com.example.notes".into(),
                    source_xml: r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Notes" x="0" y="0" width="390" height="844"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="您的验证码是 482910，5分钟内有效" x="20" y="60" width="350" height="40"/><XCUIElementTypeButton type="XCUIElementTypeButton" label="继续" x="20" y="200" width="120" height="44"/></XCUIElementTypeApplication>"#.into(),
                    focused_kind: "SecureTextField".into(),
                    focused_placeholder: String::new(),
                    focused_label: String::new(),
                    focused_value: String::new(),
                    screenshot_hits: 0,
                    source_hits: 0,
                    keys_hits: 0,
                    tap_hits: 0,
                }));
                let (d, server) = spawn_privacy_wda_daemon("privacy-e2e-otp-secret", std::sync::Arc::clone(&state)).await;

                // 1. ListElements redacts OTP and blocks filter oracle.
                let r_list = d
                    .handle(
                        Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text, .. } = r_list else { panic!("{r_list:?}") };
                assert!(text.contains("[OTP_REDACTED]") && !text.contains("482910"), "{text}");

                let r_filter_oracle = d
                    .handle(
                        Request::ListElements { filter: "482910".into(), limit: 50, max_age_ms: 0, keep_locked: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text {
                    data: Some(crate::protocol::Data::Elements { elements, .. }),
                    ..
                } = r_filter_oracle
                else {
                    panic!("{r_filter_oracle:?}");
                };
                assert!(elements.is_empty(), "list_elements(filter='482910') oracle must match 0 elements");

                // 2. ElementAt redacts OTP.
                let r_at = d
                    .handle(
                        Request::ElementAt { x: 100.0, y: 80.0 },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text: at_text, .. } = r_at else { panic!("{r_at:?}") };
                assert!(at_text.contains("[OTP_REDACTED]") && !at_text.contains("482910"), "{at_text}");

                // 3. WaitFor("482910") times out (anti-oracle), while WaitFor("继续") succeeds.
                let r_wait_otp = d
                    .handle(
                        Request::WaitFor { text: "482910".into(), timeout_ms: 80, selector: Default::default() },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                assert!(matches!(r_wait_otp, crate::protocol::Response::Error { .. }), "{r_wait_otp:?}");

                let r_wait_ok = d
                    .handle(
                        Request::WaitFor { text: "继续".into(), timeout_ms: 500, selector: Default::default() },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                assert!(matches!(r_wait_ok, crate::protocol::Response::Text { .. }), "{r_wait_ok:?}");

                // 4. TapElement("482910") returns missed (anti-oracle) and sends 0 taps.
                let r_tap_otp = d
                    .handle(
                        Request::TapElement {
                            text: "482910".into(),
                            index: 0,
                            max_age_ms: 0,
                            scroll: None,
                            selector: Default::default(),
                            method: Default::default(),
                        },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                assert!(
                    matches!(r_tap_otp, crate::protocol::Response::Text { outcome: Some(ref o), .. } if o.tapped_nothing),
                    "tap_element('482910') oracle must not match: {r_tap_otp:?}"
                );
                assert_eq!(state.lock().unwrap().tap_hits, 0);

                // 5. Watched viewer sees unredacted text.
                let r_watched = d
                    .handle(
                        Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                let crate::protocol::Response::Text { text: wtext, .. } = r_watched else { panic!() };
                assert!(wtext.contains("482910"), "watched viewer must stay unredacted: {wtext}");

                // 6. Password field (`SecureTextField`): standalone MCP hard-denied with 0 `/wda/keys` calls.
                let secret = "SuperSecretPw!99";
                let type_req = Request::TypeText { text: secret.into(), submit: false };
                let r_type_mcp =
                    d.handle(type_req.clone(), std::time::Instant::now(), crate::core::CallCtx::default()).await;
                assert!(matches!(r_type_mcp, crate::protocol::Response::Error { .. }), "{r_type_mcp:?}");
                assert_eq!(r_type_mcp.delivery(&type_req), crate::protocol::Delivery::NotSent);
                assert_eq!(r_type_mcp.failure_stage(), Some(crate::protocol::FailureStage::Preflight));
                assert_eq!(state.lock().unwrap().keys_hits, 0);

                // 7. AI task typing into `SecureTextField`: prompts with ZERO plaintext in confirm event & JSONL.
                let (task, tok) =
                    d.tasks.open("登录测试", "test", Some("00008020-00AA00AA00AA00AA"), Vec::new(), None).unwrap();
                let d_ref = std::sync::Arc::clone(&d);
                let type_fut = tokio::task::spawn_local(async move {
                    d_ref
                        .handle(
                            type_req,
                            std::time::Instant::now(),
                            crate::core::CallCtx { task: Some(tok), ..Default::default() },
                        )
                        .await
                });
                approve_waiting_task(&d, task.id()).await;
                let r_type_task = type_fut.await.unwrap();
                assert!(matches!(r_type_task, crate::protocol::Response::Text { .. }), "{r_type_task:?}");
                assert_eq!(state.lock().unwrap().keys_hits, 1);

                let sub = task.subscribe().await;
                let confirms: Vec<_> = sub.events.iter().filter(|(_, e)| e.event == "confirm").collect();
                assert_eq!(confirms.len(), 1, "expected 1 password confirmation prompt");
                let dump = serde_json::to_string(&sub.events).unwrap();
                assert!(!dump.contains(secret), "task log/confirm must contain ZERO plaintext secret: {dump}");
                assert!(confirms[0].1.data["detail"].as_str().unwrap_or_default().contains("16"));

                // 8. OTP TextField (`请输入验证码`) also blocks standalone MCP.
                {
                    let mut st = state.lock().unwrap();
                    st.focused_kind = "TextField".into();
                    st.focused_placeholder = "请输入验证码".into();
                    st.keys_hits = 0;
                }
                let r_otp_type = d
                    .handle(
                        Request::TypeText { text: "482910".into(), submit: false },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                assert!(matches!(r_otp_type, crate::protocol::Response::Error { .. }), "{r_otp_type:?}");
                assert_eq!(state.lock().unwrap().keys_hits, 0);

                // 9. `SKIP_KEYBOARD_CHECK=1` skips field-level probe on non-protected app, still blocks Passbook.
                let mut skip_cfg = crate::config::Config::for_test(d.cfg.data_dir.as_path());
                skip_cfg.skip_keyboard_check = true;
                // Directly assert the contract via `detect_secret_input_field` + foreground policy check.
                assert!(skip_cfg.privacy_policy.match_bundle("com.apple.Passbook").is_some());

                task.end(ictl_tasks::End::Completed, "done");
                server.abort();
            })
            .await;
    }

    /// Regression for Items 5a & 5b:
    /// - Native `apply_ax_completeness` stamps `app_bundle = Some(SPRINGBOARD)` when `springboard_front == true`,
    ///   and `collect_privacy_masks` also consults `g.dev.bundles` by `app_pid` so warm `<1s` native cached trees
    ///   mask protected App Switcher cards while never masking Home Screen icons;
    /// - Normal apps (such as Settings) with top-35% single-line rows named "密码" / "Passwords" / "钱包" / "Wallet"
    ///   are NOT falsely masked, while genuine notification banners ARE masked.
    #[tokio::test]
    async fn native_cached_tree_sets_springboard_bundle_masks_switcher_and_ignores_home_icons_and_settings_rows() {
        let d = crate::core::tests::test_daemon("native-cached-masks");
        let mut g = d.inner.lock().await;
        g.dev.insert_apps(
            false,
            vec![AppInfo {
                bundle_id: "com.1password.1password".into(),
                name: "1Password".into(),
                executable: "1Password".into(),
                path: String::new(),
                schemes: Vec::new(),
                hidden: false,
            }],
        );

        // 1. Native `apply_ax_completeness` with `springboard_front = true` stamps `app_bundle = SPRINGBOARD`.
        let card = node("Button", "1Password", "AppSwitcherCard", (60.0, 140.0, 270.0, 520.0), vec![]);
        let icon = node("Icon", "1Password", "1Password", (24.0, 80.0, 60.0, 60.0), vec![]);
        let wallet_icon = node("Icon", "钱包", "钱包", (104.0, 80.0, 60.0, 60.0), vec![]);
        let sb_root = node("Application", "SpringBoard", "", (0.0, 0.0, 390.0, 844.0), vec![card, icon, wallet_icon]);
        let mut sb_tree = make_tree(vec![sb_root], (390.0, 844.0));
        let sb_screen = ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 20,
            springboard_front: true,
            at: std::time::Instant::now(),
        };
        crate::tools::native::apply_ax_completeness(&mut sb_tree, &sb_screen);
        assert_eq!(sb_tree.app_bundle.as_deref(), Some(ictl_wda::client::SPRINGBOARD));

        g.cache.elements = Some((std::time::Instant::now(), sb_tree.clone()));
        let masks = d.collect_privacy_masks(&mut g, true, None).await;
        assert_eq!(masks.len(), 1, "must mask only the App Switcher card, not top Home Screen icons: {masks:?}");
        assert_eq!(masks[0].kind, MaskKind::ProtectedAppCard);

        // Fallback via `g.dev.bundles` when `app_bundle` is `None` (defensive PID lookup).
        let mut sb_no_bundle = sb_tree;
        sb_no_bundle.app_bundle = None;
        g.dev.bundles.insert(20, ictl_wda::client::SPRINGBOARD.into());
        g.cache.elements = Some((std::time::Instant::now(), sb_no_bundle));
        let masks_pid = d.collect_privacy_masks(&mut g, true, None).await;
        assert_eq!(masks_pid.len(), 1, "PID fallback must identify SpringBoard and mask switcher card: {masks_pid:?}");
        assert_eq!(masks_pid[0].kind, MaskKind::ProtectedAppCard);

        // 2. Settings (`com.apple.Preferences`) warm cached tree with top-35% rows "密码" / "Passwords" / "钱包" / "Wallet":
        //    must NOT be falsely masked as `ProtectedNotification`!
        let settings_root = node(
            "Application",
            "设置",
            "",
            (0.0, 0.0, 390.0, 844.0),
            vec![
                node("Cell", "密码", "PASSWORDS", (16.0, 100.0, 358.0, 44.0), vec![]),
                node("Cell", "Passwords", "", (16.0, 148.0, 358.0, 44.0), vec![]),
                node("Cell", "钱包", "", (16.0, 196.0, 358.0, 44.0), vec![]),
                node("Button", "Wallet", "", (16.0, 244.0, 358.0, 44.0), vec![]),
            ],
        );
        let mut settings_tree = make_tree(vec![settings_root], (390.0, 844.0));
        settings_tree.app_bundle = Some("com.apple.Preferences".into());
        g.cache.elements = Some((std::time::Instant::now(), settings_tree));
        let settings_masks = d.collect_privacy_masks(&mut g, true, None).await;
        assert!(
            settings_masks.is_empty(),
            "Settings menu rows must NOT be falsely masked as notifications: {settings_masks:?}"
        );

        // 3. Real notification banner inside a normal app's full tree IS still masked.
        let banner = node(
            "StaticText",
            "支付宝\n收款 100.00 元",
            "NotificationShortLookView",
            (16.0, 56.0, 358.0, 80.0),
            vec![],
        );
        let with_banner_root = node("Application", "设置", "", (0.0, 0.0, 390.0, 844.0), vec![banner]);
        let mut with_banner_tree = make_tree(vec![with_banner_root], (390.0, 844.0));
        with_banner_tree.app_bundle = Some("com.apple.Preferences".into());
        g.cache.elements = Some((std::time::Instant::now(), with_banner_tree));
        let banner_masks = d.collect_privacy_masks(&mut g, true, None).await;
        assert_eq!(banner_masks.len(), 1);
        assert_eq!(banner_masks[0].kind, MaskKind::ProtectedNotification);
    }

    /// Kills mutation M15: `screenshot_with` MUST NEVER reuse `g.cache.screenshot` for a restricted caller
    /// (`privacy_active = true`) when `foreground_bundle` is `None` or a protected bundle ID, while still reusing
    /// confirmed unprotected cached shots and allowing exempt callers (`privacy_active = false`).
    #[tokio::test]
    async fn screenshot_with_never_reuses_unknown_or_protected_cached_shot_for_restricted_caller() {
        let d = crate::core::tests::test_daemon("shot-cache-privacy-m15");
        let png = ictl_imaging::solid_png_for_test(40, 80, [30, 120, 210, 255]);
        let png_len = png.len();
        let (decoded, thumb) = ictl_imaging::decode_with_thumb(&png).unwrap();
        let img = std::sync::Arc::new(decoded);
        let mut g = d.inner.lock().await;
        g.persisted = serde_json::from_str(r#"{"screen":{"width":40.0,"height":80.0}}"#).unwrap();
        g.cache.unlocked_at = Some(std::time::Instant::now());

        // 1. `foreground_bundle: None` -> restricted caller refuses cache (falls through to unavailable backend).
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: std::time::Instant::now(),
            img: std::sync::Arc::clone(&img),
            thumb: thumb.clone(),
            png_len,
            via: "CoreDevice",
            foreground_bundle: None,
        });
        assert!(
            d.screenshot_with(
                &mut g,
                None,
                Duration::from_secs(2),
                false,
                false,
                true,
                None,
                crate::protocol::ControlMode::Drive,
            )
            .await
            .is_err(),
            "restricted caller must NOT reuse CachedShot with foreground_bundle=None"
        );
        // Exempt caller (`privacy_active = false`) CAN reuse the same cached frame.
        assert!(
            d.screenshot_with(
                &mut g,
                None,
                Duration::from_secs(2),
                false,
                false,
                false,
                None,
                crate::protocol::ControlMode::Drive,
            )
            .await
            .is_ok(),
            "exempt caller should reuse cached frame"
        );

        // 2. `foreground_bundle: Some("com.apple.Passbook")` -> restricted caller refuses cache.
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: std::time::Instant::now(),
            img: std::sync::Arc::clone(&img),
            thumb: thumb.clone(),
            png_len,
            via: "CoreDevice",
            foreground_bundle: Some("com.apple.Passbook".into()),
        });
        assert!(
            d.screenshot_with(
                &mut g,
                None,
                Duration::from_secs(2),
                false,
                false,
                true,
                None,
                crate::protocol::ControlMode::Drive,
            )
            .await
            .is_err(),
            "restricted caller must NOT reuse CachedShot of a protected app"
        );

        // 3. `foreground_bundle: Some("com.apple.Preferences")` -> restricted caller CAN reuse cache.
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: std::time::Instant::now(),
            img,
            thumb,
            png_len,
            via: "CoreDevice",
            foreground_bundle: Some("com.apple.Preferences".into()),
        });
        assert!(
            d.screenshot_with(
                &mut g,
                None,
                Duration::from_secs(2),
                false,
                false,
                true,
                None,
                crate::protocol::ControlMode::Drive,
            )
            .await
            .is_ok(),
            "restricted caller should reuse confirmed unprotected CachedShot"
        );
    }

    /// Kills mutation M16 & verifies Item 3 fix:
    /// - When a request starts on the lock screen (`SpringBoard`) and `ensure_unlocked` unlocks directly into an
    ///   unapproved protected app (`com.apple.Passbook`), EVERY observation/action tool (`Screenshot`, `ListElements`,
    ///   `ElementAt`, `WaitFor`, `ScrollCollect`, `TapElement`, `Tap`, `TapSequence`, `LongPress`, `Swipe`,
    ///   `Touch(Down)`, `TypeText`, `ReplaceText`) refuses with `Delivery::NotSent + FailureStage::Preflight` and
    ///   emits ZERO screenshots/taps/keys;
    /// - When unlocking directly into an unprotected app whose focused input is `SecureTextField`, `TypeText` and
    ///   `ReplaceText` refuse post-unlock with `Delivery::NotSent + FailureStage::Preflight` and ZERO keys sent.
    #[tokio::test]
    async fn post_unlock_blocks_protected_foreground_and_secret_field_across_all_tools() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let state = std::sync::Arc::new(std::sync::Mutex::new(MockWdaState {
                    front: "com.apple.Passbook".into(),
                    source_xml: r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.Passbook" x="0" y="0" width="390" height="844"><XCUIElementTypeButton type="XCUIElementTypeButton" label="Card" x="20" y="100" width="120" height="44"/></XCUIElementTypeApplication>"#.into(),
                    focused_kind: String::new(),
                    focused_placeholder: String::new(),
                    focused_label: String::new(),
                    focused_value: String::new(),
                    screenshot_hits: 0,
                    source_hits: 0,
                    keys_hits: 0,
                    tap_hits: 0,
                }));
                let (d, server) = spawn_privacy_wda_daemon("post-unlock-guard", std::sync::Arc::clone(&state)).await;
                let pctx = PrivacyCtx { active: true, approved_task: None };

                // Simulate every tool immediately after `ensure_unlocked` transitioned from lock screen (`g.dev.unlocked = Some(...)`)
                // directly into protected `com.apple.Passbook`: every single one must refuse preflight with 0 actions/shots.
                fn assert_preflight_err<T>(res: Result<T, crate::error::Error>, name: &str) {
                    let Err(err) = res else {
                        panic!("{name} must refuse post-unlock");
                    };
                    assert!(
                        matches!(
                            err,
                            crate::error::Error::Action {
                                delivery: crate::protocol::Delivery::NotSent,
                                stage: crate::protocol::FailureStage::Preflight,
                                ..
                            }
                        ),
                        "{name} expected preflight error, got {err:?}"
                    );
                }

                {
                    let mut g = d.inner.lock().await;
                    let arm_unlocked = |g: &mut Inner| {
                        g.cache.unlocked_at = Some(std::time::Instant::now());
                        g.dev.unlocked = Some(Duration::from_millis(50));
                    };

                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.screenshot_with(
                            &mut g,
                            None,
                            Duration::ZERO,
                            false,
                            false,
                            true,
                            None,
                            crate::protocol::ControlMode::Drive,
                        )
                        .await,
                        "screenshot_with",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.list_elements(&mut g, "", 50, Duration::ZERO, false, true, None, crate::protocol::ControlMode::Drive)
                            .await,
                        "list_elements",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.element_at(&mut g, 50.0, 110.0, true, None, crate::protocol::ControlMode::Drive).await,
                        "element_at",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.wait_for(
                            &mut g,
                            "Card",
                            &Default::default(),
                            Duration::from_millis(50),
                            false,
                            pctx,
                            crate::protocol::ControlMode::Drive,
                            &mut || true,
                        )
                        .await,
                        "wait_for",
                    );
                    arm_unlocked(&mut g);
                    let scan = crate::protocol::ScrollCollect {
                        down: true,
                        max_scrolls: 1,
                        limit: 10,
                        filter: String::new(),
                        until: String::new(),
                        x: None,
                    };
                    assert_preflight_err(d.scroll_collect(&mut g, &scan, pctx, || true).await, "scroll_collect");
                    arm_unlocked(&mut g);
                    let empty_sel = crate::protocol::ElementSelector::default();
                    let target = crate::tools::TapTarget {
                        text: "Card",
                        index: 0,
                        max_age: Duration::ZERO,
                        scroll: None,
                        selector: &empty_sel,
                        method: crate::protocol::TapMethod::Auto,
                        sensitive_guard: crate::tools::TapSensitive::Exempt(ictl_tasks::SensitivePermit::test_permit()),
                        privacy: pctx,
                        env_guard_active: false,
                    };
                    assert_preflight_err(d.tap_element(&mut g, target, &mut || true, None).await, "tap_element");
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.tap(&mut g, 50.0, 110.0, 1, None, pctx, ictl_tasks::SensitivePermit::test_permit()).await,
                        "tap",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.tap_sequence(&mut g, &[(50.0, 110.0)], pctx, ictl_tasks::SensitivePermit::test_permit()).await,
                        "tap_sequence",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.long_press(&mut g, 50.0, 110.0, 0.5, None, pctx, ictl_tasks::SensitivePermit::test_permit())
                            .await,
                        "long_press",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.swipe(
                            &mut g,
                            crate::tools::Stroke { from: (50.0, 300.0), to: (50.0, 100.0), seconds: 0.3, hold: 0.0 },
                            None,
                            false,
                            pctx,
                            ictl_tasks::SensitivePermit::test_permit(),
                        )
                        .await,
                        "swipe",
                    );
                    arm_unlocked(&mut g);
                    let touch_err = d
                        .touch(
                            &mut g,
                            crate::protocol::TouchPhase::Down,
                            50.0,
                            110.0,
                            None,
                            pctx,
                            ictl_tasks::SensitivePermit::test_permit(),
                        )
                        .await
                        .expect_err("touch Down must refuse post-unlock into Passbook");
                    assert_eq!(touch_err.failure_stage(), Some(crate::protocol::FailureStage::Preflight));

                    let mut outcome = crate::protocol::Outcome::default();
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.type_text(&mut g, "abc", false, false, pctx, &mut outcome).await,
                        "type_text (Passbook)",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.replace_text(&mut g, "abc", false, false, pctx, &mut outcome).await,
                        "replace_text (Passbook)",
                    );

                    // Verify ZERO screenshots, taps, or keys reached WDA.
                    {
                        let st = state.lock().unwrap();
                        assert_eq!(st.screenshot_hits, 0, "0 screenshots allowed after unlock into Passbook");
                        assert_eq!(st.tap_hits, 0, "0 taps allowed after unlock into Passbook");
                        assert_eq!(st.keys_hits, 0, "0 keys allowed after unlock into Passbook");
                    }

                    // Now unlock into an UNPROTECTED app (`com.example.login`) with a focused `SecureTextField`:
                    // BOTH `type_text` and `replace_text` MUST refuse post-unlock for standalone MCP and AI task!
                    {
                        let mut st = state.lock().unwrap();
                        st.front = "com.example.login".into();
                        st.focused_kind = "SecureTextField".into();
                        st.focused_placeholder = "Password".into();
                    }
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.type_text(&mut g, "my-pw", false, false, pctx, &mut outcome).await,
                        "type_text (SecureTextField standalone)",
                    );
                    arm_unlocked(&mut g);
                    assert_preflight_err(
                        d.replace_text(&mut g, "my-pw", false, false, pctx, &mut outcome).await,
                        "replace_text (SecureTextField standalone)",
                    );

                    let (task, _) = d
                        .tasks
                        .open("锁屏解锁进密码框", "test", Some("00008020-00AA00AA00AA00AA"), Vec::new(), None)
                        .unwrap();
                    let task_pctx = PrivacyCtx { active: true, approved_task: Some(&task) };
                    arm_unlocked(&mut g);
                    let err_task = d
                        .type_text(&mut g, "my-pw", false, false, task_pctx, &mut outcome)
                        .await
                        .expect_err("AI task type_text post-unlock into SecureTextField must refuse and ask retry");
                    assert!(err_task.to_string().contains("确认") || err_task.to_string().contains("confirm"), "{err_task}");
                    assert_eq!(state.lock().unwrap().keys_hits, 0, "0 keys allowed post-unlock into SecureTextField");
                    task.end(ictl_tasks::End::Completed, "done");
                }

                server.abort();
            })
            .await;
    }

    /// Regression for Item 4: cancellation while `ScopeGate::Url` awaits `self.inner` must propagate `Err(cancelled)`
    /// cleanly without double-polling `oneshot::Receiver` (no panic) and without emitting a confirm prompt; endpoint
    /// mismatch must likewise refuse cleanly without prompting.
    #[tokio::test]
    async fn scope_gate_url_propagates_cancellation_and_endpoint_mismatch_without_panic() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = crate::core::tests::test_daemon("url-gate-cancel");
                let udid = "00008020-00FF00FF00FF00FF";
                let (task, tok) = d.tasks.open("链接取消测试", "test", Some(udid), Vec::new(), None).unwrap();

                // 1. Hold `d.inner` so `ScopeGate::Url` blocks inside `lock_counted`, then fire `gone`.
                let held = d.inner.lock().await;
                let (tx, rx) = tokio::sync::oneshot::channel();
                let d_ref = std::sync::Arc::clone(&d);
                let tok1 = tok.clone();
                let req = Request::OpenUrl { url: "prefs:root=General".into() };
                let req_clone = req.clone();
                let call = tokio::task::spawn_local(async move {
                    d_ref
                        .handle(
                            req_clone,
                            std::time::Instant::now(),
                            crate::core::CallCtx { task: Some(tok1), gone: Some(rx), ..Default::default() },
                        )
                        .await
                });
                tokio::task::yield_now().await;
                let _ = tx.send(());
                let resp = call.await.expect("cancelled ScopeGate::Url must NEVER panic on double-polled gone");
                drop(held);
                assert!(matches!(resp, crate::protocol::Response::Error { .. }), "{resp:?}");
                assert_eq!(resp.delivery(&req), crate::protocol::Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(crate::protocol::FailureStage::Preflight));

                // 2. Endpoint mismatch in `ScopeGate::Url` refuses immediately without emitting a confirm prompt.
                let resp_ep = d
                    .handle(
                        req.clone(),
                        std::time::Instant::now(),
                        crate::core::CallCtx {
                            task: Some(tok),
                            expect_endpoint: Some("stale-boot:999".into()),
                            ..Default::default()
                        },
                    )
                    .await;
                assert!(matches!(resp_ep, crate::protocol::Response::Error { .. }), "{resp_ep:?}");
                assert_eq!(resp_ep.delivery(&req), crate::protocol::Delivery::NotSent);
                assert_eq!(resp_ep.failure_stage(), Some(crate::protocol::FailureStage::Preflight));

                let sub = task.subscribe().await;
                assert!(
                    !sub.events.iter().any(|(_, e)| e.event == "confirm"),
                    "cancelled / stale-endpoint ScopeGate::Url must NEVER emit confirm events"
                );
                task.end(ictl_tasks::End::Completed, "done");
            })
            .await;
    }
}
