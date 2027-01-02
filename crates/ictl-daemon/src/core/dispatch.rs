//! 一个请求怎么走：分流（[`Lane`]）、准入（取消、过期、设备、任务范围）、拿锁，然后执行

use super::*;

enum PrivacyGateOutcome {
    Clean,
    Deny(ictl_tasks::ProtectedMatch),
    Confirm {
        matched: ictl_tasks::ProtectedMatch,
        target_key: String,
        action_zh: &'static str,
        action_en: &'static str,
        remember_for_task: bool,
    },
}

/// RAII flusher ensuring every exit path of [`Daemon::handle`] (including cancellations and preflight refusals)
/// records its accumulated [`ictl_tasks::StepTimingDelta`] onto the owning task step.
struct StepTimingFlusher<'a> {
    tasks: &'a ictl_tasks::Tasks,
    token: Option<String>,
    task: Option<Arc<ictl_tasks::Task>>,
    step: Option<u64>,
    delta: ictl_tasks::StepTimingDelta,
}

impl<'a> StepTimingFlusher<'a> {
    fn new(tasks: &'a ictl_tasks::Tasks, token: Option<&str>, step: Option<u64>) -> Self {
        Self { tasks, token: token.map(str::to_owned), task: None, step, delta: ictl_tasks::StepTimingDelta::default() }
    }

    fn attach_task(&mut self, task: Arc<ictl_tasks::Task>) {
        self.task = Some(task);
    }

    fn attach_step(&mut self, task: Arc<ictl_tasks::Task>, step: u64) {
        self.task = Some(task);
        self.step = Some(step);
    }

    fn flush(&mut self) {
        let Some(step) = self.step else { return };
        if self.delta.is_empty() {
            return;
        }
        let delta = std::mem::take(&mut self.delta);
        if let Some(task) = self.task.as_ref() {
            task.record_step_timing(step, delta);
        } else if let Some(tok) = self.token.as_deref() {
            self.tasks.record_step_timing_by_token(tok, step, delta);
        }
    }
}

impl Drop for StepTimingFlusher<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Pure observation requests whose [`Daemon::dispatch`] body belongs to `StepTimingsMs.observe` (`2A-1`).
fn is_observe_request(req: &Request) -> bool {
    matches!(
        req,
        Request::Screenshot { .. }
            | Request::ListElements { .. }
            | Request::ElementAt { .. }
            | Request::QueryElement { .. }
            | Request::ScrollCollect(_)
            | Request::Status
            | Request::ListApps { .. }
            | Request::AlertCheck
            | Request::ForegroundApp { .. }
            | Request::WaitFor { .. }
            | Request::WaitForDisappearance { .. }
            | Request::ListDevices { .. }
            | Request::WifiList
    )
}

impl Daemon {
    // ------------------------------------------------------------------ 请求处理

    /// 处理一个控制请求。`queued_at`：请求到达的时间，用来放弃排队太久的操作
    pub async fn handle(self: &Arc<Self>, req: Request, queued_at: Instant, mut ctx: CallCtx) -> Response {
        // 不需要设备锁的请求
        if matches!(req, Request::Daemon) {
            let mut s = self.snap.borrow().clone();
            let unlock = self.unlock_cfg(s.device.as_ref().map(|d| d.udid.as_str()));
            s.unlock_disabled = unlock.disabled_by_failure();
            s.auto_unlock = unlock.enabled();
            s.log_tail = self.log.tail(15);
            s.maintenance = crate::maintenance::active();
            s.instance = Some(self.identity());
            s.task_opening = self.task_opening.load(std::sync::atomic::Ordering::SeqCst);
            // read now: another instance taking or letting go of a device, or being added, publishes nothing here
            let sw =
                self.switchable(s.device.as_ref().map(|d| d.udid.as_str()), s.devices.iter().map(|d| d.udid.as_str()));
            s.elsewhere = sw.elsewhere;
            s.no_auto = sw.no_auto;
            s.no_switch = sw.no_switch;
            return Response::text(serde_json::to_string_pretty(&s).unwrap_or_default());
        }
        if let Err(e) = check_request(&req) {
            return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        // Snapshot the monotonic attachment generation at request entry so actions cannot cross an attachment change
        // even if two transitions fall within the same coarse OS clock tick.
        let received_gen = self.gate.generation();
        let reset = matches!(req, Request::UnlockReset | Request::UnlockResetDevice { .. });
        // re-enabling auto-unlock is the user's decision, after checking the passcode: never an AI task's, which could
        // also name a device other than the one it is bound to
        if reset && ctx.task.is_some() {
            return Response::error(ictl_l10n::tr!(
                "AI 任务不能恢复自动解锁：要由人核对密码后在命令行里运行 iphone-control unlock-reset",
                "An AI task can't re-enable auto-unlock: a person runs iphone-control unlock-reset after checking the passcode"
            ))
            .with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        if ctx.task.is_some()
            && (req.is_device_action()
                || ictl_tasks::observes(&req)
                || matches!(
                    req,
                    Request::ElementAt { .. }
                        | Request::QueryElement { .. }
                        | Request::AfcPull { .. }
                        | Request::Annotate(_)
                        | Request::Resign { .. }
                ))
            && ctx.expect_endpoint.is_none()
        {
            ctx.expect_endpoint = Some(self.endpoint_id());
        }
        if let Some(r) = self.tasks.handle(&req, ctx.task.as_deref(), ctx.peer, &mut ctx.gone).await {
            return r;
        }
        let t0 = Instant::now();
        let mut timing = StepTimingFlusher::new(&self.tasks, ctx.task.as_deref(), ctx.task_step);
        // while a task runs, only it acts on the phone (or the user, after taking over): see `ictl_tasks`
        let t_admit = Instant::now();
        let admit_res = self.tasks.admit(&req, ctx.task.as_deref(), &mut ctx.expect_udid, &mut ctx.gone).await;
        let admit_dur = t_admit.elapsed();
        timing.delta.admit = timing.delta.admit.saturating_add(admit_dur);
        let (pending, waited) = match admit_res {
            Ok((p, w)) => {
                if w {
                    timing.delta.human_wait = timing.delta.human_wait.saturating_add(admit_dur);
                }
                (p, w)
            }
            Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
        };
        // Progressive safety control mode (`2E`): monotonic lattice `stricter(task_mode, request_mode)` so an agent's
        // envelope can never escalate a stricter task mode back to `Drive`. Enforced strictly BEFORE `complete_gate`
        // so `Guide`/`ReadOnly` never trigger interactive confirmation prompts and `DryRun` enters its zero-side-effect
        // rehearsal lane.
        let effective_mode = crate::mode::effective_mode(pending.actor_mode(), ctx.control_mode);
        if let Some(r) = crate::mode::mode_preflight_refusal(effective_mode, &req) {
            return r;
        }
        // `1C` opt-in gate: refuse disabled secret handles before `DryRun` or `complete_gate` prompts.
        if matches!(req, Request::FillSecret { .. }) && !self.cfg.allow_secret_handles {
            return crate::tools::secret::allow_secret_handles_refusal();
        }
        if effective_mode == crate::protocol::ControlMode::DryRun && crate::mode::is_mode_mutating(&req) {
            let dry_permit = pending.into_dry_run();
            if let Some(t) = dry_permit.actor() {
                timing.attach_task(t.clone());
            }
            let queued_at = if waited { Instant::now() } else { queued_at };
            let auto = match dry_permit.actor() {
                Some(t) if ctx.task_step.is_none() && req.is_device_action() => {
                    let step = self.tasks.auto_step(t, &req);
                    ctx.task_step = Some(step);
                    timing.attach_step(t.clone(), step);
                    Some((t.clone(), step))
                }
                _ => None,
            };
            let resp =
                Box::pin(self.handle_dry_run(req, queued_at, received_gen, ctx, dry_permit, &mut timing.delta)).await;
            timing.flush();
            if let Some((t, step)) = auto {
                let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.tasks.auto_step_done(&t, step, &resp, elapsed_ms);
            }
            return resp;
        }
        // Task action confirmation witness (`A6-a`): `PendingAdmission` must pass through `GateStep` inside
        // `ictl-tasks` (app scope, unconditional destructive `UninstallApp`, or `PendingPageEvalGate` for AI-task
        // `WebEval`) before entering any lane (docs/task-control.md §5.5).
        let (verified, asked, standalone_confirm_dur) =
            match self.complete_gate(pending, &mut ctx, &mut timing.delta).await {
                Ok(a) => a,
                Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
            };
        if let Some(t) = verified.actor() {
            timing.attach_task(t.clone());
        }
        if reset {
            return self.unlock_reset_now(&req, ctx.expect_udid.as_deref()).await;
        }
        // held while the task was paused or waiting for the user: the time in the queue starts now
        let queued_at = if waited || asked { Instant::now() } else { queued_at };
        // an action of the task that no announced step covers is a step of its own
        let auto = match verified.actor() {
            Some(t) if ctx.task_step.is_none() && req.is_device_action() => {
                let step = self.tasks.auto_step(t, &req);
                ctx.task_step = Some(step);
                timing.attach_step(t.clone(), step);
                Some((t.clone(), step))
            }
            _ => None,
        };
        // boxed: the request's state machine is large, and a connection's task shouldn't carry it on the stack
        let resp = Box::pin(self.handle_admitted(req, queued_at, received_gen, ctx, verified, &mut timing.delta)).await;
        timing.flush();
        if let Some((t, step)) = auto {
            let elapsed_ms =
                u64::try_from(t0.elapsed().saturating_sub(standalone_confirm_dur).as_millis()).unwrap_or(u64::MAX);
            self.tasks.auto_step_done(&t, step, &resp, elapsed_ms);
        }
        resp
    }

    pub(crate) fn route_valid(&self, g: &Inner) -> Result<(), &'static str> {
        if self.usb_route_invalidated(g) {
            return Err(connection_changed());
        }
        Ok(())
    }

    pub(crate) fn check_endpoint(&self, g: &Inner, endpoint: Option<&str>) -> Result<(), &'static str> {
        if endpoint.is_some_and(|id| id != self.endpoint_id() || g.waiting() || self.usb_route_invalidated(g)) {
            return Err(connection_changed());
        }
        Ok(())
    }

