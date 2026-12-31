//! Progressive safety control-mode enforcement (`2E`): `Drive`, `DryRun`, `Guide`, and `ReadOnly`.
//!
//! Guarantees:
//! - Monotonic effective mode: `ControlMode::stricter(task_mode, request_mode)` so an agent can never escalate a
//!   stricter task mode back to `Drive`.
//! - Exhaustive classification of every [`Request`] variant into mutating vs read-only vs overlay.
//! - Dedicated zero-side-effect `handle_dry_run` path taking [`ictl_tasks::DryRunPermit`] (structurally incapable of
//!   entering mutating execution lanes, sending HID/WDA/AFC/WebEval calls, swiping notification banners, bumping
//!   `screen_gen`, or mutating `g.cache`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use ictl_device::ScreenSize;
use ictl_tasks::{DryRunPermit, PrivacyDecision, PrivacyGate, TaskPermit, UrlSchemeClass, classify_url_scheme};
use ictl_ui::{TapPoint, Tree};

use crate::core::{CallCtx, Daemon, Inner, Route, dispatch_admit, response_device_pub};
use crate::protocol::{
    AnnotationKind, AnnotationSpec, AnnotationStyle, ControlMode, Delivery, FailureStage, Outcome, Request, Response,
    TapMethod,
};
use crate::tools::{
    classify_point_on_tree, classify_ui_element, describe_selector, tap_element_sensitive_ask, ui_selector,
};