    /// Non-blocking pre-flight check of caller cancellation and task admission, safe to call while holding locks.
    ///
    /// Consumes `gone` at most once: on cancellation it returns [`TaskCheck::Refused`] (`Delivery::NotSent`) directly so
    /// callers never re-read an already-drained oneshot receiver and accidentally re-enter their dispatch loop.
    pub(crate) fn preflight_task_check(
        &self,
        req: &Request,
        check: ictl_tasks::TaskQueueCheck<'_>,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> TaskCheck {
        if gone.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
            *gone = None;
            return TaskCheck::Refused(cancelled().with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        match self.tasks.still(check, req) {
            ictl_tasks::Still::Admitted => TaskCheck::Admitted,
            ictl_tasks::Still::Refused(r) => {
                TaskCheck::Refused(r.with_failure(Delivery::NotSent, FailureStage::Preflight))
            }
            // answered to the client: the user's messages are taken now (else re-check on next iteration)
            ictl_tasks::Still::Said(t) => match t.said_refusal(gone) {
                Some(r) => TaskCheck::Refused(r.with_failure(Delivery::NotSent, FailureStage::Preflight)),
                None => TaskCheck::Retry,
            },
            ictl_tasks::Still::Wait(t) => TaskCheck::Wait(t),
        }
    }

    /// A request's lock, once the tasks still let it through ([`ictl_tasks::Tasks::still`]): it may have queued
    /// behind other requests while the user paused, took over or handed back. A task's request waits for the task to
    /// run again, without the lock
    /// `counted`: while it waits for the lock it counts in [`Daemon::waiting`] (background checks give way to it); not
    /// while it waits for a paused task, which may be for minutes: the page's checks go on meanwhile
    pub(crate) async fn lock_admitted<'a, T>(
        &self,
        lock: &'a Mutex<T>,
        req: &Request,
        check: ictl_tasks::TaskQueueCheck<'_>,
        queued_at: &mut Instant,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
        counted: bool,
    ) -> Result<tokio::sync::MutexGuard<'a, T>, Response> {
        self.lock_admitted_timed(lock, req, check, queued_at, gone, counted, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn lock_admitted_timed<'a, T>(
        &self,
        lock: &'a Mutex<T>,
        req: &Request,
        check: ictl_tasks::TaskQueueCheck<'_>,
        queued_at: &mut Instant,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
        counted: bool,
        mut timing: Option<&mut ictl_tasks::StepTimingDelta>,
    ) -> Result<tokio::sync::MutexGuard<'a, T>, Response> {
        loop {
            let waiting = counted.then(|| Waiting::new(self));
            let t_lock = Instant::now();
            let g_res = acquire(lock, gone).await;
            if let Some(t) = timing.as_deref_mut() {
                t.lock_wait = t.lock_wait.saturating_add(t_lock.elapsed());
            }
            let g = g_res?;
            drop(waiting);
            match self.preflight_task_check(req, check, gone) {
                TaskCheck::Admitted => return Ok(g),
                TaskCheck::Refused(r) => return Err(r),
                TaskCheck::Retry => {}
                TaskCheck::Wait(t) => {
                    drop(g);
                    let t_wait = Instant::now();
                    let w_res = t.wait_running(gone).await;
                    let dt = t_wait.elapsed();
                    if let Some(delta) = timing.as_deref_mut() {
                        delta.admit = delta.admit.saturating_add(dt);
                        delta.human_wait = delta.human_wait.saturating_add(dt);
                    }
                    w_res?;
                    *queued_at = Instant::now();
                }
            }
        }
    }

    /// Completes the mandatory [`ictl_tasks::PendingAdmission`] -> [`ictl_tasks::GateStep`] -> [`VerifiedAdmission`]
    /// confirmation state machine (`A6-a`): scoped tasks check app boundaries, destructive actions (`UninstallApp`)
    /// ask unconditionally even in unscoped tasks, and AI-task `WebEval` stays in [`ictl_tasks::PendingPageEvalGate`]
    /// (never minting a regular `TaskPermit`) so it can only execute inside `Lane::Web` after human confirmation and
    /// page-identity re-verification (`D31`).
    ///
    /// With [`CallCtx::expect_app`], an action whose app is no longer in front is refused before the user is asked:
    /// it wouldn't be done whatever they answer, and saying yes would let the task into the app that got in the way.
    async fn complete_gate(
        &self,
        pending: ictl_tasks::PendingAdmission,
        ctx: &mut CallCtx,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Result<(VerifiedAdmission, bool, Duration), Response> {
        use ictl_tasks::{GateStep, ScopeGate};
        let CallCtx { task_step, expect_endpoint, expect_app, expect_screen_gen, gone, .. } = ctx;
        let (step, endpoint, expected, expected_screen_gen) =
            (*task_step, expect_endpoint.as_deref(), expect_app.as_deref(), *expect_screen_gen);
        let mut standalone_confirm_dur = Duration::ZERO;
        let mut account_confirm = |res: Result<(ictl_tasks::TaskPermit, bool), Response>, dt: Duration| {
            match &res {
                Ok((_, true)) if step.is_none() => {
                    // Without a parent step (`auto_step` hasn't been created yet), `ask_user` emitted a standalone
                    // `iphone_confirm` step carrying its own `timings_ms`. Track its duration separately so `handle`
                    // excludes it from the subsequent `auto_step` and avoids double-counting `human_wait` / `total`.
                    standalone_confirm_dur = standalone_confirm_dur.saturating_add(dt);
                }
                Ok((_, true)) | Err(_) => {
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                }
                Ok((_, false)) => {
                    timing.admit = timing.admit.saturating_add(dt);
                }
            }
            res
        };
        match pending.next_gate() {
            GateStep::Admitted(permit) => Ok((VerifiedAdmission::Permit(permit), false, Duration::ZERO)),
            GateStep::Refused(resp) => Err(resp),
            GateStep::DeferPageEval(page_gate) => Ok((VerifiedAdmission::PageEval(page_gate), false, Duration::ZERO)),
            GateStep::Confirm(gate) => {
                let (permit, asked) = match gate {
                    ScopeGate::Always(g) | ScopeGate::AlwaysWhenScoped(g) => {
                        if expected_screen_gen.is_some() {
                            let t_lock = Instant::now();
                            let inner_res = self.lock_counted(gone, endpoint).await;
                            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
                            let inner = inner_res?;
                            check_screen_gen(&inner, expected_screen_gen)?;
                        }
                        let t = Instant::now();
                        let res = g.confirm(step, gone).await;
                        account_confirm(res, t.elapsed())?
                    }
                    ScopeGate::Url(g) => {
                        let resolved = {
                            let t_lock = Instant::now();
                            let inner_res = self.lock_counted(gone, endpoint).await;
                            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
                            let mut inner = inner_res?;
                            check_screen_gen(&inner, expected_screen_gen)?;
                            let t_obs = Instant::now();
                            let call_res = self.check_call_guard_in_complete_gate(&mut inner, g.task(), None).await;
                            let resolved = match call_res {
                                Err(r) => Err(r),
                                Ok(()) => match self.check_expected_app(&mut inner, expected, None).await {
                                    Ok(()) => {
                                        Ok(Box::pin(self.resolve_url_bundle_best_effort(&mut inner, g.url())).await)
                                    }
                                    Err(r) => Err(r),
                                },
                            };
                            timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                            resolved?
                        };
                        let t = Instant::now();
                        let res = g.confirm(resolved, step, gone).await;
                        account_confirm(res, t.elapsed())?
                    }
                    ScopeGate::Launch(g) => {
                        let resolved = {
                            let t_lock = Instant::now();
                            let inner_res = self.lock_counted(gone, endpoint).await;
                            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
                            let mut inner = inner_res?;
                            check_screen_gen(&inner, expected_screen_gen)?;
                            let t_obs = Instant::now();
                            let call_res = self.check_call_guard_in_complete_gate(&mut inner, g.task(), None).await;
                            let resolved = match call_res {
                                Err(r) => Err(r),
                                Ok(()) => match self.check_expected_app(&mut inner, expected, None).await {
                                    Ok(()) => self.resolve_app(&mut inner, g.app()).await.map_err(Response::error),
                                    Err(r) => Err(r),
                                },
                            };
                            timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                            resolved?
                        };
                        let t = Instant::now();
                        let res = g.confirm(resolved, step, gone).await;
                        account_confirm(res, t.elapsed())?
                    }
                    ScopeGate::Foreground(g) => {
                        let front = {
                            let t_lock = Instant::now();
                            let inner_res = self.lock_counted(gone, endpoint).await;
                            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
                            let mut inner = inner_res?;
                            check_screen_gen(&inner, expected_screen_gen)?;
                            let t_obs = Instant::now();
                            let front_res = self.front_app(&mut inner).await;
                            let front_res = match front_res {
                                Ok(front) => self
                                    .check_call_guard_in_complete_gate(&mut inner, g.task(), Some(&front))
                                    .await
                                    .map(|()| front),
                                Err(r) => Err(r),
                            };
                            timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                            front_res?
                        };
                        if let Some(expected) = expected {
                            same_app(&front, expected)?;
                        }
                        let t = Instant::now();
                        let res = g.confirm(front, step, gone).await;
                        account_confirm(res, t.elapsed())?
                    }
                };
                Ok((VerifiedAdmission::Permit(permit), asked, standalone_confirm_dur))
            }
        }
    }

    /// Reads a fresh, complete element tree suitable for security gating. Reuses `g.cache.elements` only when it is
    /// complete, younger than [`crate::tools::SENSITIVE_CACHE_MAX_AGE`], and captured at or after the last action;
    /// NEVER uses `g.cache.read`.
    pub(super) async fn fresh_tree_for_guard(&self, g: &mut Inner) -> Result<Option<ictl_ui::Tree>, String> {
        g.conn.device().ok_or_else(|| ictl_l10n::tr!("手机未连接", "Phone not connected").to_owned())?;
        if let Some((at, t)) = g.cache.elements.as_ref()
            && !t.incomplete
            && at.elapsed() <= crate::tools::SENSITIVE_CACHE_MAX_AGE
            && g.cache.after_last_action(*at)
        {
            return Ok(Some(t.clone()));
        }
        match self.route(g) {
            Route::Unavailable => Ok(None),
            Route::Hid => {
                Err(ictl_l10n::tr!("HID 后备路线无法读取元素树", "HID fallback cannot read element tree").into())
            }
            Route::Native | Route::Wda { .. } => {
                self.tree(g, Duration::ZERO).await.map(Some).map_err(|e| e.to_string())
            }
        }
    }

    /// Checks coordinate-based pointer actions (`Tap`, `LongPress`, `Touch::Down`, `Swipe` start point, `TapSequence`)
    /// against the fresh live tree right before executing. Returns `Some(ask)` when human confirmation is needed.
    async fn check_sensitive_coords(&self, g: &mut Inner, req: &Request) -> Option<crate::tools::SensitiveAsk> {
        if !matches!(ictl_tasks::sensitive_check(req), Some(ictl_tasks::SensitiveCheck::Coordinates)) {
            return None;
        }
        let gesture_desc = match req {
            Request::Tap { x, y, count } if *count > 1 => {
                ictl_l10n::trf!("连点 {count} 次 ({x:.0}, {y:.0})", "tapping {count}x at ({x:.0}, {y:.0})")
            }
            Request::Tap { x, y, .. } => ictl_l10n::trf!("点击 ({x:.0}, {y:.0})", "tapping ({x:.0}, {y:.0})"),
            Request::LongPress { x, y, .. } => {
                ictl_l10n::trf!("长按 ({x:.0}, {y:.0})", "long-pressing ({x:.0}, {y:.0})")
            }
            Request::Touch { x, y, .. } => ictl_l10n::trf!("按下 ({x:.0}, {y:.0})", "pressing ({x:.0}, {y:.0})"),
            Request::Swipe { from: (fx, fy), .. } => {
                ictl_l10n::trf!("从 ({fx:.0}, {fy:.0}) 开始滑动/拖拽", "swiping/dragging from ({fx:.0}, {fy:.0})")
            }
            Request::Pinch { x, y, .. } => {
                ictl_l10n::trf!("在 ({x:.0}, {y:.0}) 双指缩放/旋转", "pinching/rotating at ({x:.0}, {y:.0})")
            }
            Request::TapSequence { points } => {
                ictl_l10n::trf!("连点序列（共 {} 个点）", "tap sequence ({} points)", points.len())
            }
            _ => unreachable!(),
        };
        let tree = match self.fresh_tree_for_guard(g).await {
            Ok(Some(t)) => t,
            Ok(None) => return None, // device missing or Route::Unavailable: let downstream return its normal error
            Err(reason) => return Some(crate::tools::unverified_sensitive_ask(&gesture_desc, &reason)),
        };
        match req {
            Request::Tap { x, y, count } => {
                let m = crate::tools::classify_point_on_tree(&tree, *x, *y)?;
                let fp = format!("tap:{count}:{x:.0},{y:.0}:{:?}:{}", m.kind, m.matched);
                Some(crate::tools::build_sensitive_ask(&m, &gesture_desc, fp))
            }
            Request::LongPress { x, y, .. } => {
                let m = crate::tools::classify_point_on_tree(&tree, *x, *y)?;
                let fp = format!("long:{x:.0},{y:.0}:{:?}:{}", m.kind, m.matched);
                Some(crate::tools::build_sensitive_ask(&m, &gesture_desc, fp))
            }
            Request::Touch { x, y, .. } => {
                let m = crate::tools::classify_point_on_tree(&tree, *x, *y)?;
                let fp = format!("down:{x:.0},{y:.0}:{:?}:{}", m.kind, m.matched);
                Some(crate::tools::build_sensitive_ask(&m, &gesture_desc, fp))
            }
            Request::Swipe { from: (fx, fy), .. } => {
                let m = crate::tools::classify_point_on_tree(&tree, *fx, *fy)?;
                let fp = format!("swipe:{fx:.0},{fy:.0}:{:?}:{}", m.kind, m.matched);
                Some(crate::tools::build_sensitive_ask(&m, &gesture_desc, fp))
            }
            Request::Pinch { x, y, scale, rotation_deg, duration_ms } => {
                let mut probe_pts = vec![(*x, *y)];
                if let Some(screen) = tree.screen
                    && let Ok(plan) =
                        ictl_protocol::PinchPlan::compute((*x, *y), screen, *scale, *rotation_deg, *duration_ms)
                {
                    let (s0, s1) = plan.start_pair();
                    probe_pts.push(s0);
                    probe_pts.push(s1);
                }
                for (px, py) in probe_pts {
                    if let Some(m) = crate::tools::classify_point_on_tree(&tree, px, py) {
                        let fp = format!("pinch:{x:.0},{y:.0}:{:?}:{}", m.kind, m.matched);
                        return Some(crate::tools::build_sensitive_ask(&m, &gesture_desc, fp));
                    }
                }
                None
            }
            Request::TapSequence { points } => {
                let mut hits: Vec<(usize, f64, f64, ictl_tasks::SensitiveMatch)> = Vec::new();
                for (idx, &(x, y)) in points.iter().enumerate() {
                    if let Some(m) = crate::tools::classify_point_on_tree(&tree, x, y)
                        && !hits.iter().any(|(_, _, _, prev)| prev.kind == m.kind && prev.matched == m.matched)
                    {
                        hits.push((idx, x, y, m));
                    }
                }
                if hits.is_empty() {
                    return None;
                }
                if hits.len() == 1 {
                    let (idx, x, y, m) = &hits[0];
                    let desc = ictl_l10n::trf!(
                        "连点序列（共 {} 个点，第 {idx} 点 ({x:.0}, {y:.0})）",
                        "tap sequence ({} points, point {idx} at ({x:.0}, {y:.0}))",
                        points.len()
                    );
                    let fp = format!("seq:{}:{:?}:{}", points.len(), m.kind, m.matched);
                    return Some(crate::tools::build_sensitive_ask(m, &desc, fp));
                }
                let summary: Vec<String> = hits
                    .iter()
                    .map(|(idx, x, y, m)| format!("#{idx}({x:.0},{y:.0})「{}」({})", m.matched, m.kind.label()))
                    .collect();
                let joined = summary.join("、");
                let action = ictl_l10n::trf!(
                    "执行包含 {} 个敏感目标的连点序列：{joined}",
                    "Tap sequence hitting {} sensitive targets: {joined}",
                    hits.len()
                );
                let detail = ictl_l10n::trf!(
                    "该连点序列共 {} 个点，命中多个高风险按钮，需要你全部确认后再执行",
                    "This tap sequence ({} points) hits multiple high-risk buttons; confirm all before executing",
                    points.len()
                );
                let fp = format!("seq:{}:{}", points.len(), joined);
                Some(crate::tools::SensitiveAsk {
                    action,
                    detail,
                    fingerprint: crate::tools::SensitiveFingerprint { fingerprint: fp },
                })
            }
            _ => None,
        }
    }

    /// Evaluates `PrivacyCheck` in `Lane::Device` before touching caches or executing the request (`1A`).
    async fn check_privacy_gate(
        &self,
        g: &mut Inner,
        check: &ictl_tasks::PrivacyCheck,
        pending: &ictl_tasks::PendingPrivacy<'_>,
        req: &Request,
        probe: &mut crate::tools::env_guard::LockProbeCache,
    ) -> PrivacyGateOutcome {
        let map_decision = |decision: ictl_tasks::PrivacyDecision,
                            action_zh: &'static str,
                            action_en: &'static str,
                            remember_for_task: bool| match decision {
            ictl_tasks::PrivacyDecision::Allow => PrivacyGateOutcome::Clean,
            ictl_tasks::PrivacyDecision::Deny(matched) => PrivacyGateOutcome::Deny(matched),
            ictl_tasks::PrivacyDecision::Confirm(matched) => {
                let target_key = matched.bundle_id.to_ascii_lowercase();
                PrivacyGateOutcome::Confirm { matched, target_key, action_zh, action_en, remember_for_task }
            }
        };
        match check {
            ictl_tasks::PrivacyCheck::Launch(app) => {
                let Ok(bid) = self.resolve_app(g, app).await else { return PrivacyGateOutcome::Clean };
                map_decision(pending.check_bundle(&bid), "打开应用", "Launch app", true)
            }
            ictl_tasks::PrivacyCheck::Url(url) => {
                let Some(bid) = Box::pin(self.resolve_url_bundle_best_effort(g, url)).await else {
                    return PrivacyGateOutcome::Clean;
                };
                map_decision(pending.check_bundle(&bid), "打开链接", "Open link", true)
            }
            ictl_tasks::PrivacyCheck::Foreground => {
                let fg = match probe.foreground_live.as_ref() {
                    Some(cached) => cached.clone(),
                    None => Box::pin(self.front_app_for_privacy(g)).await,
                };
                if fg.is_empty() {
                    return PrivacyGateOutcome::Clean;
                }
                let (action_zh, action_en) = if req.is_device_action() {
                    ("在当前界面操作", "Act in foreground app")
                } else {
                    ("查看当前界面", "Inspect foreground app")
                };
                map_decision(pending.check_bundle(&fg), action_zh, action_en, true)
            }
            ictl_tasks::PrivacyCheck::AppList => PrivacyGateOutcome::Clean,
            ictl_tasks::PrivacyCheck::Logs => {
                let Request::AppLogs { process, .. } = req else { return PrivacyGateOutcome::Clean };
                let Some(matched) = Box::pin(self.resolve_protected_log_process(g, process, pending.policy())).await
                else {
                    return PrivacyGateOutcome::Clean;
                };
                map_decision(pending.check_match(matched), "读取应用日志", "Read app logs", false)
            }
            ictl_tasks::PrivacyCheck::Web | ictl_tasks::PrivacyCheck::Uninstall(_) => {
                unreachable!("handled in Lane::Web / Lane::Apart")
            }
        }
    }

    /// The device lock for a short look-up on behalf of an action: background checks give way meanwhile
    async fn lock_counted(
        &self,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
        endpoint: Option<&str>,
    ) -> Result<tokio::sync::MutexGuard<'_, Inner>, Response> {
        let _waiting = Waiting::new(self);
        let g = acquire(&self.inner, gone).await?;
        self.route_valid(&g).map_err(Response::error)?;
        self.check_endpoint(&g, endpoint).map_err(Response::error)?;
        self.gate.check_open().map_err(Response::error)?;
        Ok(g)
    }

    /// The app in front, for a scoped task's check. `Err`: why it can't be told, and so nothing is done
    async fn front_app(&self, g: &mut Inner) -> Result<String, Response> {
        // can't tell which app is in front: a scoped task doesn't act blind
        let unknown = |why: String| {
            Response::error(ictl_l10n::trf!(
                "看不出前台是哪个 App（{why}）；这个任务限定了 App 范围，所以没有操作。稍后截图再试",
                "Can't tell which app is in front ({why}); this task is limited to some apps, so nothing was done. Take a screenshot and try again shortly"
            ))
        };
        match self.route(g) {
            Route::Wda { client: w, .. } => w.active_app().await.map_err(|e| unknown(e.to_string())),
            Route::Native => Box::pin(self.native_foreground(g)).await.map_err(|e| unknown(e.to_string())),
            Route::Hid | Route::Unavailable => Err(unknown(ictl_l10n::tr!("WDA 不可用", "WDA unavailable").into())),
        }
    }

    /// Refuses a request whose [`CallCtx::expect_app`] isn't the app in front; nothing is read without one
    async fn check_expected_app(
        &self,
        g: &mut Inner,
        expected: Option<&str>,
        probe: Option<&mut crate::tools::env_guard::LockProbeCache>,
    ) -> Result<(), Response> {
        let Some(expected) = expected else { return Ok(()) };
        let current = if let Some(fg) = probe.as_deref().and_then(|p| p.foreground_live.as_ref()) {
            fg.clone()
        } else {
            let fg = self.foreground_app_now(g).await.map_err(|e| {
                Response::error(ictl_l10n::trf!(
                    "检查前台 App 失败({e}),操作未执行",
                    "Failed to check foreground app ({e}); action not sent"
                ))
            })?;
            if let Some(p) = probe {
                p.foreground_live = Some(fg.clone());
            }
            fg
        };
        same_app(&current, expected)
    }

    /// A scoped task's action on the app in front, checked again once it holds the device lock: the app may have
    /// changed since [`Self::complete_gate`] looked (it lets the lock go, and a request of the agent's or the user may
    /// come in between). Nobody is asked now (that would hold the lock): out of scope by now, it is refused.
    /// An unidentified screen is let through only when the sealed [`ictl_tasks::TaskPermit`] witness recorded a
    /// one-shot unknown-foreground approval (an unknown app never joins the scope).
    pub(super) async fn scope_recheck(
        &self,
        g: &mut Inner,
        req: &Request,
        permit: &ictl_tasks::TaskPermit,
        probe: &mut crate::tools::env_guard::LockProbeCache,
    ) -> Result<(), Response> {
        let Some(t) = permit.actor() else { return Ok(()) };
        if !t.scoped() || !matches!(ictl_tasks::scope_check(req), Some(ictl_tasks::Check::Foreground)) {
            return Ok(());
        }
        let app = if let Some(fg) = probe.foreground_live.as_ref() {
            fg.clone()
        } else {
            let fg = self.front_app(g).await?;
            if !fg.is_empty() {
                probe.foreground_live = Some(fg.clone());
            }
            fg
        };
        recheck_front(t, &app, permit.unknown_foreground_approved())
    }

    /// Shared lock-held preflight checks used on every short lock probe inside `Lane::WaitAuth`.
    pub(crate) fn preflight_wait_auth_lock(
        &self,
        g: &Inner,
        req: &Request,
        queued_at: Instant,
        received_gen: u64,
        ctx: &CallCtx,
        check_gen: bool,
    ) -> Result<(), Response> {
        if let Err(r) = admit(req, queued_at, ctx, g.conn.device().map(|d| d.udid.as_str())) {
            return Err(r.with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if g.conn.device().is_none() {
            return Err(Response::error(ictl_l10n::tr!("手机未连接", "Phone not connected"))
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        self.check_attachment(req, g, received_gen, ctx.expect_endpoint.as_deref())?;
        if let Err(e) = self.gate.check_open() {
            return Err(Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if let Err(e) = self.route_valid(g) {
            return Err(Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if check_gen {
            check_screen_gen(g, ctx.expect_screen_gen)?;
        }
        Ok(())
    }
}

/// [`CallCtx::expect_app`]'s verdict on the app now in front (`""`: not known)
fn same_app(current: &str, expected: &str) -> Result<(), Response> {
    if current.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    let current = if current.is_empty() { ictl_l10n::tr!("未知 App", "an unknown app") } else { current };
    Err(Response::error(ictl_l10n::trf!(
        "前台 App 已变为 {current}(原为 {expected}),操作未执行",
        "Foreground app changed to {current} (was {expected}); action not sent"
    )))
}

/// Whether the screen the last tap was made on is still there after this action, so [`SessionCaches::last_tap`] still
/// marks the right spot: typing without submitting, and the volume keys
pub(super) fn leaves_last_tap(req: &Request) -> bool {
    match req {
        Request::TypeText { submit, .. } | Request::ReplaceText { submit, .. } | Request::FillSecret { submit, .. } => {
            !submit
        }
        Request::PressButton { button } => {
            use ictl_device::Button;
            matches!(Button::parse(button), Some(Button::VolumeUp | Button::VolumeDown))
        }
        _ => false,
    }
}

/// [`Daemon::scope_recheck`]'s verdict on the app now in front (`""`: WDA didn't name it)
pub(super) fn recheck_front(t: &ictl_tasks::Task, app: &str, unknown_approved: bool) -> Result<(), Response> {
    if app.is_empty() {
        return if unknown_approved {
            Ok(())
        } else {
            Err(Response::error(ictl_l10n::tr!(
                "看不出前台是哪个 App；这个任务限定了 App 范围，所以这一步没有执行。先截图看看再继续",
                "Can't tell which app is in front; this task is limited to some apps, so this step wasn't done. Take a screenshot before going on"
            )))
        };
    }
    if t.within_scope(&ictl_tasks::Target::Foreground(app.into())) {
        return Ok(());
    }
    Err(Response::error(&ictl_l10n::trf!(
        "前台 App 刚变成了任务范围以外的 {app}，这一步没有执行。先截图看看再继续",
        "The app in front just became {app}, outside the task's scope; this step wasn't done. Take a screenshot before going on"
    )))
}

impl Daemon {
    /// Validates attachment, staleness, expected device, and admission gate under `Inner`, returning the active
    /// [`Device`], its response metadata, and an admission [`crate::admission::Pass`] for off-lock work.
    fn admit_pass(
        &self,
        g: &Inner,
        req: &Request,
        queued_at: Instant,
        received_gen: u64,
        ctx: &CallCtx,
        long: Option<crate::admission::Long>,
    ) -> Result<(Device, Option<crate::protocol::ResponseDevice>, crate::admission::Pass), Response> {
        self.check_attachment(req, g, received_gen, ctx.expect_endpoint.as_deref())?;
        check_screen_gen(g, ctx.expect_screen_gen)?;
        if let Err(r) = admit(req, queued_at, ctx, g.conn.device().map(|d| d.udid.as_str())) {
            return Err(r.with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        let Some(device) = g.conn.device().cloned() else {
            return Err(Response::error(ictl_l10n::tr!("手机未连接", "Phone not connected")));
        };
        let resp_dev = response_device(g);
        let pass = self
            .gate
            .admit(long)
            .map_err(|e| Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight))?;
        Ok((device, resp_dev, pass))
    }

    /// Common off-lock execution path for requests that run with an admission [`crate::admission::Pass`] (`Lane::Install`
    /// and read-only `Lane::Apart` operations): acquires `Inner` through [`Self::lock_admitted`] so task pauses,
    /// takeovers, or stops while queued are never bypassed, takes a pass under `Inner`, drops `Inner`, executes `work`,
    /// and checks Wi-Fi TLS identity afterwards.
    #[allow(clippy::too_many_arguments)]
    async fn run_with_pass<F, Fut>(
        &self,
        req: &Request,
        queued_at: &mut Instant,
        received_gen: u64,
        ctx: &mut CallCtx,
        permit: &ictl_tasks::TaskPermit,
        long: Option<crate::admission::Long>,
        timing: &mut ictl_tasks::StepTimingDelta,
        work: F,
    ) -> Response
    where
        F: FnOnce(Device, Option<crate::protocol::ResponseDevice>, crate::admission::Pass) -> Fut,
        Fut: std::future::Future<Output = (Device, crate::admission::Pass, Response)>,
    {
        let (device, resp_dev, pass) = {
            let g = match self
                .lock_admitted_timed(
                    &self.inner,
                    req,
                    permit.queue_check(),
                    queued_at,
                    &mut ctx.gone,
                    true,
                    Some(timing),
                )
                .await
            {
                Ok(g) => g,
                Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
            };
            if let Err(r) = crate::mode::recheck_mode_for_admitted(permit.queue_check(), ctx.control_mode, req) {
                return r;
            }
            match self.admit_pass(&g, req, *queued_at, received_gen, ctx, long) {
                Ok(v) => v,
                Err(r) => return r,
            }
        };
        let t_work = Instant::now();
        let (device, pass, response) = work(device, resp_dev, pass).await;
        timing.dispatch = timing.dispatch.saturating_add(t_work.elapsed());
        self.check_wifi_identity(&device).await;
        drop(pass);
        response
    }

    /// Acquires `self.afc_lock` and validates task state, attachment, device lease, and RSD target under `self.inner`,
    /// never holding `self.afc_lock` or `self.inner` while waiting for a paused/taken-over AI task to resume.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    async fn acquire_afc_transfer<'a>(
        &'a self,
        req: &Request,
        admission: &ictl_tasks::TaskPermit,
        queued_at: &mut Instant,
        received_gen: u64,
        ctx: &mut CallCtx,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Result<
        (
            tokio::sync::MutexGuard<'a, ()>,
            Device,
            Option<crate::protocol::ResponseDevice>,
            crate::admission::Pass,
            Option<ictl_device::afc::AfcRsdTarget>,
        ),
        Response,
    > {
        loop {
            // 1. Acquire `afc_lock` via `lock_admitted_timed`: if the task was paused/taken-over while waiting behind
            //    another transfer, `lock_admitted_timed` drops `afc_lock` before awaiting `wait_running` so human CLI
            //    `pull`/`push` is never starved.
            let afc_guard = self
                .lock_admitted_timed(
                    &self.afc_lock,
                    req,
                    admission.queue_check(),
                    queued_at,
                    &mut ctx.gone,
                    false,
                    Some(timing),
                )
                .await
                .map_err(|r| r.with_failure(Delivery::NotSent, FailureStage::Preflight))?;

            // 2. While holding `afc_lock`, briefly acquire `inner` (lock order: `afc_lock` -> `inner`, acyclic globally)
            //    to re-check task state, attachment/endpoint/screen_gen/device, take `Pass`, and snapshot RSD target.
            let waiting = Waiting::new(self);
            let t_lock = Instant::now();
            let g_res = acquire(&self.inner, &mut ctx.gone).await;
            timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
            let g = match g_res {
                Ok(g) => g,
                Err(r) => return Err(r.with_failure(Delivery::NotSent, FailureStage::Preflight)),
            };
            drop(waiting);

            match self.preflight_task_check(req, admission.queue_check(), &mut ctx.gone) {
                TaskCheck::Admitted => {}
                TaskCheck::Refused(r) => return Err(r),
                TaskCheck::Retry => {
                    drop(g);
                    drop(afc_guard);
                    continue;
                }
                TaskCheck::Wait(t) => {
                    drop(g);
                    drop(afc_guard);
                    let t_wait = Instant::now();
                    let w_res = t.wait_running(&mut ctx.gone).await;
                    let dt = t_wait.elapsed();
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                    w_res.map_err(|r| r.with_failure(Delivery::NotSent, FailureStage::Preflight))?;
                    *queued_at = Instant::now();
                    continue;
                }
            }
            crate::mode::recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, req)?;

            let (device, resp_dev, pass) = self.admit_pass(&g, req, *queued_at, received_gen, ctx, None)?;
            let rsd = g.session.tunnel.as_ref().and_then(ictl_device::Tunnel::afc_rsd_target);
            drop(g);

            match self.preflight_task_check(req, admission.queue_check(), &mut ctx.gone) {
                TaskCheck::Admitted => {
                    crate::mode::recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, req)?;
                    return Ok((afc_guard, device, resp_dev, pass, rsd));
                }
                TaskCheck::Refused(r) => return Err(r),
                TaskCheck::Retry => {
                    drop(pass);
                    drop(afc_guard);
                    continue;
                }
                TaskCheck::Wait(t) => {
                    drop(pass);
                    drop(afc_guard);
                    let t_wait = Instant::now();
                    let w_res = t.wait_running(&mut ctx.gone).await;
                    let dt = t_wait.elapsed();
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                    w_res.map_err(|r| r.with_failure(Delivery::NotSent, FailureStage::Preflight))?;
                    *queued_at = Instant::now();
                    continue;
                }
            }
        }
    }

    /// A task's scope from names or bundle IDs: the bundle IDs, each once. `Err` names the app that isn't there
    pub(crate) async fn resolve_scope(
        &self,
        latch: &crate::core::locks::SelectLatchGuard<'_>,
        apps: &[String],
    ) -> crate::error::Result<Vec<String>> {
        let apps: Vec<&str> = apps.iter().map(|a| a.trim()).filter(|a| !a.is_empty()).collect();
        if apps.is_empty() {
            return Ok(Vec::new());
        }
        let mut g = latch.lock_inner_ref().await;
        let mut out: Vec<String> = Vec::new();
        for a in apps {
            let b = self.resolve_app(&mut g, a).await?;
            if !out.iter().any(|x| x.eq_ignore_ascii_case(&b)) {
                out.push(b);
            }
        }
        Ok(out)
    }

    /// [`Self::handle`] once the tasks let the request through
    async fn handle_admitted(
        self: &Arc<Self>,
        req: Request,
        mut queued_at: Instant,
        received_gen: u64,
        mut ctx: CallCtx,
        verified: VerifiedAdmission,
        timing: &mut ictl_tasks::StepTimingDelta,
    ) -> Response {
        if let Err(r) = crate::mode::recheck_mode_for_admitted(verified.queue_check(), ctx.control_mode, &req) {
            return r;
        }
        let text = |r: crate::error::Result<String>| {
            r.map(|t| Response::text_with(t, crate::protocol::Outcome::default())).unwrap_or_else(Response::error)
        };
        // Validated read-only background poll (`ictl_protocol::BACKGROUND`): strictly limited to the 4 read-only polls
        // below so callers cannot bypass the privacy guard by setting `background: true` on Screenshot/Tap/TypeText.
        let effective_background = ctx.background
            && !req.is_device_action()
            && matches!(
                req,
                Request::Status
                    | Request::AlertCheck
                    | Request::ListApps { .. }
                    | Request::ListElements { keep_locked: true, .. }
            );
        let privacy_exempt_caller = ctx.watched || effective_background;
        if matches!(lane(&req), Lane::Web) {
            // Web Inspector talks to the page, not to WDA: its own lock, the device lock only to look up the device.
            // Any AI task `WebEval` carries `VerifiedAdmission::PageEval(PendingPageEvalGate)` (never a regular
            // `TaskPermit`) and must confirm + verify `PageIdentity` on round 2 to mint `PageEvalPermit` (D31 + A6-a);
            // non-task / takeover calls carry `VerifiedAdmission::Permit` and obtain a direct `PageEvalPermit` (and
            // `WebTargets` strictly requires `VerifiedAdmission::Permit`).
            let mut approved: Option<ictl_tasks::ApprovedPageEval<crate::web::PageIdentity>> = None;
            loop {
                let mut slot = match self
                    .lock_admitted_timed(
                        &self.web,
                        &req,
                        verified.queue_check(),
                        &mut queued_at,
                        &mut ctx.gone,
                        false,
                        Some(timing),
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                };
                let (device, resp_dev, pass) = {
                    let t_lock = Instant::now();
                    let g_res = acquire(&self.inner, &mut ctx.gone).await;
                    timing.lock_wait = timing.lock_wait.saturating_add(t_lock.elapsed());
                    let g = match g_res {
                        Ok(g) => g,
                        Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                    };
                    // Re-check caller cancellation and task state after waiting for `self.inner`.
                    match self.preflight_task_check(&req, verified.queue_check(), &mut ctx.gone) {
                        TaskCheck::Admitted => {}
                        TaskCheck::Refused(r) => return r,
                        TaskCheck::Retry => {
                            drop(g);
                            drop(slot);
                            continue;
                        }
                        TaskCheck::Wait(t) => {
                            drop(g);
                            drop(slot);
                            let t_wait = Instant::now();
                            let w_res = t.wait_running(&mut ctx.gone).await;
                            let dt = t_wait.elapsed();
                            timing.admit = timing.admit.saturating_add(dt);
                            timing.human_wait = timing.human_wait.saturating_add(dt);
                            if let Err(r) = w_res {
                                return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                            }
                            queued_at = Instant::now();
                            continue;
                        }
                    }
                    if let Err(r) =
                        crate::mode::recheck_mode_for_admitted(verified.queue_check(), ctx.control_mode, &req)
                    {
                        return r;
                    }
                    match self.admit_pass(&g, &req, queued_at, received_gen, &ctx, None) {
                        Ok(v) => v,
                        Err(r) => return r,
                    }
                };
                let (target, expression, timeout_ms) = match &req {
                    Request::WebTargets => {
                        let VerifiedAdmission::Permit(permit) = &verified else {
                            unreachable!("Request::WebTargets always yields TaskPermit")
                        };
                        let t_obs = Instant::now();
                        let r = match permit.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt_caller) {
                            ictl_tasks::PrivacyGate::Exempt(_pp) => self.web_targets(&mut slot, &device, None).await,
                            ictl_tasks::PrivacyGate::Check { pending, .. } => {
                                let res = self.web_targets(&mut slot, &device, Some(&pending)).await;
                                let _pp = pending.allow_clean();
                                res
                            }
                        };
                        timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                        drop(slot);
                        self.check_wifi_identity(&device).await;
                        drop(pass);
                        return text(r).with_device(resp_dev);
                    }
                    Request::WebEval { target, expression, timeout_ms } => (target, expression, *timeout_ms),
                    _ => unreachable!("lane"),
                };
                let gate = match &verified {
                    VerifiedAdmission::Permit(permit) => {
                        let Some(page_permit) = permit.direct_page_eval() else {
                            unreachable!("AI task WebEval never produces a regular TaskPermit")
                        };
                        match permit.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt_caller) {
                            ictl_tasks::PrivacyGate::Exempt(_pp) => crate::web::EvalGate::Direct(page_permit),
                            ictl_tasks::PrivacyGate::Check { pending, .. } => {
                                crate::web::EvalGate::DirectGuarded(page_permit, pending)
                            }
                        }
                    }
                    VerifiedAdmission::PageEval(page_gate) => match approved.take() {
                        Some(verified_page) => crate::web::EvalGate::Approved(verified_page),
                        None => crate::web::EvalGate::Ask(page_gate.task()),
                    },
                };
                let timeout = Duration::from_millis(timeout_ms);
                let t_eval = Instant::now();
                let result = self.web_eval(&mut slot, &device, target, expression, timeout, gate).await;
                let eval_dur = t_eval.elapsed();
                if matches!(&result, Err(crate::web::EvalError::Ask(_) | crate::web::EvalError::Refused(_))) {
                    timing.observe = timing.observe.saturating_add(eval_dur);
                } else {
                    timing.dispatch = timing.dispatch.saturating_add(eval_dur);
                }
                let mutated = matches!(&result, Ok(_) | Err(crate::web::EvalError::Failed(_)));
                let eval_screen_gen = if mutated {
                    let mut g = self.inner.lock().await;
                    if pass.same_lease() && g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&device.udid)) {
                        g.cache.elements = None;
                        g.cache.screenshot = None;
                        g.cache.swiped_tree = None;
                        g.cache.swiped_snap = None;
                        g.cache.last_tap = None;
                        g.cache.seen = Default::default();
                        Some(g.bump_screen_gen())
                    } else {
                        None
                    }
                } else {
                    None
                };
                drop(slot);
                self.check_wifi_identity(&device).await;
                // Release the admission pass before potentially waiting on interactive user confirmation.
                drop(pass);
                match result {
                    Ok(v) => {
                        let response = text(Ok(v)).with_device(resp_dev);
                        return eval_screen_gen.map_or(response.clone(), |sg| response.with_screen_gen(sg));
                    }
                    Err(crate::web::EvalError::Failed(e)) => {
                        let response = text(Err(e)).with_device(resp_dev);
                        return eval_screen_gen.map_or(response.clone(), |sg| response.with_screen_gen(sg));
                    }
                    Err(crate::web::EvalError::Refused(r)) => {
                        return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                    }
                    // Ask the user with `self.web`, `self.inner`, and the admission `Pass` all released; once
                    // approved, `ictl-tasks` mints `ApprovedPageEval<PageIdentity>`, then round 2 re-locks, re-runs
                    // `preflight_task_check`, re-picks the page, and calls `verify(&current)` to mint `PageEvalPermit`.
                    Err(crate::web::EvalError::Ask(ask)) => {
                        let VerifiedAdmission::PageEval(page_gate) = &verified else {
                            unreachable!("asked only for AI task WebEval")
                        };
                        let t_wait = Instant::now();
                        let res =
                            page_gate.confirm(ask.page, ask.action, ask.detail, ctx.task_step, &mut ctx.gone).await;
                        let dt = t_wait.elapsed();
                        timing.admit = timing.admit.saturating_add(dt);
                        timing.human_wait = timing.human_wait.saturating_add(dt);
                        let verified_page = match res {
                            Ok(v) => v,
                            Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                        };
                        approved = Some(verified_page);
                        queued_at = Instant::now();
                    }
                }
            }
        }
        // Every non-Web lane strictly requires a verified `TaskPermit`; `PendingPageEvalGate` can never cross here.
        let VerifiedAdmission::Permit(admission) = verified else {
            unreachable!("PendingPageEvalGate is exclusively for Request::WebEval in Lane::Web")
        };
        let admission = &admission;
        match lane(&req) {
            Lane::Snapshot => unreachable!("handled above"),
            Lane::Web => unreachable!("handled above"),
            Lane::Task => {
                return Response::error(ictl_l10n::tr!(
                    "task_open、task_events、annotation_events、wda_forward 是流式请求，要用对应的流式接口打开",
                    "task_open, task_events, annotation_events and wda_forward are streaming requests"
                ));
            }
            Lane::Annotate => {
                return self.handle_annotate(&req, queued_at, received_gen, &mut ctx, admission, timing).await;
            }
            Lane::Setup => {
                let Request::SetupStep { udid, step } = &req else { unreachable!("lane") };
                if ctx.task.is_some() {
                    return Response::error(ictl_l10n::tr!("AI 任务不能做设置步骤", "An AI task can't do setup steps"))
                        .with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
                return text(self.setup_step(udid, *step).await);
            }
            Lane::Select if matches!(req, Request::PinCurrent { .. }) => {
                let Request::PinCurrent { udid, expect_token } = &req else { unreachable!("lane") };
                if ctx.task.is_some() {
                    return Response::error(ictl_l10n::tr!("AI 任务不能固定设备", "An AI task can't pin the device"))
                        .with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
                return text(self.pin_current(udid, expect_token).await);
            }
            Lane::Select => {
                let Request::SelectDevice { device, source } = &req else { unreachable!("lane") };
                return self.select_admitted(device, source.as_deref(), &req, queued_at, &mut ctx).await;
            }
            // 重签自己分段持锁：签名、安装要几十秒，期间不挡住别的请求
            Lane::Resign => {
                let Request::Resign { force } = req else { unreachable!("lane") };
                return self
                    .resign_admitted(
                        force,
                        ctx.expect_udid.as_deref(),
                        ctx.expect_endpoint.as_deref(),
                        &req,
                        admission,
                        ctx.control_mode,
                        &mut queued_at,
                        &mut ctx.gone,
                    )
                    .await;
            }
            // an install can take minutes and doesn't hold the device lock; installs queue among themselves
            Lane::Install => {
                let path = match &req {
                    Request::InstallApp { path } => path.clone(),
                    _ => unreachable!("lane"),
                };
                // long: a switch is refused while it runs, rather than waiting minutes for it
                return self
                    .run_with_pass(
                        &req,
                        &mut queued_at,
                        received_gen,
                        &mut ctx,
                        admission,
                        Some(crate::admission::Long::Install),
                        timing,
                        |device, _resp_dev, pass| async move {
                            // install_app clears the app lists itself once installed
                            let r = self.install_app(&device, &pass, &path).await;
                            let mut resp = text(r);
                            if !matches!(resp, Response::Error { failure: Some(f), .. } if f.delivery == Delivery::NotSent)
                            {
                                let sg = self.inner.lock().await.bump_screen_gen();
                                resp = resp.with_screen_gen(sg);
                            }
                            (device, pass, resp)
                        },
                    )
                    .await;
            }
            // the checks of this machine first, without the device lock; then any off-lock Wi-Fi probes for
            // non-controlled devices; finally the phone's own state and report assembly with the lock
            Lane::Doctor => {
                let t_host = Instant::now();
                let host = self.doctor_host().await;
                timing.observe = timing.observe.saturating_add(t_host.elapsed());
                let mut g = match self
                    .lock_admitted_timed(
                        &self.inner,
                        &req,
                        admission.queue_check(),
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
                self.maybe_block_identity(&mut g).await;
                if let Err(r) = self.check_attachment(&req, &g, received_gen, ctx.expect_endpoint.as_deref()) {
                    return r;
                }
                if let Err(r) = admit(&req, queued_at, &ctx, g.conn.device().map(|d| d.udid.as_str())) {
                    return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
                if let Err(e) = self.gate.check_open() {
                    return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
                }
                let off_lock_targets = self.doctor_off_lock_wifi_targets(&g, &host);
                let off_lock_probes = if off_lock_targets.is_empty() {
                    None
                } else {
                    let probe_gen = host.listed_gen;
                    drop(g);
                    let t_probe = Instant::now();
                    let probes = self.doctor_probe_off_lock_wifi(probe_gen, off_lock_targets, &mut ctx.gone).await;
                    timing.observe = timing.observe.saturating_add(t_probe.elapsed());
                    let Some(probes) = probes else {
                        return cancelled().with_failure(Delivery::NotSent, FailureStage::Preflight);
                    };
                    queued_at = Instant::now();
                    g = match self
                        .lock_admitted_timed(
                            &self.inner,
                            &req,
                            admission.queue_check(),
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
                    self.maybe_block_identity(&mut g).await;
                    if let Err(r) = self.check_attachment(&req, &g, received_gen, ctx.expect_endpoint.as_deref()) {
                        return r;
                    }
                    if let Err(r) = admit(&req, queued_at, &ctx, g.conn.device().map(|d| d.udid.as_str())) {
                        return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                    }
                    if let Err(e) = self.gate.check_open() {
                        return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
                    }
                    Some(probes)
                };
                let t_doc = Instant::now();
                let report = self.doctor(&mut g, host, off_lock_probes.as_ref()).await;
                timing.observe = timing.observe.saturating_add(t_doc.elapsed());
                let text = report.render_text();
                return Response::Text {
                    text,
                    outcome: None,
                    data: Some(crate::protocol::Data::Doctor(Box::new(report))),
                    device: None,
                }
                .with_device(response_device(&g));
            }
            // lockdown services of their own (crash reports, uninstalling): taking seconds, they don't hold the
            // device lock, which taps and reads wait for; like installs
            Lane::Apart => match &req {
                Request::CrashReports { filter, name } => {
                    let (filter, name) = (filter.clone(), name.clone());
                    let mut approved_crash: Option<ictl_tasks::ApprovedPrivacy<String>> = None;
                    loop {
                        let (device, resp_dev, pass, protected_procs) = {
                            let g = match self
                                .lock_admitted_timed(
                                    &self.inner,
                                    &req,
                                    admission.queue_check(),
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
                            let (device, resp_dev, pass) =
                                match self.admit_pass(&g, &req, queued_at, received_gen, &ctx, None) {
                                    Ok(v) => v,
                                    Err(r) => return r,
                                };
                            let protected_procs = crate::tools::privacy::ProtectedProcesses::from_cached(
                                &g,
                                &self.cfg.privacy_policy,
                                admission.actor().map(Arc::as_ref),
                                None,
                            );
                            (device, resp_dev, pass, protected_procs)
                        };
                        let gate = admission.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt_caller);
                        let privacy_active = matches!(gate, ictl_tasks::PrivacyGate::Check { .. });
                        let allow_once = approved_crash.take().and_then(|a| a.verify(&name).ok()).is_some();
                        let t_disp = Instant::now();
                        let read = self
                            .crash_reports(
                                &device,
                                &filter,
                                &name,
                                privacy_active,
                                &protected_procs,
                                admission.actor().map(Arc::as_ref),
                                allow_once,
                            )
                            .await;
                        timing.dispatch = timing.dispatch.saturating_add(t_disp.elapsed());
                        self.check_wifi_identity(&device).await;
                        drop(pass);
                        match read {
                            Ok(crate::devtools::CrashRead::Text(body)) => {
                                if let ictl_tasks::PrivacyGate::Check { pending, .. } = gate {
                                    let _pp = pending.allow_clean();
                                }
                                return text(Ok(body)).with_device(resp_dev);
                            }
                            Err(e) => return text(Err(e)).with_device(resp_dev),
                            Ok(crate::devtools::CrashRead::Protected(matched)) => {
                                let ictl_tasks::PrivacyGate::Check { pending, .. } = gate else {
                                    unreachable!("Protected only returned when privacy_active")
                                };
                                if !pending.is_actor() {
                                    return pending
                                        .deny_standalone(&matched)
                                        .with_failure(Delivery::NotSent, FailureStage::Preflight);
                                }
                                let t_wait = Instant::now();
                                let res = pending
                                    .confirm_in_task(
                                        &matched,
                                        name.clone(),
                                        "读取崩溃报告",
                                        "Read crash report",
                                        false,
                                        ctx.task_step,
                                        &mut ctx.gone,
                                    )
                                    .await;
                                let dt = t_wait.elapsed();
                                timing.admit = timing.admit.saturating_add(dt);
                                timing.human_wait = timing.human_wait.saturating_add(dt);
                                let approved = match res {
                                    Ok(a) => a,
                                    Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                                };
                                approved_crash = Some(approved);
                                queued_at = Instant::now();
                            }
                        }
                    }
                }
                Request::UninstallApp { app } => {
                    let app = app.clone();
                    let (device, pass, bid) = loop {
                        let mut g = match self
                            .lock_admitted_timed(
                                &self.inner,
                                &req,
                                admission.queue_check(),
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
                        if let Err(r) =
                            crate::mode::recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, &req)
                        {
                            return r;
                        }
                        let (device, _resp_dev, pass) =
                            match self.admit_pass(&g, &req, queued_at, received_gen, &ctx, None) {
                                Ok(v) => v,
                                Err(r) => return r,
                            };
                        // which app: from the lists, with the lock (they are cached there)
                        let t_obs = Instant::now();
                        let bid_res = self.uninstall_target_of(&mut g, &app).await;
                        timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                        let bid = match bid_res {
                            Ok(b) => b,
                            Err(e) => return text(Err(e)),
                        };
                        match admission.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt_caller) {
                            ictl_tasks::PrivacyGate::Exempt(_pp) => {}
                            ictl_tasks::PrivacyGate::Check { pending, .. } => {
                                // AI tasks already confirmed unconditionally via `ScopeGate::Always` (never writing
                                // `protected_approved`); non-exempt standalone MCP hard-denies protected apps here.
                                if !pending.is_actor()
                                    && let ictl_tasks::PrivacyDecision::Deny(matched) = pending.check_bundle(&bid)
                                {
                                    drop(g);
                                    drop(pass);
                                    return pending
                                        .deny_standalone(&matched)
                                        .with_failure(Delivery::NotSent, FailureStage::Preflight);
                                }
                                let _pp = pending.allow_clean();
                            }
                        }
                        // Re-check caller cancellation and task state after the async app-list resolution and right
                        // before submitting the destructive uninstall to the device: on cancellation return `NotSent`
                        // immediately without re-entering the loop; on pause/takeover release `pass` first, await
                        // resumption, then re-validate from the start.
                        drop(g);
                        match self.preflight_task_check(&req, admission.queue_check(), &mut ctx.gone) {
                            TaskCheck::Admitted => {
                                if let Err(r) = crate::mode::recheck_mode_for_admitted(
                                    admission.queue_check(),
                                    ctx.control_mode,
                                    &req,
                                ) {
                                    drop(pass);
                                    return r;
                                }
                                break (device, pass, bid);
                            }
                            TaskCheck::Refused(r) => return r,
                            TaskCheck::Retry => {
                                drop(pass);
                                continue;
                            }
                            TaskCheck::Wait(t) => {
                                drop(pass);
                                let t_wait = Instant::now();
                                let w_res = t.wait_running(&mut ctx.gone).await;
                                let dt = t_wait.elapsed();
                                timing.admit = timing.admit.saturating_add(dt);
                                timing.human_wait = timing.human_wait.saturating_add(dt);
                                if let Err(r) = w_res {
                                    return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                                }
                                queued_at = Instant::now();
                                continue;
                            }
                        }
                    };
                    let t_disp = Instant::now();
                    #[cfg(test)]
                    let r = if let Some(ops) = self.test_device_ops.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                        ops.lock().unwrap_or_else(|p| p.into_inner()).push(format!("uninstall:{bid}"));
                        Ok(())
                    } else {
                        device.uninstall(&bid).await
                    };
                    #[cfg(not(test))]
                    let r = device.uninstall(&bid).await;
                    timing.dispatch = timing.dispatch.saturating_add(t_disp.elapsed());
                    self.check_wifi_identity(&device).await;
                    // an action on the phone: what was read of the screen and the apps is out of date
                    let mut g = self.inner.lock().await;
                    if pass.same_lease() && g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&device.udid)) {
                        g.dev.invalidate_apps();
                        g.cache.reset();
                    }
                    let sg = g.bump_screen_gen();
                    drop(g);
                    self.record_action();
                    return text(r.map(|()| ictl_l10n::trf!("已卸载 {bid}", "Uninstalled {bid}")).map_err(Into::into))
                        .with_screen_gen(sg);
                }
                Request::AfcPull { remote_path, local_rel_path } => {
                    let (remote_path, local_rel_path) = (remote_path.clone(), local_rel_path.clone());
                    let (afc_guard, device, resp_dev, pass, rsd) = match self
                        .acquire_afc_transfer(&req, admission, &mut queued_at, received_gen, &mut ctx, timing)
                        .await
                    {
                        Ok(v) => v,
                        Err(r) => return r,
                    };
                    let mut gone_fired = false;
                    let t_disp = Instant::now();
                    let res = self
                        .afc_pull(&device, rsd, &remote_path, local_rel_path.as_deref(), || {
                            if !gone_fired && let Some(rx) = ctx.gone.as_mut() {
                                match rx.try_recv() {
                                    Ok(()) => {
                                        gone_fired = true;
                                        ctx.gone = None;
                                    }
                                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                                        ctx.gone = None;
                                    }
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                                }
                            }
                            !gone_fired
                                && !self.shutting_down()
                                && pass.same_lease()
                                && matches!(
                                    self.tasks.still(admission.queue_check(), &req),
                                    ictl_tasks::Still::Admitted
                                )
                                && crate::mode::recheck_mode_for_admitted(
                                    admission.queue_check(),
                                    ctx.control_mode,
                                    &req,
                                )
                                .is_ok()
                        })
                        .await;
                    drop(afc_guard);
                    timing.dispatch = timing.dispatch.saturating_add(t_disp.elapsed());
                    self.check_wifi_identity(&device).await;
                    drop(pass);
                    return match res {
                        Ok((summary, transfer)) => Response::text_data(
                            summary,
                            crate::protocol::Outcome::default(),
                            Some(crate::protocol::Data::AfcTransfer(Box::new(transfer))),
                        )
                        .with_device(resp_dev),
                        Err(e) => e.response().with_device(resp_dev),
                    };
                }
                Request::AfcPush { local_rel_path, remote_path } => {
                    let (local_rel_path, remote_path) = (local_rel_path.clone(), remote_path.clone());
                    let (afc_guard, device, resp_dev, pass, rsd) = match self
                        .acquire_afc_transfer(&req, admission, &mut queued_at, received_gen, &mut ctx, timing)
                        .await
                    {
                        Ok(v) => v,
                        Err(r) => return r,
                    };
                    let mut gone_fired = false;
                    let t_disp = Instant::now();
                    let res = self
                        .afc_push(&device, rsd, &local_rel_path, &remote_path, || {
                            if !gone_fired && let Some(rx) = ctx.gone.as_mut() {
                                match rx.try_recv() {
                                    Ok(()) => {
                                        gone_fired = true;
                                        ctx.gone = None;
                                    }
                                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                                        ctx.gone = None;
                                    }
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                                }
                            }
                            !gone_fired
                                && !self.shutting_down()
                                && pass.same_lease()
                                && matches!(
                                    self.tasks.still(admission.queue_check(), &req),
                                    ictl_tasks::Still::Admitted
                                )
                                && crate::mode::recheck_mode_for_admitted(
                                    admission.queue_check(),
                                    ctx.control_mode,
                                    &req,
                                )
                                .is_ok()
                        })
                        .await;
                    drop(afc_guard);
                    timing.dispatch = timing.dispatch.saturating_add(t_disp.elapsed());
                    self.check_wifi_identity(&device).await;
                    drop(pass);
                    match res {
                        Ok((summary, transfer)) => {
                            let sg = {
                                let mut g = self.inner.lock().await;
                                g.bump_screen_gen()
                            };
                            self.record_action();
                            return Response::text_data(
                                summary,
                                crate::protocol::Outcome::default(),
                                Some(crate::protocol::Data::AfcTransfer(Box::new(transfer))),
                            )
                            .with_device(resp_dev)
                            .with_screen_gen(sg);
                        }
                        Err(e) => {
                            let resp = e.response();
                            if resp.delivery(&req) != Delivery::NotSent {
                                let mut g = self.inner.lock().await;
                                g.bump_screen_gen();
                                drop(g);
                                self.record_action();
                            }
                            return resp.with_device(resp_dev);
                        }
                    }
                }
                _ => unreachable!("lane"),
            },
            Lane::WaitAuth => {
                let Request::WaitAuth { ref reason, timeout_ms, ref expect_text } = req else { unreachable!("lane") };
                return self
                    .run_wait_auth(
                        &req,
                        reason,
                        Duration::from_millis(timeout_ms),
                        crate::tools::env_guard::WAIT_AUTH_POLL_INTERVAL,
                        expect_text.as_deref(),
                        queued_at,
                        received_gen,
                        &mut ctx,
                        admission,
                        privacy_exempt_caller,
                        timing,
                    )
                    .await;
            }
            Lane::Device => {}
        }

        // a check the page repeats anyway: only while nothing else wants the phone ([`ictl_protocol::BACKGROUND`])
        let background = effective_background;
        let privacy_active = self.cfg.privacy_policy.enabled
            && (admission.is_actor() || (admission.is_free() && !privacy_exempt_caller));
        // someone is acting on the phone: a slow check now would sit in WDA's queue before their next action (giving
        // up waiting for its answer doesn't stop WDA working on it)
        let acting = || {
            let last = *self.last_action.lock().unwrap_or_else(|p| p.into_inner());
            last.is_some_and(|t| t.elapsed() < quiet_before(&req))
        };
        let mut approved_privacy: Option<ictl_tasks::ApprovedPrivacy<String>> = None;
        let mut approved_sensitive: Option<ictl_tasks::ApprovedSensitive<crate::tools::SensitiveFingerprint>> = None;
        let (response, mut g_guard, invalidates, observation) = loop {
            let mut g_guard = if background {
                if acting() {
                    return gave_way();
                }
                match self.inner.try_lock() {
                    Ok(g) if self.waiting.load(std::sync::atomic::Ordering::SeqCst) == 0 => g,
                    _ => return gave_way(),
                }
            } else {
                // still let through now that it holds the lock: the task may have been paused or taken over meanwhile
                match self
                    .lock_admitted_timed(
                        &self.inner,
                        &req,
                        admission.queue_check(),
                        &mut queued_at,
                        &mut ctx.gone,
                        true,
                        Some(timing),
                    )
                    .await
                {
                    Ok(g) => g,
                    Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                }
            };
            let g = &mut *g_guard;
            let cur_mode = match crate::mode::recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, &req)
            {
                Ok(m) => m,
                Err(r) => return r,
            };
            self.maybe_block_identity(g).await;
            if let Err(r) = admit(&req, queued_at, &ctx, g.conn.device().map(|d| d.udid.as_str())) {
                return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            if let Err(r) = self.check_attachment(&req, g, received_gen, ctx.expect_endpoint.as_deref()) {
                return r;
            }
            let observation = ictl_tasks::observes(&req).then(|| self.gate.generation());
            // a switch let go of the device lock to wait: nothing reaches the old device meanwhile (listing doesn't)
            if !matches!(req, Request::ListDevices { .. } | Request::WifiList | Request::Wifi { on: false, .. })
                && let Err(e) = self.gate.check_open()
            {
                return Response::error(e).with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            if let Err(r) = check_screen_gen(g, ctx.expect_screen_gen) {
                return r;
            }
            let mut probe = crate::tools::env_guard::LockProbeCache::default();
            let t_call = Instant::now();
            let call_res = self.check_call_guard_in_lock(g, &req, admission, ctx.watched, background, &mut probe).await;
            timing.observe = timing.observe.saturating_add(t_call.elapsed());
            if let Err(r) = call_res {
                return r;
            }
            let t_scope = Instant::now();
            let scope_res = self.scope_recheck(g, &req, admission, &mut probe).await;
            timing.observe = timing.observe.saturating_add(t_scope.elapsed());
            if let Err(r) = scope_res {
                return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            // `iphone_batch(stop_on_app_change=true)`: checked with the lock the action then runs under, so the app can't
            // change in between
            let t_exp = Instant::now();
            let exp_res = self.check_expected_app(g, ctx.expect_app.as_deref(), Some(&mut probe)).await;
            timing.observe = timing.observe.saturating_add(t_exp.elapsed());
            if let Err(r) = exp_res {
                return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
            }
            // Execution-time privacy guard witness (`1A`): strictly BEFORE cache reads, sensitive checks, and dispatch.
            let mut one_shot_privacy_bundle: Option<String> = None;
            let privacy_permit = match admission.privacy_gate(&req, &self.cfg.privacy_policy, privacy_exempt_caller) {
                ictl_tasks::PrivacyGate::Exempt(permit) => permit,
                ictl_tasks::PrivacyGate::Check { check, pending } => {
                    let t_priv = Instant::now();
                    let priv_out = Box::pin(self.check_privacy_gate(g, &check, &pending, &req, &mut probe)).await;
                    timing.observe = timing.observe.saturating_add(t_priv.elapsed());
                    match priv_out {
                        PrivacyGateOutcome::Clean => pending.allow_clean(),
                        PrivacyGateOutcome::Deny(matched) => {
                            return pending
                                .deny_standalone(&matched)
                                .with_failure(Delivery::NotSent, FailureStage::Preflight);
                        }
                        PrivacyGateOutcome::Confirm {
                            matched,
                            target_key,
                            action_zh,
                            action_en,
                            remember_for_task,
                        } => match approved_privacy.take().and_then(|a| a.verify(&target_key).ok()) {
                            Some(permit) => {
                                if !remember_for_task {
                                    one_shot_privacy_bundle = Some(target_key);
                                }
                                permit
                            }
                            None => {
                                drop(g_guard);
                                let t_wait = Instant::now();
                                let res = pending
                                    .confirm_in_task(
                                        &matched,
                                        target_key,
                                        action_zh,
                                        action_en,
                                        remember_for_task,
                                        ctx.task_step,
                                        &mut ctx.gone,
                                    )
                                    .await;
                                let dt = t_wait.elapsed();
                                timing.admit = timing.admit.saturating_add(dt);
                                timing.human_wait = timing.human_wait.saturating_add(dt);
                                let approved = match res {
                                    Ok(approved) => approved,
                                    Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                                };
                                approved_privacy = Some(approved);
                                queued_at = Instant::now();
                                continue;
                            }
                        },
                    }
                }
            };
            // Top notification banner guard (`1E`): strictly BEFORE `sensitive_gate` so `Block` fails fast without
            // prompting and `Dismiss` clears the banner before `sensitive_gate` evaluates the real underlying UI.
            let t_banner = Instant::now();
            let banner_res =
                self.check_banner_guard_coords(g, &req, admission, ctx.watched, background, &mut probe).await;
            timing.observe = timing.observe.saturating_add(t_banner.elapsed());
            match banner_res {
                Ok(true) => {
                    // Dismiss advanced `screen_gen`; anchor `expect_screen_gen` so a subsequent `sensitive_gate`
                    // confirmation loop does not self-reject with `stale_screen`.
                    if ctx.expect_screen_gen.is_some() {
                        ctx.expect_screen_gen = Some(g.screen_gen);
                    }
                }
                Ok(false) => {}
                Err(r) => return r,
            }
            // Execution-time sensitive guard witness (`A6-a`, `1A`): coordinate gestures, `TapElement`, and password/OTP
            // text inputs clear against live UI state (or verify a human-approved fingerprint) before entering dispatch.
            let mut secret_field_active = false;
            let dispatch_sensitive = match admission.sensitive_gate(
                &req,
                self.cfg.guard_sensitive,
                self.cfg.privacy_policy.enabled,
                privacy_exempt_caller,
            ) {
                ictl_tasks::SensitiveGate::Exempt(permit) => DispatchSensitive::Cleared(permit),
                ictl_tasks::SensitiveGate::CheckCoordinates(pending) => {
                    let t_obs = Instant::now();
                    let found = self.check_sensitive_coords(g, &req).await;
                    timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                    match found {
                        None => DispatchSensitive::Cleared(pending.allow_clean()),
                        Some(ask) => match approved_sensitive.take().and_then(|a| a.verify(&ask.fingerprint).ok()) {
                            Some(permit) => DispatchSensitive::Cleared(permit),
                            None => {
                                drop(g_guard);
                                let t_wait = Instant::now();
                                let res = pending
                                    .confirm(ask.fingerprint, ask.action, ask.detail, ctx.task_step, &mut ctx.gone)
                                    .await;
                                let dt = t_wait.elapsed();
                                timing.admit = timing.admit.saturating_add(dt);
                                timing.human_wait = timing.human_wait.saturating_add(dt);
                                let approved = match res {
                                    Ok(approved) => approved,
                                    Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                                };
                                approved_sensitive = Some(approved);
                                queued_at = Instant::now();
                                continue;
                            }
                        },
                    }
                }
                ictl_tasks::SensitiveGate::CheckNamedElement(pending) => {
                    DispatchSensitive::NamedElement { pending, approved: approved_sensitive.take() }
                }
                ictl_tasks::SensitiveGate::CheckTextInput(pending) => {
                    if self.cfg.skip_keyboard_check {
                        DispatchSensitive::Cleared(pending.allow_clean())
                    } else {
                        let t_obs = Instant::now();
                        let found = Box::pin(self.check_secret_input(g, &req)).await;
                        timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                        match found {
                            None => DispatchSensitive::Cleared(pending.allow_clean()),
                            Some(ask) => {
                                secret_field_active = true;
                                match approved_sensitive.take().and_then(|a| a.verify(&ask.fingerprint).ok()) {
                                    Some(permit) => DispatchSensitive::Cleared(permit),
                                    None => {
                                        drop(g_guard);
                                        let t_wait = Instant::now();
                                        let res = pending
                                            .confirm(
                                                ask.fingerprint,
                                                ask.action,
                                                ask.detail,
                                                ctx.task_step,
                                                &mut ctx.gone,
                                            )
                                            .await;
                                        let dt = t_wait.elapsed();
                                        timing.admit = timing.admit.saturating_add(dt);
                                        timing.human_wait = timing.human_wait.saturating_add(dt);
                                        let approved = match res {
                                            Ok(approved) => approved,
                                            Err(r) => {
                                                return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
                                            }
                                        };
                                        approved_sensitive = Some(approved);
                                        queued_at = Instant::now();
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                ictl_tasks::SensitiveGate::BlockTextInput(guard) => {
                    if self.cfg.skip_keyboard_check {
                        DispatchSensitive::Cleared(guard.allow_clean())
                    } else {
                        let t_obs = Instant::now();
                        let found = Box::pin(self.detect_secret_input_field(g)).await;
                        timing.observe = timing.observe.saturating_add(t_obs.elapsed());
                        match found {
                            None => DispatchSensitive::Cleared(guard.allow_clean()),
                            Some((kind, fg, _)) => {
                                return guard.deny(kind, &fg).with_failure(Delivery::NotSent, FailureStage::Preflight);
                            }
                        }
                    }
                }
                ictl_tasks::SensitiveGate::CheckSecretFill(pending) => {
                    DispatchSensitive::SecretFill { pending, approved: approved_sensitive.take() }
                }
            };
            let view = ctx.expect_view.as_deref();
            // 改变界面的操作做完后缓存的元素树就作废；只有调用方声明「不改变布局」的按名字点击（max_age_ms > 0）保留
            let keeps_cache = matches!(req, Request::TapElement { max_age_ms, ref selector, .. } if max_age_ms > 0 && !selector.has_scope());
            let invalidates = req.is_device_action() && !keeps_cache;
            // WDA 卡死（经 XCTest 的请求接连没有应答）：先重启它，这个请求按 WDA 正在启动处理。工具调用接连不断时巡检抢不到设备，
            // 等不到它来重启
            if g.session.wda.as_ref().is_some_and(|w| w.stalled()) {
                self.restart_stalled_wda(g).await;
            }
            let mut caller_cancelled = false;
            let mut may_continue = |req: &Request| {
                if caller_cancelled {
                    return false;
                }
                // shutdown (SIGTERM/SIGINT): waiting tools stop observing the screen and return what they have, so
                // the request lets go of the device lock and the HID media stream can be dropped promptly
                if self.shutting_down() {
                    return false;
                }
                if ctx.gone.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
                    caller_cancelled = true;
                    ctx.gone = None;
                    return false;
                }
                matches!(self.tasks.still(admission.queue_check(), req), ictl_tasks::Still::Admitted)
                    && crate::mode::recheck_mode_for_admitted(admission.queue_check(), ctx.control_mode, req).is_ok()
            };
            let mut tap_ask: Option<crate::tools::SensitiveAsk> = None;
            let response = if background {
                // an action that comes meanwhile gets the phone at once: the check is read-only, dropping it is safe
                let action = self.give_way.notified();
                tokio::pin!(action);
                action.as_mut().enable();
                if self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    gave_way()
                } else {
                    // dropping it halfway may leave the accessibility session's stream mid-message: the session then
                    // counts as closed and is opened again (`ictl_ax::Session`); a check doesn't restart the phone's
                    // accessibility daemon either, that is for actions to decide
                    let check = BACKGROUND.scope(
                        true,
                        Box::pin(self.dispatch(
                            g,
                            req.clone(),
                            view,
                            ctx.expect_app.as_deref(),
                            ctx.watched,
                            cur_mode,
                            &mut may_continue,
                            admission,
                            privacy_permit,
                            privacy_active,
                            one_shot_privacy_bundle.as_deref(),
                            secret_field_active,
                            dispatch_sensitive,
                            &mut tap_ask,
                            None,
                        )),
                    );
                    tokio::select! {
                        r = check => r.with_device(response_device(g)),
                        () = action => gave_way(),
                    }
                }
            } else {
                let acted = req.is_device_action();
                let saved_before = g.cache.before_action.clone();
                let saved_acted_at = g.cache.acted_at;
                let saved_acted_sent_at = g.cache.acted_sent_at;
                if acted {
                    // 这个操作之前读过的界面就是「操作前」；操作期间读的（按名字点击先读树）也是操作前，操作完都不再算
                    g.cache.before_action = g.cache.seen.take_fresh();
                    g.cache.repeats.start(&req);
                    // 原生控制等界面稳定时，从这之后手机推来的树算起
                    g.cache.acted_at = Some(Instant::now());
                    // what an earlier swipe read is no starting point after this action (a tap right after a swipe would
                    // be found settled on the screen before the tap); a swipe sets it again as it ends
                    g.cache.swiped_tree = None;
                    g.cache.swiped_snap = None;
                    g.cache.screenshot = None;
                    // a tap that succeeds sets it again
                    if !leaves_last_tap(&req) {
                        g.cache.last_tap = None;
                    }
                    // typing keeps the field it types into; a tap by text sets it again
                    if !matches!(req, Request::TypeText { .. } | Request::ReplaceText { .. }) {
                        g.cache.typing_into = None;
                    }
                    // the last read is of another app from here on
                    if matches!(req, Request::LaunchApp { .. } | Request::TerminateApp { .. } | Request::OpenUrl { .. })
                    {
                        g.cache.read = None;
                    }
                    if matches!(
                        req,
                        Request::LaunchApp { .. }
                            | Request::TerminateApp { .. }
                            | Request::OpenUrl { .. }
                            | Request::PressButton { .. }
                    ) {
                        g.cache.sparse_pid = None;
                    }
                }
                // boxed, like the request in `handle`: two of its large state machine on the stack overflowed a test thread
                let gen_before = g.screen_gen;
                let mut tap_timing = matches!(req, Request::TapElement { .. }).then(crate::tools::TapTiming::default);
                let t_exec = Instant::now();
                let r = Box::pin(self.dispatch(
                    g,
                    req.clone(),
                    view,
                    ctx.expect_app.as_deref(),
                    ctx.watched,
                    cur_mode,
                    &mut may_continue,
                    admission,
                    privacy_permit,
                    privacy_active,
                    one_shot_privacy_bundle.as_deref(),
                    secret_field_active,
                    dispatch_sensitive,
                    &mut tap_ask,
                    tap_timing.as_mut(),
                ))
                .await
                .with_device(response_device(g));
                let exec_dur = t_exec.elapsed();
                if let Some(tt) = tap_timing {
                    timing.observe = timing.observe.saturating_add(tt.observe);
                    timing.dispatch = timing.dispatch.saturating_add(tt.dispatch);
                } else if matches!(req, Request::Settle { .. }) {
                    timing.settle = timing.settle.saturating_add(exec_dur);
                } else if is_observe_request(&req) {
                    timing.observe = timing.observe.saturating_add(exec_dur);
                } else {
                    timing.dispatch = timing.dispatch.saturating_add(exec_dur);
                }
                if let Some(ask) = tap_ask {
                    // No tap was sent: restore pre-action markers, drop the device lock, ask the user, and re-verify.
                    // If `dispatch` itself advanced `screen_gen` (e.g. via scroll search or auto-unlock before asking),
                    // anchor the post-approval TOCTOU recheck to that newly observed generation.
                    if ctx.expect_screen_gen.is_some() {
                        ctx.expect_screen_gen = Some(g.screen_gen);
                    }
                    g.cache.before_action = saved_before;
                    g.cache.acted_at = saved_acted_at;
                    g.cache.acted_sent_at = saved_acted_sent_at;
                    g.cache.elements = None;
                    drop(g_guard);
                    let t_wait = Instant::now();
                    let res = match admission.sensitive_gate(
                        &req,
                        self.cfg.guard_sensitive,
                        self.cfg.privacy_policy.enabled,
                        privacy_exempt_caller,
                    ) {
                        ictl_tasks::SensitiveGate::CheckNamedElement(pending) => {
                            pending.confirm(ask.fingerprint, ask.action, ask.detail, ctx.task_step, &mut ctx.gone).await
                        }
                        ictl_tasks::SensitiveGate::CheckSecretFill(pending) => {
                            pending.confirm(ask.fingerprint, ask.action, ask.detail, ctx.task_step, &mut ctx.gone).await
                        }
                        _ => unreachable!("tap_ask is only set for guarded TapElement or FillSecret inside an AI task"),
                    };
                    let dt = t_wait.elapsed();
                    timing.admit = timing.admit.saturating_add(dt);
                    timing.human_wait = timing.human_wait.saturating_add(dt);
                    let approved = match res {
                        Ok(approved) => approved,
                        Err(r) => return r.with_failure(Delivery::NotSent, FailureStage::Preflight),
                    };
                    approved_sensitive = Some(approved);
                    queued_at = Instant::now();
                    continue;
                }
                if acted {
                    g.cache.seen = Default::default();
                    g.cache.screenshot = None;
                    // a tree the action read before sending (a tap by name reads it first) is of the screen before it
                    g.cache.acted_sent_at = Some(Instant::now());
                    self.record_action();
                }
                let did_mutate = acted
                    && r.delivery(&req) != Delivery::NotSent
                    && !matches!(
                        &r,
                        Response::Text { data: Some(crate::protocol::Data::ScrollCollection { scrolls: 0, .. }), .. }
                    );
                if did_mutate && g.screen_gen == gen_before {
                    g.bump_screen_gen();
                }
                if attaches_screen_gen(&req)
                    && !matches!(&r, Response::Text { data: Some(crate::protocol::Data::Busy), .. })
                {
                    r.with_screen_gen(g.screen_gen)
                } else {
                    r
                }
            };
            break (response, g_guard, invalidates, observation);
        };
        let g = &mut *g_guard;
        self.maybe_block_identity(g).await;
        if invalidates {
            g.cache.elements = None;
        }
        if observation.is_some_and(|generation| generation == self.gate.generation())
            && g.conn.device().is_some()
            && !self.usb_route_invalidated(g)
            && observation_completed(&response)
            && let Some(t) = admission.actor()
        {
            t.observed();
        }
        self.publish(g);
        response
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        g: &mut Inner,
        req: Request,
        view: Option<&str>,
        expect_app: Option<&str>,
        watched: bool,
        control_mode: crate::protocol::ControlMode,
        may_continue: &mut dyn FnMut(&Request) -> bool,
        permit: &ictl_tasks::TaskPermit,
        _privacy: ictl_tasks::PrivacyPermit,
        privacy_active: bool,
        one_shot_privacy_bundle: Option<&str>,
        secret_field: bool,
        sensitive: DispatchSensitive<'_>,
        tap_ask: &mut Option<crate::tools::SensitiveAsk>,
        tap_timing: Option<&mut crate::tools::TapTiming>,
    ) -> Response {
        let approved_task = permit.actor().map(Arc::as_ref);
        let pctx = crate::tools::PrivacyCtx { active: privacy_active, approved_task };
        // what the text reports, for clients that act on it (Response::Text.outcome)
        let mut outcome = crate::protocol::Outcome::default();
        // the same facts as data, for programs (Response::Text.data)
        let mut data = None;
        g.dev.unlocked = None;
        let r = match req {
            Request::Status => {
                let (text, status) = self.status(g).await;
                data = Some(crate::protocol::Data::Status(status));
                Ok(text)
            }
            // streams on its own connection (`lib::serve_conn` hands it to `screen::stream`); never queued here
            Request::ScreenStream => {
                Err("screen_stream is a streaming request: open it with open_screen_stream".into())
            }
            Request::MjpegStream => Err("mjpeg_stream is a streaming request: open it with open_mjpeg_stream".into()),
            Request::Screenshot { region, max_age_ms, grid, mark_last_tap } => {
                let r = self
                    .screenshot_with(
                        g,
                        region,
                        Duration::from_millis(max_age_ms),
                        grid,
                        mark_last_tap,
                        privacy_active,
                        approved_task,
                        control_mode,
                    )
                    .await
                    .unwrap_or_else(crate::error::Error::response);
                return with_unlock_note(r, g.dev.unlocked.take());
            }
            Request::ListElements { filter, limit, max_age_ms, keep_locked } => self
                .list_elements(
                    g,
                    &filter,
                    limit,
                    Duration::from_millis(max_age_ms),
                    keep_locked,
                    privacy_active,
                    approved_task,
                    control_mode,
                )
                .await
                .map(|(text, elements)| {
                    data = Some(elements);
                    text
                }),
            Request::ElementAt { x, y } => {
                self.element_at(g, x, y, privacy_active, approved_task, control_mode).await.map(|(text, hit)| {
                    data = Some(hit);
                    text
                })
            }
            Request::QueryElement { ref text, index, max_age_ms, ref selector } => self
                .query_element(
                    g,
                    text,
                    index,
                    Duration::from_millis(max_age_ms),
                    selector,
                    privacy_active,
                    approved_task,
                    control_mode,
                )
                .await
                .map(|(text, hit)| {
                    data = Some(hit);
                    text
                }),
            Request::ScrollCollect(ref scan) => {
                self.scroll_collect(g, scan, pctx, || may_continue(&req)).await.map(|(text, collection)| {
                    data = Some(collection);
                    text
                })
            }
            Request::Tap { x, y, count } => {
                let res = self.tap(g, x, y, count, view, pctx, sensitive.into_cleared()).await;
                if res.is_ok() {
                    g.cache.last_tap = Some((x, y));
                }
                res
            }
            Request::TapSequence { points } => {
                let last = points.last().copied();
                let res = self.tap_sequence(g, &points, pctx, sensitive.into_cleared()).await;
                if res.is_ok() {
                    g.cache.last_tap = last;
                }
                res
            }
            Request::TapElement { ref text, index, max_age_ms, scroll, ref selector, method } => {
                let target = crate::tools::TapTarget {
                    text,
                    index,
                    max_age: Duration::from_millis(max_age_ms),
                    scroll,
                    selector,
                    method,
                    sensitive_guard: sensitive.into_tap_sensitive(),
                    privacy: pctx,
                    env_guard_active: !crate::tools::env_guard::env_guard_exempt(
                        permit,
                        watched,
                        crate::core::in_background(),
                    ),
                };
                match self.tap_element(g, target, &mut || may_continue(&req), tap_timing).await {
                    Ok(crate::tools::TapResult::Done((t, missed))) => {
                        outcome.tapped_nothing = missed;
                        // nothing was tapped: there is no "before the action" to compare the screen with, or the next
                        // settle would say the tap may not have taken effect
                        if missed {
                            g.cache.before_action = None;
                        }
                        Ok(t)
                    }
                    Ok(crate::tools::TapResult::Ask(ask)) => {
                        *tap_ask = Some(ask);
                        Err("pending sensitive confirmation".into())
                    }
                    Err(e) => Err(e),
                }
            }
            Request::LongPress { x, y, seconds } => {
                let res = self.long_press(g, x, y, seconds, view, pctx, sensitive.into_cleared()).await;
                if res.is_ok() {
                    g.cache.last_tap = Some((x, y));
                }
                res
            }
            Request::Swipe { from, to, seconds, hold } => {
                self.swipe(
                    g,
                    crate::tools::Stroke { from, to, seconds, hold },
                    view,
                    watched,
                    pctx,
                    sensitive.into_cleared(),
                )
                .await
            }
            Request::Pinch { x, y, scale, rotation_deg, duration_ms } => {
                self.pinch(g, x, y, scale, rotation_deg, duration_ms, view, pctx, sensitive.into_cleared()).await
            }
            Request::TypeText { text, submit } => {
                self.type_text(g, &text, submit, secret_field, pctx, &mut outcome).await
            }
            Request::ReplaceText { text, submit } => {
                Box::pin(self.replace_text(g, &text, submit, secret_field, pctx, &mut outcome)).await.map(
                    |(message, delivery)| {
                        outcome.delivery = Some(delivery);
                        message
                    },
                )
            }
            Request::FillSecret { handle, submit } => {
                Box::pin(self.fill_secret(
                    g,
                    &handle,
                    submit,
                    pctx,
                    sensitive.into_fill_secret_sensitive(),
                    &mut outcome,
                    tap_ask,
                ))
                .await
            }
            Request::PressButton { button } => {
                self.press_button(g, &button, watched).await.map(|(t, alert, unconfirmed)| {
                    outcome.alert_reported = alert;
                    outcome.app_switch_unconfirmed = unconfirmed;
                    if button.eq_ignore_ascii_case("home") && !alert && !unconfirmed {
                        outcome.foreground_app = Some(ictl_wda::client::SPRINGBOARD.to_owned());
                    }
                    t
                })
            }
            Request::Touch { phase, x, y } => {
                return self
                    .touch(g, phase, x, y, view, pctx, sensitive.into_cleared())
                    .await
                    .map(|()| Response::text_with("", outcome))
                    .unwrap_or_else(|e| e);
            }
            Request::Keys { keys } => self.keys(g, keys).await.map(|()| String::new()),
            Request::ListApps { include_system } => self.list_apps(g, include_system).await.map(|a| {
                let visible: Vec<&ictl_device::AppInfo> = ictl_device::apps::visible_apps(a.as_ref()).collect();
                let (visible, hidden) = if privacy_active {
                    crate::tools::privacy::filter_visible_apps(visible, &self.cfg.privacy_policy, approved_task)
                } else {
                    (visible, 0)
                };
                let apps = visible
                    .iter()
                    .map(|a| crate::protocol::AppData { name: a.name.clone(), bundle_id: a.bundle_id.clone() })
                    .collect();
                data = Some(crate::protocol::Data::Apps { apps });
                visible.iter().map(|a| format!("{}\t{}", a.name, a.bundle_id)).collect::<Vec<_>>().join("\n")
                    + &crate::tools::privacy::hidden_apps_note(hidden)
            }),
            Request::LaunchApp { .. } | Request::OpenUrl { .. } => {
                let res = match req {
                    Request::LaunchApp { app } => self.launch_app(g, &app).await,
                    Request::OpenUrl { url } => self.open_url(g, &url).await,
                    _ => unreachable!(),
                };
                res.map(|(t, flags)| {
                    outcome.alert_reported = flags.alert_reported;
                    outcome.alert_checked = flags.alert_checked;
                    outcome.app_switch_unconfirmed = flags.app_switch_unconfirmed;
                    outcome.foreground_app = flags.foreground_app;
                    t
                })
            }
            Request::TerminateApp { app } => match self.terminate_app(g, &app).await {
                Ok((text, bundle_id)) => {
                    // only a guarded batch needs to know what came to the front, and pays for looking
                    if let Some(expected) = expect_app {
                        outcome.foreground_app = if bundle_id.eq_ignore_ascii_case(expected) {
                            self.foreground_after_quitting(g, &bundle_id).await
                        } else {
                            // it ran in the background: the app checked just before is still in front
                            Some(expected.to_owned())
                        };
                        outcome.app_switch_unconfirmed = outcome.foreground_app.is_none();
                    }
                    Ok(text)
                }
                Err(e) => Err(e),
            },
            // the settle is only an observation after the action: `may_continue` lets it end at once when the daemon
            // is stopping, the task is paused or the caller went away
            Request::Settle { max_ms } => {
                self.settle(g, Duration::from_millis(max_ms), privacy_active, &mut || may_continue(&req)).await
            }
            Request::AlertCheck => self.alert_check(g, privacy_active).await.map(|(text, alert)| {
                data = Some(crate::protocol::Data::Alert { text: alert });
                text
            }),
            Request::ForegroundApp { keep_locked } => {
                self.foreground_app(g, keep_locked, control_mode).await.map(|app| {
                    let text = ictl_l10n::trf!("前台 App:{app}", "Foreground app: {app}");
                    outcome.foreground_app = Some(app);
                    text
                })
            }
            Request::WaitFor { ref text, timeout_ms, ref selector } => {
                self.wait_for(
                    g,
                    text,
                    selector,
                    Duration::from_millis(timeout_ms),
                    false,
                    pctx,
                    control_mode,
                    &mut || may_continue(&req),
                )
                .await
            }
            Request::WaitForDisappearance { ref text, timeout_ms, ref selector } => {
                self.wait_for(
                    g,
                    text,
                    selector,
                    Duration::from_millis(timeout_ms),
                    true,
                    pctx,
                    control_mode,
                    &mut || may_continue(&req),
                )
                .await
            }
            Request::WaitAuth { .. } => unreachable!("handled in Lane::WaitAuth"),
            // answered before the device lock is waited for (`Daemon::unlock_reset_now`)
            Request::UnlockReset | Request::UnlockResetDevice { .. } => unreachable!("unlock_reset_now"),
            Request::ListDevices { links } => {
                if links {
                    data = Some(crate::protocol::Data::Devices { devices: self.listed_devices(g) });
                }
                Ok(self.list_devices_text(g, links))
            }
            Request::WifiList => Ok(self.wifi_list(g)),
            Request::Wifi { udid, on } => self.configure_wifi(g, udid.as_deref(), on).await,
            // its own lane: a switch lets go of the device lock while it waits ([`crate::switch`])
            Request::AppLogs { process, grep, since_secs, limit, errors_only, after_seq } => {
                match self
                    .app_logs(
                        g,
                        &process,
                        &grep,
                        Duration::from_secs(since_secs),
                        limit,
                        errors_only,
                        after_seq,
                        privacy_active,
                        approved_task,
                        one_shot_privacy_bundle,
                    )
                    .await
                {
                    Ok((text, logs_data)) => {
                        data = Some(crate::protocol::Data::AppLogs(Box::new(logs_data)));
                        Ok(text)
                    }
                    Err(e) => Err(e),
                }
            }
            Request::Daemon
            | Request::Resign { .. }
            | Request::InstallApp { .. }
            | Request::Doctor
            | Request::CrashReports { .. }
            | Request::UninstallApp { .. }
            | Request::AfcPull { .. }
            | Request::AfcPush { .. }
            | Request::Annotate(_)
            | Request::AnnotationEvents
            | Request::WebTargets
            | Request::WebEval { .. }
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
            | Request::TaskFinish { .. }
            | Request::SelectDevice { .. }
            | Request::SetupStep { .. }
            | Request::WdaForward { .. }
            | Request::PinCurrent { .. } => unreachable!("other lanes"),
        };
        let r = r.map(|t| Response::text_data(t, outcome, data)).unwrap_or_else(crate::error::Error::response);
        with_unlock_note(r, g.dev.unlocked.take())
    }
}

/// Which path a request takes through [`Daemon::handle`]. Every variant is listed (no `_`), so a new request type
/// doesn't compile until it is given a lane; a lane decides the lock, and every lane but the snapshot and re-signing
/// goes through [`admit`] (cancelled callers, stale actions, the expected device)
pub(super) enum Lane {
    /// `status`'s snapshot: no lock
    Snapshot,
    /// re-signing takes the device lock in short steps
    Resign,
    /// the Web Inspector connection's own lock
    Web,
    /// no device lock; installs queue among themselves
    Install,
    /// `doctor`: this machine's checks without the device lock, the phone's with it
    Doctor,
    /// lockdown services of their own (crash reports, uninstalling), without the device lock
    Apart,
    /// human-in-the-loop authentication wait (`Request::WaitAuth`): off-lock polling with short probes
    WaitAuth,
    /// realtime viewer screen annotations (`Request::Annotate`): brief state check + `< 5 ms` broadcast, zero phone I/O
    Annotate,
    /// the device lock
    Device,
    /// tasks: the streams are served by the connection (`lib::serve_conn`), the rest before any lane
    Task,
    /// changing the device: the selection latch, the device lock in steps ([`crate::switch`])
    Select,
    /// `setup`'s device steps for the device held: the selection latch, then the device lock ([`crate::setup`])
    Setup,
}

pub(super) fn lane(req: &Request) -> Lane {
    match req {
        Request::Daemon => Lane::Snapshot,
        Request::Resign { .. } => Lane::Resign,
        Request::WebTargets | Request::WebEval { .. } => Lane::Web,
        Request::InstallApp { .. } => Lane::Install,
        Request::Doctor => Lane::Doctor,
        Request::CrashReports { .. }
        | Request::UninstallApp { .. }
        | Request::AfcPull { .. }
        | Request::AfcPush { .. } => Lane::Apart,
        Request::WaitAuth { .. } => Lane::WaitAuth,
        Request::Annotate(_) => Lane::Annotate,
        Request::AnnotationEvents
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
        | Request::TaskFinish { .. } => Lane::Task,
        Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::Screenshot { .. }
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::Tap { .. }
        | Request::TapSequence { .. }
        | Request::ScrollCollect(_)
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
        | Request::ListApps { .. }
        | Request::LaunchApp { .. }
        | Request::TerminateApp { .. }
        | Request::OpenUrl { .. }
        | Request::Settle { .. }
        | Request::AlertCheck
        | Request::ForegroundApp { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::UnlockReset
        | Request::UnlockResetDevice { .. }
        | Request::ListDevices { .. }
        | Request::WifiList
        | Request::Wifi { .. }
        | Request::AppLogs { .. } => Lane::Device,
        Request::SelectDevice { .. } => Lane::Select,
        Request::SetupStep { .. } => Lane::Setup,
        Request::PinCurrent { .. } => Lane::Select,
        // a stream, served by the connection (`lib::serve_conn`)
        Request::WdaForward { .. } => Lane::Task,
    }
}

/// These requests reach the endpoint check under Inner before they execute.
pub(crate) fn checks_endpoint(req: &Request) -> bool {
    matches!(lane(req), Lane::Device | Lane::WaitAuth | Lane::Annotate)
        && !matches!(
            req,
            Request::UnlockReset | Request::UnlockResetDevice { .. } | Request::ScreenStream | Request::MjpegStream
        )
}

/// Requests that verify `expect_screen_gen` under `Inner` before executing.
pub(crate) fn checks_screen_gen(req: &Request) -> bool {
    checks_endpoint(req) || matches!(lane(req), Lane::Web | Lane::Install | Lane::Apart)
}

fn check_screen_gen(g: &Inner, expect: Option<u64>) -> Result<(), Response> {
    if let Some(want) = expect
        && g.screen_gen != want
    {
        let cur = g.screen_gen;
        return Err(Response::error(ictl_l10n::trf!(
            "界面已变化（当前 screen_gen={cur}，预期 {want}），操作未发送，请先重新查看屏幕再试",
            "Screen changed (current screen_gen={cur}, expected {want}); action was not sent, inspect the screen again first"
        ))
        .with_stale_screen(cur));
    }
    Ok(())
}

/// Requests whose normal reply carries the daemon's current `screen_gen`.
fn attaches_screen_gen(req: &Request) -> bool {
    req.is_device_action()
        || matches!(
            req,
            Request::Screenshot { .. }
                | Request::ListElements { .. }
                | Request::ElementAt { .. }
                | Request::QueryElement { .. }
                | Request::ScrollCollect(_)
                | Request::Status
                | Request::Settle { .. }
                | Request::WaitFor { .. }
                | Request::WaitForDisappearance { .. }
                | Request::WaitAuth { .. }
                | Request::AlertCheck
                | Request::ForegroundApp { .. }
                | Request::Annotate(_)
        )
}

impl Daemon {
    /// A queued input belongs to the attachment generation on which it arrived.
    pub(crate) fn check_attachment(
        &self,
        req: &Request,
        g: &Inner,
        received_gen: u64,
        endpoint: Option<&str>,
    ) -> Result<(), Response> {
        if let Err(message) = self.check_endpoint(g, endpoint) {
            return Err(Response::error(message).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if matches!(req, Request::Wifi { .. } | Request::SelectDevice { .. }) {
            return Ok(());
        }
        if g.conn.device().is_some_and(Device::identity_failed) {
            return Err(Response::error(crate::wifi::identity_message())
                .with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        let metadata_only = matches!(
            req,
            Request::Daemon
                | Request::Status
                | Request::Doctor
                | Request::WifiList
                | Request::ListDevices { .. }
                | Request::UnlockReset
                | Request::UnlockResetDevice { .. }
        );
        if !metadata_only && let Err(message) = self.route_valid(g) {
            return Err(Response::error(message).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        if (req.is_device_action() && received_gen != self.gate.generation()) || (g.waiting() && !metadata_only) {
            return Err(Response::error(connection_changed()).with_failure(Delivery::NotSent, FailureStage::Preflight));
        }
        Ok(())
    }
}

fn connection_changed() -> &'static str {
    ictl_l10n::tr!("设备连接已变化，请重新查看屏幕", "The connection changed; observe the screen again")
}

/// Says in a request's answer that the phone was unlocked for it first, and how long that took: on the first line,
/// like the other notes about what was done. An action that had to unlock took seconds longer than usual (14-15 s
/// on an iPad through WDA, 8-9 s natively on an iPhone), and nothing in the answer said why
pub(super) fn with_unlock_note(r: Response, unlocked: Option<Duration>) -> Response {
    let Some(took) = unlocked else { return r };
    let note = ictl_l10n::trf!(
        "(手机锁着,先自动解锁了,用时 {:.1} 秒)",
        " (the phone was locked and was unlocked first, which took {:.1} s)",
        took.as_secs_f64()
    );
    let add = |s: String| match s.split_once('\n') {
        Some((first, rest)) => format!("{first}{note}\n{rest}"),
        None => s + &note,
    };
    match r {
        Response::Text { text, outcome, data, device } => Response::Text { text: add(text), outcome, data, device },
        Response::Image { jpeg_base64, caption, geometry, device, screen_gen } => {
            Response::Image { jpeg_base64, caption: add(caption), geometry, device, screen_gen }
        }
        Response::Error { message, retry_as_gesture, failure } => {
            Response::Error { message: add(message), retry_as_gesture, failure }
        }
    }
}

pub(crate) fn response_device_pub(g: &Inner) -> Option<crate::protocol::ResponseDevice> {
    response_device(g)
}

fn response_device(g: &Inner) -> Option<crate::protocol::ResponseDevice> {
    let dev = g.conn.device()?;
    let name = g.conn.info.as_ref().map(|i| i.name.clone()).unwrap_or_default();
    Some(crate::protocol::ResponseDevice { udid: dev.udid.clone(), name })
}

fn cancelled() -> Response {
    Response::error(ictl_l10n::tr!(
        "调用方已取消,请求没有执行",
        "The caller cancelled; the request was not carried out"
    ))
}

/// Crate-visible wrapper over [`acquire`] for `Lane::WaitAuth` short lock probes.
pub(crate) async fn acquire_inner<'a>(
    lock: &'a Mutex<Inner>,
    gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<tokio::sync::MutexGuard<'a, Inner>, Response> {
    acquire(lock, gone).await
}

/// Takes `lock`, unless the caller goes away first (see [`CallCtx::gone`])
async fn acquire<'a, T>(
    lock: &'a Mutex<T>,
    gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<tokio::sync::MutexGuard<'a, T>, Response> {
    match gone {
        Some(gone) => tokio::select! {
            biased;
            g = lock.lock() => Ok(g),
            Ok(()) = &mut *gone => Err(cancelled()),
        },
        None => Ok(lock.lock().await),
    }
}

/// How long after an action a background check waits. The alert check takes WDA about 0.8 s on the home screen
/// (it snapshots SpringBoard; not waiting for idle doesn't help) and WDA does one thing at a time, so a tap or a Home
/// press right after it waited that long; the status check is about 0.2 s
fn quiet_before(req: &Request) -> Duration {
    match req {
        Request::AlertCheck | Request::ListElements { .. } => Duration::from_secs(4),
        _ => Duration::from_secs(1),
    }
}

/// A background check that didn't run, or stopped: an action wanted the phone ([`ictl_protocol::Data::Busy`])
fn gave_way() -> Response {
    Response::text_data(
        ictl_l10n::tr!(
            "手机正在执行操作，这次没查，稍后再查",
            "The phone is busy with an action; not checked this time"
        ),
        crate::protocol::Outcome::default(),
        Some(crate::protocol::Data::Busy),
    )
}

/// Whether a response to an observation request shows the screen was actually read: a check that gave way to an
/// action (`Data::Busy`) or failed read nothing, so the agent still has to look before it acts
pub(super) fn observation_completed(response: &Response) -> bool {
    !matches!(response, Response::Error { .. } | Response::Text { data: Some(crate::protocol::Data::Busy), .. })
}

/// Two-branch post-gate witness separating regular requests ([`ictl_tasks::TaskPermit`]) from unconfirmed AI-task
/// `Request::WebEval` ([`ictl_tasks::PendingPageEvalGate`]), ensuring `Check::Page` can never mint a regular
/// `TaskPermit` or enter any non-Web lane (`A6-a` + `D31`).
enum VerifiedAdmission {
    Permit(ictl_tasks::TaskPermit),
    PageEval(ictl_tasks::PendingPageEvalGate),
}

impl VerifiedAdmission {
    fn actor(&self) -> Option<&Arc<ictl_tasks::Task>> {
        match self {
            Self::Permit(p) => p.actor(),
            Self::PageEval(g) => Some(g.actor()),
        }
    }

    fn queue_check(&self) -> ictl_tasks::TaskQueueCheck<'_> {
        match self {
            Self::Permit(p) => p.queue_check(),
            Self::PageEval(g) => g.queue_check(),
        }
    }
}

/// Sensitive-button clearance carried into [`Daemon::dispatch`] (`A6-a`): every coordinate gesture consumes a sealed
/// [`ictl_tasks::SensitivePermit`] by value; `TapElement` carries [`ictl_tasks::PendingSensitive`] and must mint its
/// [`ictl_tasks::SensitivePermit`] right before calling `tap_at_with_rotation`.
enum DispatchSensitive<'a> {
    Cleared(ictl_tasks::SensitivePermit),
    NamedElement {
        pending: ictl_tasks::PendingSensitive<'a>,
        approved: Option<ictl_tasks::ApprovedSensitive<crate::tools::SensitiveFingerprint>>,
    },
    SecretFill {
        pending: ictl_tasks::PendingSecretFill<'a>,
        approved: Option<ictl_tasks::ApprovedSensitive<crate::tools::SensitiveFingerprint>>,
    },
}

impl<'a> DispatchSensitive<'a> {
    fn into_cleared(self) -> ictl_tasks::SensitivePermit {
        match self {
            Self::Cleared(permit) => permit,
            Self::NamedElement { .. } => unreachable!("CheckNamedElement is only emitted for Request::TapElement"),
            Self::SecretFill { .. } => unreachable!("CheckSecretFill is only emitted for Request::FillSecret"),
        }
    }

    fn into_tap_sensitive(self) -> crate::tools::TapSensitive<'a> {
        match self {
            Self::Cleared(permit) => crate::tools::TapSensitive::Exempt(permit),
            Self::NamedElement { pending, approved } => crate::tools::TapSensitive::Check { pending, approved },
            Self::SecretFill { .. } => unreachable!("CheckSecretFill is only emitted for Request::FillSecret"),
        }
    }

    fn into_fill_secret_sensitive(self) -> crate::tools::FillSecretSensitive<'a> {
        match self {
            Self::Cleared(permit) => crate::tools::FillSecretSensitive::Exempt(permit),
            Self::SecretFill { pending, approved } => {
                crate::tools::FillSecretSensitive::Check { _pending: pending, approved }
            }
            Self::NamedElement { .. } => unreachable!("CheckNamedElement is only emitted for Request::TapElement"),
        }
    }
}

/// Non-blocking result of [`Daemon::preflight_task_check`].
pub(crate) enum TaskCheck {
    /// Caller is still alive and the task still admits this request; proceed without dropping locks.
    Admitted,
    /// Caller cancelled or the task refused this request; return immediately with `Delivery::NotSent`.
    Refused(Response),
    /// A pending steering note was consumed elsewhere; release locks and loop to re-check.
    Retry,
    /// Task is paused/takeover/waiting; release locks/passes, await [`ictl_tasks::Task::wait_running`], then loop.
    Wait(Arc<ictl_tasks::Task>),
}

tokio::task_local! {
    /// A background check is being dispatched ([`ictl_protocol::BACKGROUND`]): it may be dropped halfway for an action
    /// and has no business with side effects such as restarting the phone's accessibility daemon
    static BACKGROUND: bool;
}

/// Whether the request being dispatched is a background check ([`BACKGROUND`])
pub(crate) fn in_background() -> bool {
    BACKGROUND.try_with(|b| *b).unwrap_or(false)
}

/// An action waiting for the device lock, counted in [`Daemon::waiting`] until it has it
pub(super) struct Waiting<'a>(&'a Daemon);

impl<'a> Waiting<'a> {
    pub(super) fn new(d: &'a Daemon) -> Self {
        d.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        d.give_way.notify_waiters();
        Self(d)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Checks done once a request got its lock: the caller's expected device ([`CallCtx::expect_udid`]) and, for actions,
/// how long it queued ([`STALE`])
pub(crate) fn admit(
    req: &Request,
    queued_at: Instant,
    ctx: &CallCtx,
    controlled: Option<&str>,
) -> Result<(), Response> {
    if let Some(want) = &ctx.expect_udid
        && !controlled.is_some_and(|u| u.eq_ignore_ascii_case(want))
    {
        return Err(Response::error(ictl_l10n::trf!(
            "正在控制的设备变了(原来是 {want},现在{}),没有执行;先用 iphone_list_devices 确认",
            "The controlled device changed (it was {want}, now {}); not carried out. Check with iphone_list_devices first",
            controlled.map_or(ictl_l10n::tr!("没有设备", "there is no device").into(), |u| ictl_l10n::trf!(
                "是 {u}",
                "it is {u}"
            ))
        )));
    }
    if req.is_device_action() && !matches!(req, Request::Wifi { on: false, .. }) && queued_at.elapsed() > STALE {
        return Err(Response::error(ictl_l10n::trf!(
            "守护进程正忙,这个操作排队超过 {} 秒,已放弃执行(以免落到已经变化的屏幕上);先截图看看再重试",
            "The daemon is busy and this action waited in the queue for more than {} seconds, so it was dropped (it could have landed on a changed screen); take a screenshot and try again",
            STALE.as_secs()
        )));
    }
    Ok(())
}

/// 参数检查（与设备无关，不必拿锁）
pub(super) fn check_request(req: &Request) -> Result<(), String> {
    req.check_required_text()?;
    match req {
        Request::ScrollCollect(scan)
            if !(1..=crate::protocol::MAX_SEARCH_SCROLLS).contains(&scan.max_scrolls)
                || !(1..=crate::protocol::MAX_SCROLL_ROWS).contains(&scan.limit) =>
        {
            return Err(ictl_l10n::tr!("超出滚动或行数上限", "scroll or row limit is out of range").into());
        }
        Request::TapElement { scroll: Some(s), .. } if !(1..=crate::protocol::MAX_SEARCH_SCROLLS).contains(&s.max) => {
            return Err(ictl_l10n::trf!(
                "scroll 最多滑 1 到 {} 次",
                "scroll can swipe 1 to {} times",
                crate::protocol::MAX_SEARCH_SCROLLS
            ));
        }
        Request::ScrollCollect(scan) if scan.x.is_some_and(|x| !x.is_finite() || x < 0.0) => {
            return Err(ictl_l10n::tr!("x 不能是负数", "x can't be negative").into());
        }
        Request::WebEval { expression, timeout_ms, .. }
            if expression.trim().is_empty() || *timeout_ms > MAX_WEB_EVAL_MS =>
        {
            return Err(ictl_l10n::trf!(
                "expression 不能为空,timeout 最多 {} 秒",
                "expression can't be empty, and timeout can be at most {} seconds",
                MAX_WEB_EVAL_MS / 1000
            ));
        }
        Request::Settle { max_ms } if *max_ms > MAX_WAIT_MS => {
            return Err(ictl_l10n::trf!("max_ms 不能超过 {MAX_WAIT_MS}", "max_ms can't exceed {MAX_WAIT_MS}"));
        }
        Request::WaitFor { timeout_ms, .. } | Request::WaitForDisappearance { timeout_ms, .. }
            if *timeout_ms > MAX_WAIT_MS =>
        {
            return Err(ictl_l10n::trf!(
                "timeout 不能超过 {} 秒",
                "timeout can't exceed {} seconds",
                MAX_WAIT_MS / 1000
            ));
        }
        Request::WaitAuth { timeout_ms, .. }
            if !(crate::protocol::MIN_WAIT_AUTH_TIMEOUT_MS..=crate::protocol::MAX_WAIT_AUTH_TIMEOUT_MS)
                .contains(timeout_ms) =>
        {
            return Err(ictl_l10n::trf!(
                "timeout 要在 {} 到 {} 秒之间",
                "timeout must be between {} and {} seconds",
                crate::protocol::MIN_WAIT_AUTH_TIMEOUT_MS / 1000,
                crate::protocol::MAX_WAIT_AUTH_TIMEOUT_MS / 1000
            ));
        }
        Request::Touch { x, y, .. }
        | Request::Tap { x, y, .. }
        | Request::LongPress { x, y, .. }
        | Request::ElementAt { x, y }
            if !x.is_finite() || !y.is_finite() =>
        {
            return Err(ictl_l10n::tr!("x、y 要是有效的数", "x and y must be valid numbers").into());
        }
        Request::Swipe { from, to, .. } if ![from.0, from.1, to.0, to.1].iter().all(|v| v.is_finite()) => {
            return Err(
                ictl_l10n::tr!("起点、终点要是有效的数", "the start and end points must be valid numbers").into()
            );
        }
        Request::Pinch { x, y, scale, rotation_deg, duration_ms } => {
            ictl_protocol::validate_pinch_params(*x, *y, *scale, *rotation_deg, *duration_ms)
                .map_err(|e| e.to_string())?;
        }
        Request::AfcPull { remote_path, local_rel_path } => {
            ictl_device::afc::normalize_remote_path(remote_path).map_err(|e| e.to_string())?;
            if let Some(rel) = local_rel_path {
                crate::afc::normalize_local_rel_path(rel)?;
            }
        }
        Request::AfcPush { local_rel_path, remote_path } => {
            crate::afc::normalize_local_rel_path(local_rel_path)?;
            ictl_device::afc::validate_push_remote_path(remote_path).map_err(|e| e.to_string())?;
        }
        // checked before the device lock is taken and the element cache dropped: a request that can't run doesn't
        // cost the next one its cached tree
        Request::Tap { count, .. } if !(1..=crate::protocol::MAX_TAP_COUNT).contains(count) => {
            return Err(ictl_l10n::trf!(
                "count 要是 1 到 {} 的整数",
                "count must be a whole number from 1 to {}",
                crate::protocol::MAX_TAP_COUNT
            ));
        }
        Request::TapSequence { points }
            if points.is_empty()
                || points.len() > crate::protocol::MAX_SEQUENCE_POINTS
                || !points.iter().all(|(x, y)| x.is_finite() && y.is_finite()) =>
        {
            return Err(ictl_l10n::trf!(
                "一个手势要点 1 到 {} 个点，坐标要是有效的数",
                "a gesture takes 1 to {} points, with valid numbers",
                crate::protocol::MAX_SEQUENCE_POINTS
            ));
        }
        Request::Keys { keys } if !(1..=crate::protocol::MAX_KEYS).contains(&keys.len()) => {
            return Err(ictl_l10n::trf!(
                "一次要发 1 到 {} 个按键",
                "keys takes 1 to {} key presses",
                crate::protocol::MAX_KEYS
            ));
        }
        Request::Keys { keys } if !keys.iter().all(crate::protocol::KeyChord::is_valid) => {
            return Err(ictl_l10n::tr!(
                "key 要是 HID 键盘用途码 4 到 231，modifiers 要是 224 到 231，不能重复，也不能和 key 相同",
                "key must be a HID keyboard usage from 4 to 231, and modifiers from 224 to 231, each once and not the key itself"
            )
            .into());
        }
        Request::PressButton { button } if ictl_device::hid::Button::parse(button).is_none() => {
            return Err(ictl_l10n::tr!(
                "button 只能是 home / volume_up / volume_down / lock",
                "button must be home / volume_up / volume_down / lock"
            )
            .into());
        }
        Request::AppLogs { since_secs, limit, .. } if *since_secs > 3600 || *limit == 0 || *limit > 1000 => {
            return Err(ictl_l10n::tr!(
                "since 最多 3600 秒,limit 要在 1 到 1000 之间",
                "since can be at most 3600 seconds, and limit must be between 1 and 1000"
            )
            .into());
        }
        Request::OpenUrl { url } => {
            if let ictl_tasks::UrlSchemeClass::Blocked { scheme, malformed } = ictl_tasks::classify_url_scheme(url) {
                return Err(ictl_tasks::blocked_url_message(&scheme, malformed));
            }
        }
        _ => {}
    }
    let seconds = match req {
        Request::LongPress { seconds, .. } => *seconds,
        Request::Swipe { seconds, hold, .. } => {
            if !hold.is_finite() || *hold < 0.0 {
                return Err(ictl_l10n::trf!("hold 要是不小于 0 的秒数", "hold must be a number of seconds, 0 or more"));
            }
            // 按住加移动一共多久：HID 两段都要逐个发采样。seconds 自己的范围下面照常查，负数不能靠 hold 凑过去
            if seconds.is_finite() && *seconds >= 0.0 && seconds + hold > MAX_GESTURE_SECONDS {
                return Err(ictl_l10n::trf!(
                    "seconds 加 hold 不能超过 {MAX_GESTURE_SECONDS} 秒",
                    "seconds plus hold must be at most {MAX_GESTURE_SECONDS} s"
                ));
            }
            *seconds
        }
        _ => return Ok(()),
    };
    if !seconds.is_finite() || !(0.0..=MAX_GESTURE_SECONDS).contains(&seconds) {
        return Err(ictl_l10n::trf!(
            "seconds 要在 0 到 {MAX_GESTURE_SECONDS} 之间",
            "seconds must be between 0 and {MAX_GESTURE_SECONDS}"
        ));
    }
    Ok(())
}