/// Exhaustive classification of requests that mutate device state, apps, settings, or host-to-device files (`2E`).
///
/// Every variant is listed explicitly (no `_` wildcard) so future variants must decide their mode behavior.
pub(crate) fn is_mode_mutating(req: &Request) -> bool {
    match req {
        Request::Tap { .. }
        | Request::TapSequence { .. }
        | Request::TapElement { .. }
        | Request::LongPress { .. }
        | Request::Swipe { .. }
        | Request::Pinch { .. }
        | Request::TypeText { .. }
        | Request::ReplaceText { .. }
        | Request::FillSecret { .. }
        | Request::PressButton { .. }
        | Request::Touch { .. }
        | Request::Keys { .. }
        | Request::LaunchApp { .. }
        | Request::TerminateApp { .. }
        | Request::OpenUrl { .. }
        | Request::ScrollCollect(_)
        | Request::AfcPush { .. }
        | Request::InstallApp { .. }
        | Request::UninstallApp { .. }
        | Request::WebEval { .. }
        | Request::Resign { .. }
        | Request::UnlockReset
        | Request::UnlockResetDevice { .. }
        | Request::Wifi { .. }
        | Request::SelectDevice { .. }
        | Request::SetupStep { .. }
        | Request::PinCurrent { .. }
        | Request::WdaForward { .. } => true,
        Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::Screenshot { .. }
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::ListApps { .. }
        | Request::Settle { .. }
        | Request::AlertCheck
        | Request::ForegroundApp { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::WaitAuth { .. }
        | Request::Daemon
        | Request::Doctor
        | Request::ListDevices { .. }
        | Request::WifiList
        | Request::AppLogs { .. }
        | Request::CrashReports { .. }
        | Request::WebTargets
        | Request::AfcPull { .. }
        | Request::Annotate(_)
        | Request::AnnotationEvents
        | Request::TaskOpen { .. }
        | Request::TaskEvents { .. }
        | Request::TaskList
        | Request::TaskControl { .. }
        | Request::TaskAgent
        | Request::TaskCheck
        | Request::TaskStep { .. }
        | Request::TaskStepDone { .. }
        | Request::TaskConfirm { .. }
        | Request::TaskNote { .. }
        | Request::TaskFinish { .. } => false,
    }
}

/// Computes the effective monotonic control mode (`ControlMode::stricter(task_mode, request_mode)`).
pub(crate) fn effective_mode(task_mode: ControlMode, request_mode: Option<ControlMode>) -> ControlMode {
    task_mode.stricter(request_mode.unwrap_or(ControlMode::Drive))
}

/// Preflight refusal response when `Guide` or `ReadOnly` blocks a request before confirmation gates or device I/O.
pub(crate) fn mode_preflight_refusal(mode: ControlMode, req: &Request) -> Option<Response> {
    match mode {
        ControlMode::Drive | ControlMode::DryRun => None,
        ControlMode::Guide => is_mode_mutating(req).then(|| {
            Response::error(ictl_l10n::tr!(
                "当前处于 guide（引导标注）模式，禁止向手机发送操作指令（未发送）；请改用 iphone_annotate 在控制台画面上高亮标出目标位置并说明步骤，由用户亲自操作手机",
                "Currently in guide mode; device mutations are blocked (not sent). Use iphone_annotate to highlight the target on the viewer screen and instruct the user to perform the action directly"
            ))
            .with_failure(Delivery::NotSent, FailureStage::Preflight)
        }),
        ControlMode::ReadOnly => (is_mode_mutating(req) || matches!(req, Request::Annotate(_))).then(|| {
            let msg = if matches!(req, Request::Annotate(_)) {
                ictl_l10n::tr!(
                    "当前处于 read_only（只读观察）模式，禁止绘制屏幕标注或执行设备操作（未发送）",
                    "Currently in read_only mode; screen annotations and device mutations are blocked (not sent)"
                )
            } else {
                ictl_l10n::tr!(
                    "当前处于 read_only（只读观察）模式，禁止向手机发送任何操作或修改指令（未发送）；仅允许截图、读元素和查询状态",
                    "Currently in read_only mode; all device mutations are blocked (not sent). Only observation requests (screenshot, elements, status, logs) are allowed"
                )
            };
            Response::error(msg).with_failure(Delivery::NotSent, FailureStage::Preflight)
        }),
    }
}

/// Recomputes the effective monotonic control mode against live task state right after acquiring an execution lock
/// or returning from a human confirmation/pause wait (`2E` Must-Fix 1 TOCTOU guard).
///
/// - Refuses immediately with `Delivery::NotSent + FailureStage::Preflight` if the task was downgraded to `Guide` or
///   `ReadOnly` (for blocked requests), OR downgraded to `DryRun` for a mutating request that originally entered as
///   `Drive` (so an in-flight `Drive` write never touches the phone after switching to `dry_run`).
/// - Returns the live effective [`ControlMode`] so downstream observation helpers honor the latest mode too.
pub(crate) fn recheck_mode_for_admitted(
    check: ictl_tasks::TaskQueueCheck<'_>,
    request_mode: Option<ControlMode>,
    req: &Request,
) -> Result<ControlMode, Response> {
    let cur = effective_mode(check.actor_mode(), request_mode);
    if let Some(r) = mode_preflight_refusal(cur, req) {
        return Err(r);
    }
    if cur == ControlMode::DryRun && is_mode_mutating(req) {
        return Err(Response::error(ictl_l10n::tr!(
            "任务刚切换为 dry_run（预演）模式，原排队中的操作已取消（未发送到手机）；请重新发起预演",
            "The task switched to dry_run mode while queued; the pending action was cancelled (not sent to the phone), please retry in dry_run"
        ))
        .with_failure(Delivery::NotSent, FailureStage::Preflight));
    }
    Ok(cur)
}

/// Like [`recheck_mode_for_admitted`] for a request already inside [`Daemon::handle_dry_run`]: refuses with
/// `Delivery::NotSent + FailureStage::Preflight` if the task was downgraded further to `Guide` or `ReadOnly` while
/// waiting for the device lock.
pub(crate) fn recheck_mode_for_dry_run(
    check: ictl_tasks::TaskQueueCheck<'_>,
    request_mode: Option<ControlMode>,
    req: &Request,
) -> Result<(), Response> {
    let cur = effective_mode(check.actor_mode(), request_mode);
    if let Some(r) = mode_preflight_refusal(cur, req) {
        return Err(r);
    }
    Ok(())
}

impl Daemon {
    /// Executes [`Request::Annotate`] off-device: briefly validates attachment, device, and `expect_screen_gen` under
    /// `self.inner` (microseconds, zero phone I/O), redacts & broadcasts to [`crate::annotate::AnnotationHub`], and
    /// logs to the active AI task if present.
    pub(crate) async fn handle_annotate(
        self: &Arc<Self>,
        req: &Request,
        mut queued_at: Instant,
        received_gen: u64,
        ctx: &mut CallCtx,
        admission: &TaskPermit,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Response {
        let Request::Annotate(spec) = req else {
            unreachable!("handle_annotate called for non-Annotate request");
        };
        let g = match self
            .lock_admitted_timed(
                &self.inner,
                req,
                admission.queue_check(),
                &mut queued_at,
                &mut ctx.gone,
                false,
                Some(timing),
            )
            .await
        {
            Ok(g) => g,
            Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
        };
        if let Err(r) = recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, req) {
            return r;
        }
        if let Err(r) = dispatch_admit(req, queued_at, ctx, g.conn.device().map(|d| d.udid.as_str())) {
            return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        if let Err(r) = self.check_attachment(req, &g, received_gen, ctx.expect_endpoint.as_deref()) {
            return r;
        }
        if let Err(e) = self.gate.check_open() {
            return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        if let Some(want) = ctx.expect_screen_gen
            && g.screen_gen != want
        {
            let cur = g.screen_gen;
            return Response::error(ictl_l10n::trf!(
                "界面已变化（当前 screen_gen={cur}，预期 {want}），标注未发送，请先重新查看屏幕再试",
                "Screen changed (current screen_gen={cur}, expected {want}); annotation was not sent, inspect the screen again first"
            ))
            .with_stale_screen(cur);
        }
        let udid = g.conn.device().map(|d| d.udid.clone()).unwrap_or_default();
        let resp_dev = response_device_pub(&g);
        let sg = g.screen_gen;
        drop(g);

        let ev = self.annotations.publish(&udid, AnnotationStyle::Guide, spec);
        if let Some(task) = admission.actor() {
            task.record_annotate(spec, AnnotationStyle::Guide);
        }
        let msg = if ev.kind == AnnotationKind::Clear {
            ictl_l10n::tr!("已清除控制台屏幕标注", "Cleared viewer screen annotations").to_owned()
        } else {
            let lbl = ev.label.as_deref().filter(|s| !s.is_empty()).map(|s| format!(" \"{s}\"")).unwrap_or_default();
            ictl_l10n::trf!(
                "已在控制台画面标注 {}（有效期 {} ms）{lbl}",
                "Annotated viewer screen ({}, ttl {} ms){lbl}",
                ev.kind.as_str(),
                ev.ttl_ms
            )
        };
        Response::text_with(msg, Outcome { screen_gen: Some(sg), ..Default::default() }).with_device(resp_dev)
    }

    /// Zero-side-effect `dry_run` rehearsal handler for all mutating requests (`2E`).
    ///
    /// Runs parameter validation, `1B` blocked-URL enforcement, `1A` privacy isolation, `call_guard`, non-dismiss
    /// `banner_guard`, and (for `TapElement`) real read-only tree target resolution; emits a blue dashed preview
    /// annotation to [`crate::annotate::AnnotationHub`] (and records it in the task log); NEVER sends any HID/WDA/
    /// AFC/lockdown/WebEval mutation, NEVER bumps `screen_gen`, and NEVER invalidates `g.cache`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_dry_run(
        self: &Arc<Self>,
        req: Request,
        mut queued_at: Instant,
        received_gen: u64,
        mut ctx: CallCtx,
        permit: DryRunPermit,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Response {
        // 1. `1B` URL scheme check: blocked/obfuscated schemes still fail closed in `dry_run`.
        if let Request::OpenUrl { url } = &req
            && let UrlSchemeClass::Blocked { scheme, malformed } = classify_url_scheme(url)
        {
            return Response::error(ictl_tasks::blocked_url_message(&scheme, malformed))
                .with_failure(Delivery::NotSent, FailureStage::Preflight);
        }

        // 2. `UninstallApp`: still hard-refuse uninstalling WebDriverAgentRunner in `dry_run`.
        if let Request::UninstallApp { app } = &req {
            let trimmed = app.trim();
            if trimmed.is_empty() {
                return Response::error(ictl_l10n::tr!("app 不能为空", "app can't be empty"))
                    .with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            if trimmed.to_ascii_lowercase().contains("webdriveragentrunner") {
                return Response::error(ictl_l10n::tr!("不能卸载 WebDriverAgent", "Cannot uninstall WebDriverAgent"))
                    .with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
        }

        // 3. `AfcPush`: still validate host sandbox path and allowlisted remote destination before rehearsing.
        if let Request::AfcPush { local_rel_path, remote_path } = &req {
            if let Err(e) = crate::afc::normalize_local_rel_path(local_rel_path) {
                return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            if let Err(e) = ictl_device::afc::validate_push_remote_path(remote_path) {
                return Response::error(e.to_string()).with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
        }

        // Acquire device lock cleanly without starving task pause/takeover/stop.
        let mut g_guard = match self
            .lock_admitted_timed(
                &self.inner,
                &req,
                permit.queue_check(),
                &mut queued_at,
                &mut ctx.gone,
                true,
                Some(timing),
            )
            .await
        {
            Ok(g) => g,
            Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
        };
        let g = &mut *g_guard;
        if let Err(r) = recheck_mode_for_dry_run(permit.queue_check(), ctx.control_mode, &req) {
            return r;
        }

        if let Err(r) = dispatch_admit(&req, queued_at, &ctx, g.conn.device().map(|d| d.udid.as_str())) {
            return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        if let Err(r) = self.check_attachment(&req, g, received_gen, ctx.expect_endpoint.as_deref()) {
            return r;
        }
        if !matches!(req, Request::Wifi { on: false, .. })
            && let Err(e) = self.gate.check_open()
        {
            return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        if let Some(want) = ctx.expect_screen_gen
            && g.screen_gen != want
        {
            let cur = g.screen_gen;
            return Response::error(ictl_l10n::trf!(
                "界面已变化（当前 screen_gen={cur}，预期 {want}），预演未执行，请先重新查看屏幕再试",
                "Screen changed (current screen_gen={cur}, expected {want}); dry-run not executed, inspect the screen again first"
            ))
            .with_stale_screen(cur);
        }

        let udid = g.conn.device().map(|d| d.udid.clone()).unwrap_or_default();
        let resp_dev = response_device_pub(g);
        let sg = g.screen_gen;
        let actor = permit.actor().map(Arc::as_ref);
        let env_exempt = permit.is_supervisor() || (permit.is_free() && ctx.watched);
        let privacy_exempt = ctx.watched;
        let privacy_active =
            self.cfg.privacy_policy.enabled && (permit.is_actor() || (permit.is_free() && !privacy_exempt));

        let mut probe = crate::tools::env_guard::LockProbeCache::default();

        // 4. `call_guard` (Condition A + B): still blocks during an incoming/active phone call.
        if !env_exempt
            && self.cfg.call_guard
            && crate::tools::env_guard::req_subject_to_call_guard(&req)
            && let Some(fg) = self.live_foreground_cached(g, &mut probe).await
            && crate::tools::env_guard::is_incall_bundle(&fg)
        {
            return self.trigger_call_guard(g, actor, false);
        }

        // 5. `expect_app` check (for `iphone_batch(stop_on_app_change=true)`).
        if let Some(expected) = ctx.expect_app.as_deref() {
            let current = match self.live_foreground_cached(g, &mut probe).await {
                Some(fg) => fg,
                None => {
                    return Response::error(ictl_l10n::tr!(
                        "检查前台 App 失败，预演未执行",
                        "Failed to check foreground app; dry-run not executed"
                    ))
                    .with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
            };
            if !current.eq_ignore_ascii_case(expected) {
                return Response::error(ictl_l10n::trf!(
                    "前台 App 已变为 {current}（原为 {expected}），操作未执行",
                    "Foreground app changed to {current} (was {expected}); action not sent"
                ))
                .with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
        }

        // 6. `1A` Privacy guard (never mutates `protected_approved` in `dry_run`, never leaks protected screens).
        if let PrivacyGate::Check { check, pending } =
            permit.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt)
            && let Err(r) = self.dry_run_privacy_check(g, &check, pending, &mut probe).await
        {
            return r;
        }

        // 7. Non-dismiss `banner_guard` for coordinate gestures: strictly Block-only (NEVER swipes in `dry_run`!).
        if !env_exempt && let Err(r) = self.check_banner_guard_coords_dry_run(g, &req, &mut probe).await {
            return r;
        }

        // 8. Per-request rehearsal & blue dashed preview annotation.
        let screen = self.oriented_screen_size(g, &probe).await;
        let outcome_res = match &req {
            Request::TapElement { text, index, max_age_ms, scroll, selector, method } => {
                self.dry_run_tap_element(
                    g,
                    &udid,
                    text,
                    *index,
                    Duration::from_millis(*max_age_ms),
                    *scroll,
                    selector,
                    *method,
                    privacy_active,
                    !env_exempt,
                    actor,
                    timing,
                )
                .await
            }
            Request::Pinch { x, y, scale, rotation_deg, duration_ms } => {
                match ictl_protocol::PinchPlan::compute((*x, *y), screen, *scale, *rotation_deg, *duration_ms) {
                    Err(e) => {
                        Err(Response::error(e.to_string()).with_failure(Delivery::NotSent, FailureStage::Preflight))
                    }
                    Ok(plan) => {
                        let sensitive = self.dry_run_sensitive_note_coords(g, &req).await;
                        let r = plan.r0.max(plan.r1);
                        let label = format_dry_label(ictl_l10n::trf!(
                            "[DRY-RUN] 双指缩放 x{scale:.2} 旋转 {rotation_deg:+.0}°{sensitive}",
                            "[DRY-RUN] pinch x{scale:.2} rot {rotation_deg:+.0}°{sensitive}"
                        ));
                        let spec = AnnotationSpec {
                            kind: AnnotationKind::Box,
                            x: Some((x - r).max(0.0)),
                            y: Some((y - r).max(0.0)),
                            width: Some((r * 2.0).max(16.0)),
                            height: Some((r * 2.0).max(16.0)),
                            x2: None,
                            y2: None,
                            label: Some(label.clone()),
                            ttl_ms: None,
                        };
                        Ok((label, spec, false))
                    }
                }
            }
            Request::Tap { x, y, count } => {
                let sensitive = self.dry_run_sensitive_note_coords(g, &req).await;
                let label = format_dry_label(if *count > 1 {
                    ictl_l10n::trf!(
                        "[DRY-RUN] 连续点击 ({x:.0}, {y:.0}) ×{count}{sensitive}",
                        "[DRY-RUN] tap ({x:.0}, {y:.0}) ×{count}{sensitive}"
                    )
                } else {
                    ictl_l10n::trf!(
                        "[DRY-RUN] 点击 ({x:.0}, {y:.0}){sensitive}",
                        "[DRY-RUN] tap ({x:.0}, {y:.0}){sensitive}"
                    )
                });
                let spec = AnnotationSpec {
                    kind: AnnotationKind::Point,
                    x: Some(*x),
                    y: Some(*y),
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: Some(label.clone()),
                    ttl_ms: None,
                };
                Ok((label, spec, false))
            }
            Request::LongPress { x, y, seconds } => {
                let sensitive = self.dry_run_sensitive_note_coords(g, &req).await;
                let label = format_dry_label(ictl_l10n::trf!(
                    "[DRY-RUN] 长按 ({x:.0}, {y:.0}) {seconds:.1}s{sensitive}",
                    "[DRY-RUN] long press ({x:.0}, {y:.0}) {seconds:.1}s{sensitive}"
                ));
                let spec = AnnotationSpec {
                    kind: AnnotationKind::Point,
                    x: Some(*x),
                    y: Some(*y),
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: Some(label.clone()),
                    ttl_ms: None,
                };
                Ok((label, spec, false))
            }
            Request::Swipe { from: (x1, y1), to: (x2, y2), seconds, hold } => {
                let sensitive = self.dry_run_sensitive_note_coords(g, &req).await;
                let label = format_dry_label(if *hold > 0.0 {
                    ictl_l10n::trf!(
                        "[DRY-RUN] 拖动 ({x1:.0},{y1:.0})→({x2:.0},{y2:.0}) 按住{hold:.1}s/{seconds:.2}s{sensitive}",
                        "[DRY-RUN] drag ({x1:.0},{y1:.0})→({x2:.0},{y2:.0}) hold {hold:.1}s/{seconds:.2}s{sensitive}"
                    )
                } else {
                    ictl_l10n::trf!(
                        "[DRY-RUN] 滑动 ({x1:.0},{y1:.0})→({x2:.0},{y2:.0}) {seconds:.2}s{sensitive}",
                        "[DRY-RUN] swipe ({x1:.0},{y1:.0})→({x2:.0},{y2:.0}) {seconds:.2}s{sensitive}"
                    )
                });
                let spec = AnnotationSpec {
                    kind: AnnotationKind::Arrow,
                    x: Some(*x1),
                    y: Some(*y1),
                    width: None,
                    height: None,
                    x2: Some(*x2),
                    y2: Some(*y2),
                    label: Some(label.clone()),
                    ttl_ms: None,
                };
                Ok((label, spec, false))
            }
            Request::TapSequence { points } => {
                let sensitive = self.dry_run_sensitive_note_coords(g, &req).await;
                let (x, y) = points.first().copied().unwrap_or((screen.width * 0.5, screen.height * 0.5));
                let label = format_dry_label(ictl_l10n::trf!(
                    "[DRY-RUN] 连续点按 {} 个坐标{sensitive}",
                    "[DRY-RUN] tap sequence ({} points){sensitive}",
                    points.len()
                ));
                let spec = AnnotationSpec {
                    kind: AnnotationKind::Point,
                    x: Some(x),
                    y: Some(y),
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: Some(label.clone()),
                    ttl_ms: None,
                };
                Ok((label, spec, false))
            }
            Request::Touch { phase, x, y } => {
                let label = format_dry_label(ictl_l10n::trf!(
                    "[DRY-RUN] 触控 {phase:?} ({x:.0}, {y:.0})",
                    "[DRY-RUN] touch {phase:?} ({x:.0}, {y:.0})"
                ));
                let spec = AnnotationSpec {
                    kind: AnnotationKind::Point,
                    x: Some(*x),
                    y: Some(*y),
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: Some(label.clone()),
                    ttl_ms: None,
                };
                Ok((label, spec, false))
            }
            Request::LaunchApp { app } => match self.dry_run_resolve_app(g, app, false).await {
                Ok(bid) => {
                    let summary = ictl_l10n::trf!("[DRY-RUN] 启动 App「{bid}」", "[DRY-RUN] launch app \"{bid}\"");
                    let label = format_dry_label(summary.clone());
                    Ok((summary, top_badge_spec(screen, label), false))
                }
                Err(r) => Err(r),
            },
            Request::TerminateApp { app } => match self.dry_run_resolve_app(g, app, false).await {
                Ok(bid) => {
                    let summary = ictl_l10n::trf!("[DRY-RUN] 结束 App「{bid}」", "[DRY-RUN] terminate app \"{bid}\"");
                    let label = format_dry_label(summary.clone());
                    Ok((summary, top_badge_spec(screen, label), false))
                }
                Err(r) => Err(r),
            },
            Request::UninstallApp { app } => match self.dry_run_resolve_app(g, app, true).await {
                Ok(bid) => {
                    let summary = ictl_l10n::trf!("[DRY-RUN] 卸载应用「{bid}」", "[DRY-RUN] uninstall app \"{bid}\"");
                    let label = format_dry_label(summary.clone());
                    Ok((summary, top_badge_spec(screen, label), false))
                }
                Err(r) => Err(r),
            },
            Request::FillSecret { handle, submit } => {
                self.dry_run_fill_secret(g, handle, *submit, screen, privacy_active, &mut probe, timing).await
            }
            other => {
                let summary = dry_run_badge_summary(other, self.cfg.privacy_policy.enabled);
                let label = format_dry_label(summary.clone());
                let spec = top_badge_spec(screen, label);
                Ok((summary, spec, false))
            }
        };

        drop(g_guard);

        match outcome_res {
            Err(r) => r.with_device(resp_dev),
            Ok((text, spec, tapped_nothing)) => {
                if !tapped_nothing {
                    self.annotations.publish(&udid, AnnotationStyle::DryRun, &spec);
                    if let Some(t) = actor {
                        t.record_annotate(&spec, AnnotationStyle::DryRun);
                    }
                }
                if let (Some(t), Some(step)) = (actor, ctx.task_step) {
                    t.mark_step_dry_run(step);
                }
                Response::text_with(
                    text,
                    Outcome {
                        dry_run: true,
                        tapped_nothing,
                        delivery: Some(Delivery::NotSent),
                        screen_gen: Some(sg),
                        ..Default::default()
                    },
                )
                .with_device(resp_dev)
            }
        }
    }

    /// Read-only app resolution for `dry_run` (`2E` Must-Fix 4): uses [`Self::list_apps`] without invalidating
    /// `g.dev`'s cached app lists. When `exact_uninstall` is true, enforces exact uninstall matching and WDA-runner
    /// protection identically to [`Self::uninstall_target_of`].
    async fn dry_run_resolve_app(&self, g: &mut Inner, app: &str, exact_uninstall: bool) -> Result<String, Response> {
        let app = app.trim();
        if app.is_empty() {
            return Err(Response::error(ictl_l10n::tr!("app 不能为空", "app can't be empty"))
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if exact_uninstall {
            let user = self
                .list_apps(g, false)
                .await
                .map_err(|e| Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
            let system = self
                .list_apps(g, true)
                .await
                .map_err(|e| Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
            let mut all = Vec::with_capacity(user.len() + system.len());
            all.extend_from_slice(&user);
            all.extend_from_slice(&system);
            let bid = crate::devtools::uninstall_target(app, &all)
                .map_err(|m| Response::error(m).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
            if crate::devtools::is_wda_runner(&bid, g.persisted.wda_bundle.as_deref()) {
                return Err(Response::error(ictl_l10n::trf!(
                    "{bid} 是 WebDriverAgent,iphone-control 靠它控制手机,不能卸载",
                    "{bid} is WebDriverAgent, which iphone-control needs to control the phone; it can't be uninstalled"
                ))
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
            }
            return Ok(bid);
        }
        if ictl_device::apps::looks_like_bundle_id(app) {
            return Ok(app.to_owned());
        }
        let user = self
            .list_apps(g, false)
            .await
            .map_err(|e| Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
        if let Some(a) = user.iter().find(|a| !a.hidden && a.name == app) {
            return Ok(a.bundle_id.clone());
        }
        let system = self
            .list_apps(g, true)
            .await
            .map_err(|e| Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
        ictl_device::apps::resolve(app, [&user[..], &system[..]]).ok_or_else(|| {
            Response::error(ictl_l10n::trf!(
                "找不到名为 \"{app}\" 的 App,用 iphone_list_apps 查看",
                "No app named \"{app}\"; see iphone_list_apps"
            ))
            .with_failure(Delivery::NotSent, FailureStage::Preflight)
        })
    }

    async fn dry_run_privacy_check(
        &self,
        g: &mut Inner,
        check: &ictl_tasks::PrivacyCheck,
        pending: ictl_tasks::PendingPrivacy<'_>,
        probe: &mut crate::tools::env_guard::LockProbeCache,
    ) -> Result<(), Response> {
        use ictl_tasks::PrivacyCheck;
        let bundle = match check {
            PrivacyCheck::Foreground | PrivacyCheck::Web => match self.live_foreground_cached(g, probe).await {
                Some(fg) => Some(fg),
                None => {
                    let fg = Box::pin(self.front_app_for_privacy(g)).await;
                    (!fg.is_empty()).then_some(fg)
                }
            },
            PrivacyCheck::Launch(app) => {
                if ictl_device::apps::looks_like_bundle_id(app.trim()) {
                    Some(app.trim().to_owned())
                } else {
                    match self.dry_run_resolve_app(g, app, false).await {
                        Ok(bid) => Some(bid),
                        Err(_) => Some(app.clone()),
                    }
                }
            }
            PrivacyCheck::Uninstall(app) => {
                if ictl_device::apps::looks_like_bundle_id(app.trim()) {
                    Some(app.trim().to_owned())
                } else {
                    match self.dry_run_resolve_app(g, app, true).await {
                        Ok(bid) => Some(bid),
                        Err(_) => Some(app.clone()),
                    }
                }
            }
            PrivacyCheck::Url(url) => Box::pin(self.resolve_url_bundle_best_effort(g, url)).await,
            PrivacyCheck::AppList | PrivacyCheck::Logs => None,
        };
        let Some(bid) = bundle.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        match pending.check_bundle(bid) {
            PrivacyDecision::Allow => Ok(()),
            PrivacyDecision::Deny(matched) => {
                Err(pending.deny_standalone(&matched).with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
            PrivacyDecision::Confirm(matched) => {
                // In `dry_run`, never leak protected app screens and never mutate `protected_approved`.
                Err(Response::error(ictl_l10n::trf!(
                    "[DRY-RUN] 目标应用 {} 属于受保护的{}，未授权状态下禁止读取或预演；请先人工确认后再切换模式",
                    "[DRY-RUN] Target app {} is a protected {}; rehearsal is blocked without prior approval",
                    matched.bundle_id,
                    matched.category.label()
                ))
                .with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
        }
    }

    async fn dry_run_sensitive_note_coords(&self, g: &mut Inner, req: &Request) -> String {
        if !self.cfg.guard_sensitive {
            return String::new();
        }
        let Some((at, tree)) = g.cache.elements.as_ref() else { return String::new() };
        if at.elapsed() > crate::tools::SENSITIVE_CACHE_MAX_AGE || tree.incomplete {
            return String::new();
        }
        let pts = crate::tools::env_guard::req_banner_points(req);
        for (x, y) in pts {
            if let Some(m) = classify_point_on_tree(tree, x, y) {
                return ictl_l10n::trf!("（命中高风险按钮「{}」）", " (sensitive: \"{}\")", m.matched);
            }
        }
        String::new()
    }

    #[allow(clippy::too_many_arguments)]
    async fn dry_run_tap_element(
        &self,
        g: &mut Inner,
        _udid: &str,
        text: &str,
        index: usize,
        max_age: Duration,
        scroll: Option<crate::protocol::ScrollSearch>,
        selector: &crate::protocol::ElementSelector,
        method: TapMethod,
        privacy_active: bool,
        env_guard_active: bool,
        actor: Option<&ictl_tasks::Task>,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Result<(String, AnnotationSpec, bool), Response> {
        if method == TapMethod::Ax && !matches!(self.route(g), Route::Native) {
            let msg = match self.route(g) {
                Route::Wda { .. } => ictl_l10n::tr!(
                    "method=\"ax\" 仅支持 iOS 27+ 原生控制（Native），当前设备走 WDA，请使用默认的 \"auto\" 或 \"hid\"",
                    "method=\"ax\" is only supported on iOS 27+ Native control; this device uses WDA, so use default \"auto\" or \"hid\""
                ),
                _ => ictl_l10n::tr!(
                    "method=\"ax\" 需要 iOS 27+ 原生控制（Native）通道就绪",
                    "method=\"ax\" requires an active iOS 27+ Native control route"
                ),
            };
            return Err(Response::error(msg).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }

        let sel = ui_selector(text, selector);
        let target_desc = describe_selector(text, selector);
        let max_age = if sel.has_scope() { Duration::ZERO } else { max_age };
        if let Err(e) = self.check_unlocked_readonly(g, ControlMode::DryRun).await {
            return Err(e.response().with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        let t_obs = Instant::now();
        let (tree, from_cache) = match self.tree_with_source(g, max_age).await {
            Ok(v) => v,
            Err(e) => {
                timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                return Err(e.response().with_failure(Delivery::NotSent, FailureStage::Preflight));
            }
        };
        timing.observe = timing.observe.saturating_add(t_obs.elapsed());

        let view: std::borrow::Cow<'_, Tree> = if privacy_active {
            std::borrow::Cow::Owned(tree.redacted_for_output())
        } else {
            std::borrow::Cow::Borrowed(&tree)
        };
        let matches = view.find_matching(sel);
        let Some(el) = matches.get(index).copied() else {
            let scroll_note = if scroll.is_some() {
                ictl_l10n::tr!("（dry_run 模式不滚动列表）", " (scroll search is skipped in dry_run)")
            } else {
                ""
            };
            let msg = if matches.is_empty() {
                ictl_l10n::trf!(
                    "[DRY-RUN] 当前屏幕上未找到「{target_desc}」{scroll_note}，未点击",
                    "[DRY-RUN] \"{target_desc}\" not found on screen{scroll_note}; not tapped"
                )
            } else {
                ictl_l10n::trf!(
                    "[DRY-RUN] 找到 {} 个「{target_desc}」，但 index={index} 超出范围，未点击",
                    "[DRY-RUN] Found {} match(es) for \"{target_desc}\", but index={index} is out of range; not tapped",
                    matches.len()
                )
            };
            let dummy = AnnotationSpec {
                kind: AnnotationKind::Clear,
                x: None,
                y: None,
                width: None,
                height: None,
                x2: None,
                y2: None,
                label: None,
                ttl_ms: None,
            };
            return Ok((msg, dummy, true));
        };

        let (x, y) = match view.tap_point(el) {
            TapPoint::Center((cx, cy)) | TapPoint::Moved { at: (cx, cy), .. } => (cx, cy),
            TapPoint::Covered { by } => {
                let msg = ictl_l10n::trf!(
                    "[DRY-RUN] 「{target_desc}」被 {by} 完全遮挡，未点击",
                    "[DRY-RUN] \"{target_desc}\" is completely covered by {by}; not tapped"
                );
                let dummy = AnnotationSpec {
                    kind: AnnotationKind::Clear,
                    x: None,
                    y: None,
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: None,
                    ttl_ms: None,
                };
                return Ok((msg, dummy, true));
            }
        };

        // Run Condition B `call_guard` + non-dismiss `banner_guard` (`allow_dismiss = false`!).
        if let Err(e) = self.check_tap_element_guards(g, &tree, x, y, from_cache, env_guard_active, actor, false).await
        {
            return Err(e.response().with_failure(Delivery::NotSent, FailureStage::Preflight));
        }

        // Check raw tree for sensitive classification without prompting.
        let raw_el = tree.elements.iter().find(|r| r.center == el.center && r.size == el.size && r.kind == el.kind);
        let scope = view.matched_scope(sel, el);
        let sensitive_note = if self.cfg.guard_sensitive {
            let ask = raw_el
                .and_then(|re| tap_element_sensitive_ask(&tree, re, x, y, &target_desc, scope.as_ref()))
                .or_else(|| {
                    classify_ui_element(el).map(|m| crate::tools::SensitiveAsk {
                        action: m.matched,
                        detail: String::new(),
                        fingerprint: crate::tools::SensitiveFingerprint { fingerprint: String::new() },
                    })
                });
            if ask.is_some() {
                ictl_l10n::tr!(
                    "（命中高风险按钮，真实执行将需人工确认）",
                    " (sensitive target; real execution would require confirmation)"
                )
            } else {
                ""
            }
        } else {
            ""
        };

        let (cx, cy) = el.center;
        let (w, h) = el.size;
        let box_x = (cx as f64 - w as f64 * 0.5).max(0.0);
        let box_y = (cy as f64 - h as f64 * 0.5).max(0.0);
        let method_tag = match method {
            TapMethod::Auto => "",
            TapMethod::Hid => " [hid]",
            TapMethod::Ax => " [ax]",
        };
        let label = format_dry_label(ictl_l10n::trf!(
            "[DRY-RUN] 点击「{target_desc}」{method_tag} ({x:.0}, {y:.0}){sensitive_note}",
            "[DRY-RUN] tap \"{target_desc}\"{method_tag} ({x:.0}, {y:.0}){sensitive_note}"
        ));
        let spec = AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(box_x),
            y: Some(box_y),
            width: Some((w as f64).max(12.0)),
            height: Some((h as f64).max(12.0)),
            x2: None,
            y2: None,
            label: Some(label.clone()),
            ttl_ms: None,
        };
        Ok((label, spec, false))
    }

    /// Zero-side-effect `DryRun` rehearsal for `Request::FillSecret` (`1C`).
    ///
    /// Enforces `allow_secret_handles`, handle syntax, secret presence/non-emptiness (without retaining the value),
    /// read-only lock-screen rejection, fail-closed unknown-foreground rejection under privacy guard, and live
    /// `SecureTextField` verification before publishing a handle-only blue dashed box annotation.
    #[allow(clippy::too_many_arguments)]
    async fn dry_run_fill_secret(
        &self,
        g: &mut Inner,
        handle: &str,
        submit: bool,
        screen: ScreenSize,
        privacy_active: bool,
        probe: &mut crate::tools::env_guard::LockProbeCache,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Result<(String, AnnotationSpec, bool), Response> {
        if !self.cfg.allow_secret_handles {
            return Err(crate::tools::secret::allow_secret_handles_refusal());
        }
        let var = crate::protocol::validate_secret_handle(handle)
            .map_err(|e| crate::error::Error::preflight(e).response())?;
        self.lookup_secret(handle, var).map(drop).map_err(crate::error::Error::response)?;
        self.check_unlocked_readonly(g, ControlMode::DryRun)
            .await
            .map_err(|e| e.response().with_failure(Delivery::NotSent, FailureStage::Preflight))?;
        if privacy_active && self.cfg.privacy_policy.enabled {
            let fg = match self.live_foreground_cached(g, probe).await {
                Some(fg) => fg,
                None => Box::pin(self.front_app_for_privacy(g)).await,
            };
            if fg.trim().is_empty() {
                return Err(crate::tools::secret::unknown_foreground_for_secret_error().response());
            }
        }
        let t_obs = Instant::now();
        let field = Box::pin(self.probe_live_secure_field(g, true)).await;
        timing.observe = timing.observe.saturating_add(t_obs.elapsed());
        let field = field.map_err(crate::error::Error::response)?;
        let ret = if submit { " + Return" } else { "" };
        let summary = ictl_l10n::trf!(
            "[DRY-RUN] iphone_fill_secret({handle}){ret}",
            "[DRY-RUN] iphone_fill_secret({handle}){ret}"
        );
        let label = format_dry_label(summary.clone());
        let spec = match field.rect {
            Some(r) => AnnotationSpec {
                kind: AnnotationKind::Box,
                x: Some(r.x),
                y: Some(r.y),
                width: Some(r.w),
                height: Some(r.h),
                x2: None,
                y2: None,
                label: Some(label),
                ttl_ms: None,
            },
            None => top_badge_spec(screen, label),
        };
        Ok((summary, spec, false))
    }
}

fn top_badge_spec(screen: ScreenSize, label: String) -> AnnotationSpec {
    let w = (screen.width - 32.0).max(80.0);
    AnnotationSpec {
        kind: AnnotationKind::Box,
        x: Some(16.0),
        y: Some(56.0),
        width: Some(w),
        height: Some(34.0),
        x2: None,
        y2: None,
        label: Some(label),
        ttl_ms: None,
    }
}

fn format_dry_label(s: String) -> String {
    let max = ictl_protocol::ANNOTATION_MAX_LABEL_CHARS;
    if s.chars().count() <= max { s } else { s.chars().take(max.saturating_sub(1)).collect::<String>() + "…" }
}

fn dry_run_badge_summary(req: &Request, redact_text: bool) -> String {
    match req {
        Request::TypeText { text, submit } => {
            let shown = if redact_text && !text.is_empty() { "••••••" } else { text.as_str() };
            let ret = if *submit { " + Return" } else { "" };
            ictl_l10n::trf!("[DRY-RUN] 输入文本「{shown}」{ret}", "[DRY-RUN] type \"{shown}\"{ret}")
        }
        Request::ReplaceText { text, submit } => {
            let shown = if redact_text && !text.is_empty() { "••••••" } else { text.as_str() };
            let ret = if *submit { " + Return" } else { "" };
            ictl_l10n::trf!("[DRY-RUN] 替换文本为「{shown}」{ret}", "[DRY-RUN] replace text with \"{shown}\"{ret}")
        }
        Request::FillSecret { handle, submit } => {
            let ret = if *submit { " + Return" } else { "" };
            ictl_l10n::trf!(
                "[DRY-RUN] iphone_fill_secret({handle}){ret}",
                "[DRY-RUN] iphone_fill_secret({handle}){ret}"
            )
        }
        Request::PressButton { button } => {
            ictl_l10n::trf!("[DRY-RUN] 按键 {button}", "[DRY-RUN] press button {button}")
        }
        Request::Keys { keys } => {
            ictl_l10n::trf!("[DRY-RUN] 物理键盘输入 {} 个按键", "[DRY-RUN] send {} hardware key(s)", keys.len())
        }
        Request::LaunchApp { app } => ictl_l10n::trf!("[DRY-RUN] 启动 App「{app}」", "[DRY-RUN] launch app \"{app}\""),
        Request::TerminateApp { app } => {
            ictl_l10n::trf!("[DRY-RUN] 结束 App「{app}」", "[DRY-RUN] terminate app \"{app}\"")
        }
        Request::OpenUrl { url } => ictl_l10n::trf!("[DRY-RUN] 打开链接 {url}", "[DRY-RUN] open URL {url}"),
        Request::ScrollCollect(cfg) => ictl_l10n::trf!(
            "[DRY-RUN] 滚动采集列表（最多 {} 次）",
            "[DRY-RUN] scroll_collect (max {} scrolls)",
            cfg.max_scrolls
        ),
        Request::AfcPush { local_rel_path, remote_path } => ictl_l10n::trf!(
            "[DRY-RUN] 推送文件 {local_rel_path} → {remote_path}",
            "[DRY-RUN] push file {local_rel_path} → {remote_path}"
        ),
        Request::InstallApp { path } => ictl_l10n::trf!("[DRY-RUN] 安装应用 {path}", "[DRY-RUN] install app {path}"),
        Request::UninstallApp { app } => {
            ictl_l10n::trf!("[DRY-RUN] 卸载应用「{app}」", "[DRY-RUN] uninstall app \"{app}\"")
        }
        Request::WebEval { target, .. } => {
            ictl_l10n::trf!("[DRY-RUN] 在网页「{target}」执行脚本", "[DRY-RUN] evaluate JS in \"{target}\"")
        }
        Request::Resign { force } => {
            ictl_l10n::trf!("[DRY-RUN] 重签 WDA (force={force})", "[DRY-RUN] re-sign WDA (force={force})")
        }
        Request::SelectDevice { device, .. } => {
            ictl_l10n::trf!("[DRY-RUN] 切换设备 {device}", "[DRY-RUN] select device {device}")
        }
        Request::Wifi { on, .. } => ictl_l10n::trf!("[DRY-RUN] Wi-Fi 开关 on={on}", "[DRY-RUN] Wi-Fi on={on}"),
        _ => {
            ictl_l10n::tr!("[DRY-RUN] 操作已预演，未向手机发送", "[DRY-RUN] Action rehearsed; not sent to phone").into()
        }
    }
}
