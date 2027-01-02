//! AX screen reading, rendering, self-healing, settle/scroll/wait observation, and status.

use super::super::*;

/// Minimum frontmost-app poll wait for a screen read (the first one of a session comes in about a second);
/// expanded by [`Daemon::ax_wait`] whenever `IPHONE_CONTROL_AX_TIMEOUT_MS` is configured larger.
const AX_WAIT: Duration = Duration::from_secs(5);
/// 无障碍服务不应答时，同一台设备这么久内最多重启一次 axauditd：重启了还不行就照常报错，不反复结束它
pub(crate) const AX_RESTART_EVERY: Duration = Duration::from_secs(60);
/// After an action, the screen is first read this long after it started: an app reacts to a tap within about
/// 0.1 s, a page slides in within about 0.35 s (the second read, which confirms, comes about 0.2 s later)
const REACT: Duration = Duration::from_millis(300);
/// Shorter reaction pause before entering visual settle on an app already confirmed sparse (game/map): a tap
/// starts animating within ~0.1 s, and visual settle itself observes frames >= 150 ms apart.
const SPARSE_REACT: Duration = Duration::from_millis(100);

/// How often a wait for text to disappear asks lockdown whether the phone is locked (a new connection each time)
const LOCK_ASK_EVERY: Duration = Duration::from_secs(1);

/// How long a recorded rotation is taken as still right when SpringBoard's frames are turned
const ROTATION_FRESH: Duration = Duration::from_secs(1);

/// Error split for [`Daemon::with_ax_retry`] so callers keep distinct tunnel vs AX error messages
#[derive(Debug)]
pub(in crate::tools) enum AxRetryErr {
    NotConnected,
    Tunnel(ictl_device::DeviceError),
    Op(ictl_device::DeviceError),
}

impl AxRetryErr {
    /// Returns the typed stuck kind and diagnostic reason when `remoteAXService` itself appears stuck (the only
    /// failures that may restart `axauditd`), or `None` for tunnel timeouts, tunnel open errors, disconnect, and
    /// protocol/I/O failures.
    pub(super) fn ax_stuck(&self) -> Option<(ictl_device::AxStuckKind, String)> {
        match self {
            Self::Op(e) => e.ax_stuck().map(|(kind, why)| (kind, why.to_string())),
            _ => None,
        }
    }

    pub(super) fn into_read_error(self) -> crate::error::Error {
        match self {
            Self::NotConnected => ictl_l10n::tr!("手机未连接", "Phone not connected").into(),
            Self::Tunnel(e) => {
                ictl_l10n::trf!("读界面失败（建隧道）：{e}", "Reading the screen failed (tunnel): {e}").into()
            }
            Self::Op(e) => ictl_l10n::trf!("读界面失败：{e}", "Reading the screen failed: {e}").into(),
        }
    }
}

pub(super) trait AxRetryOps<Out> {
    fn attempt(
        &mut self,
        confirming: bool,
    ) -> impl std::future::Future<Output = std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>;
    fn record_ax_success(&mut self);
    fn drop_tunnel(&mut self) -> impl std::future::Future<Output = ()>;
    /// Whether a request-level `AxUnanswered` timeout should be confirmed with one fresh-session retry before killing
    /// `axauditd` (disabled for background polls that don't restart `axauditd` anyway).
    fn may_confirm_unanswered(&self) -> bool {
        true
    }
    fn restart_stuck_ax(
        &mut self,
        kind: ictl_device::AxStuckKind,
        why: &str,
    ) -> impl std::future::Future<Output = bool>;
}

/// Core retry state machine shared by [`Daemon::with_ax_retry`] and unit tests:
/// - Successful calls invoke [`AxRetryOps::record_ax_success`] so [`crate::core::AxRestartCooldown`] knows `axauditd`
///   answered since the previous restart.
/// - Dead tunnels (`DeviceError::is_tunnel_closed`) and tunnel/write timeouts (`super::tunnel_needs_rebuild`) drop and
///   rebuild the tunnel once without restarting `axauditd`.
/// - Live request timeouts (`AxStuckKind::Unanswered`) retry once on a fresh AX session before restarting `axauditd`
///   so a busy foreground app's main thread stalling for a few seconds does not kill a healthy `axauditd` (#416).
/// - Confirmed unanswered timeouts, full handshake timeouts (`AxStuckKind::HandshakeUnanswered`), and empty-tree
///   errors (`AxStuckKind::EmptyTree`) restart `axauditd` once when `restart_stuck` is true, passing the typed
///   [`ictl_device::AxStuckKind`] for cooldown policy.
/// - All other errors (including single-stream peer resets) return immediately without dropping the tunnel or
///   restarting `axauditd`.
#[cfg(test)]
pub(super) async fn run_ax_retry<Out, Ops: AxRetryOps<Out>>(
    restart_stuck: bool,
    ops: Ops,
) -> std::result::Result<Out, AxRetryErr> {
    run_ax_retry_with(restart_stuck, true, ops).await
}

/// Like `run_ax_retry`, controlling whether [`ictl_device::DeviceError::Timeout`] triggers a CoreDevice tunnel
/// teardown/rebuild (`rebuild_on_timeout`). Tight single-shot probes (such as blind paste prompt polling with a
/// sub-`PORT_WAIT` budget) pass `false` so a short timeout never tears down a healthy tunnel, while genuine
/// `TunnelClosed` errors still rebuild once.
pub(super) async fn run_ax_retry_with<Out, Ops: AxRetryOps<Out>>(
    restart_stuck: bool,
    rebuild_on_timeout: bool,
    mut ops: Ops,
) -> std::result::Result<Out, AxRetryErr> {
    let (mut restarted, mut rebuilt, mut confirmed_unanswered) = (false, false, false);
    let mut confirming_next = false;
    loop {
        let confirming = std::mem::take(&mut confirming_next);
        let r = match ops.attempt(confirming).await {
            Ok(r) => r,
            Err(e) => return Err(AxRetryErr::Tunnel(e)),
        };
        if super::tunnel_needs_rebuild(&r, rebuild_on_timeout) {
            ops.drop_tunnel().await;
            if !std::mem::replace(&mut rebuilt, true) {
                // the action goes on and succeeds, only later: without this line nothing says why it took long
                if let Err(e) = &r {
                    tracing::info!(
                        "{}",
                        ictl_l10n::log_trf!(
                            "隧道已断开或没有应答，重建后再试一次：{e}",
                            "The tunnel closed or didn't answer, rebuilding it and trying once more: {e}"
                        )
                    );
                }
                continue;
            }
        }
        if let Err(e) = &r
            && let Some((kind, why)) = e.ax_stuck()
            && restart_stuck
            && !restarted
        {
            if kind.confirm_before_restart() && !confirmed_unanswered && ops.may_confirm_unanswered() {
                confirmed_unanswered = true;
                confirming_next = true;
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "无障碍服务请求超时（{why}），重连后再试一次（暂不重启 axauditd）",
                        "Accessibility request timed out ({why}), reconnecting and trying once more before restarting axauditd"
                    )
                );
                continue;
            }
            if ops.restart_stuck_ax(kind, &why.to_string()).await {
                restarted = true;
                continue;
            }
        }
        return match r {
            Ok(out) => {
                ops.record_ax_success();
                Ok(out)
            }
            Err(e) => Err(AxRetryErr::Op(e)),
        };
    }
}

pub(super) fn ax_restart_log_message(why: &str) -> String {
    ictl_l10n::log_trf!(
        "无障碍服务没有应答（{why}），已重启手机上的 axauditd",
        "The accessibility service didn't answer ({why}), restarted axauditd on the phone"
    )
}

trait AxCall {
    type Out;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't;
}

struct DaemonAxRetryOps<'a, C> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    device: ictl_device::Device,
    call: C,
}

impl<C: AxCall> AxRetryOps<C::Out> for DaemonAxRetryOps<'_, C> {
    async fn attempt(
        &mut self,
        confirming: bool,
    ) -> std::result::Result<ictl_device::Result<C::Out>, ictl_device::DeviceError> {
        let t = self.daemon.ensure_tunnel(self.g, &self.device).await?;
        let connect_wait = confirming.then(|| t.ax_request_timeout());
        let r = self.call.run(t, connect_wait).await;
        if r.is_err() {
            t.close_ax().await;
        }
        self.g.session.ax_used = Some(Instant::now());
        Ok(r)
    }

    fn record_ax_success(&mut self) {
        self.g.dev.ax_restart.record_success();
    }

    async fn drop_tunnel(&mut self) {
        self.daemon.drop_tunnel(self.g).await;
    }

    fn may_confirm_unanswered(&self) -> bool {
        !crate::core::in_background()
    }

    async fn restart_stuck_ax(&mut self, kind: ictl_device::AxStuckKind, why: &str) -> bool {
        Box::pin(self.daemon.restart_stuck_ax(self.g, &self.device, kind, why)).await
    }
}

struct AxScreenCall {
    wait: Duration,
    overlays: bool,
}

impl AxCall for AxScreenCall {
    type Out = ictl_device::ax::AxScreen;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        let (wait, overlays) = (self.wait, self.overlays);
        async move {
            match connect_wait {
                Some(cw) => t.ax_screen_with_connect(wait, overlays, cw).await,
                None => t.ax_screen(wait, overlays).await,
            }
        }
    }
}

struct AxAlertCall(Duration);

impl AxCall for AxAlertCall {
    type Out = ictl_device::ax::AxScreen;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        let wait = self.0;
        async move {
            match connect_wait {
                Some(cw) => t.ax_system_alert_with_connect(wait, cw).await,
                None => t.ax_system_alert(wait).await,
            }
        }
    }
}

struct AxAlertBoundedCall(Duration);

impl AxCall for AxAlertBoundedCall {
    type Out = ictl_device::ax::AxScreen;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        _connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        let budget = self.0;
        async move { t.ax_system_alert_bounded(budget).await }
    }
}

struct AxFrontmostPidCall(Duration);

impl AxCall for AxFrontmostPidCall {
    type Out = i64;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        let wait = self.0;
        async move {
            match connect_wait {
                Some(cw) => t.ax_frontmost_pid_with_connect(wait, cw).await,
                None => t.ax_frontmost_pid(wait).await,
            }
        }
    }
}

struct AxElementAtCall {
    x: f64,
    y: f64,
    wait: Duration,
}

impl AxCall for AxElementAtCall {
    type Out = Option<ictl_ax::Element>;
    fn run<'t>(
        &mut self,
        t: &'t mut Tunnel,
        connect_wait: Option<Duration>,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        let (x, y, wait) = (self.x, self.y, self.wait);
        async move {
            match connect_wait {
                Some(cw) => t.ax_hit_element_with_connect(x, y, wait, cw).await,
                None => t.ax_hit_element(x, y, wait).await,
            }
        }
    }
}

/// How [`Daemon::ax_render_with_rotation`] obtains SpringBoard's rotation when turning SpringBoard elements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpringBoardRotation {
    /// Measure (or use the short cache) via [`Daemon::springboard_rotation`]
    Measure,
    /// Reuse a live rotation already measured for this read (avoids a second lockdown query and keeps the rendered
    /// tree and [`super::unlock::RotationPin`] in lockstep)
    Measured(Option<Rotation>),
}

impl Daemon {
    /// Frontmost-app poll wait for native AX reads: at least [`AX_WAIT`] (5 s), and at least
    /// `ax_request_timeout + 1 s` so raising `IPHONE_CONTROL_AX_TIMEOUT_MS` is not clamped here.
    pub(crate) fn ax_wait(&self) -> Duration {
        AX_WAIT.max(self.cfg.ax_request_timeout + Duration::from_secs(1))
    }

    /// Runs one remoteAXService call on the device tunnel with unified recovery: closes the AX session on any
    /// error, drops and rebuilds the tunnel once on a tunnel-level timeout, retries once on a fresh AX session before
    /// killing `axauditd` on a live request timeout (`AxStuckKind::Unanswered`), and restarts `axauditd` once (when
    /// `restart_stuck` is true) on persistent [`ictl_device::DeviceError::AxUnanswered`] or [`ictl_device::DeviceError::AxEmpty`].
    async fn with_ax_retry<C: AxCall>(
        &self,
        g: &mut Inner,
        restart_stuck: bool,
        call: C,
    ) -> std::result::Result<C::Out, AxRetryErr> {
        self.with_ax_retry_opts(g, restart_stuck, true, call).await
    }

    async fn with_ax_retry_opts<C: AxCall>(
        &self,
        g: &mut Inner,
        restart_stuck: bool,
        rebuild_on_timeout: bool,
        call: C,
    ) -> std::result::Result<C::Out, AxRetryErr> {
        let Some(device) = g.conn.device().cloned() else {
            return Err(AxRetryErr::NotConnected);
        };
        run_ax_retry_with(restart_stuck, rebuild_on_timeout, DaemonAxRetryOps { daemon: self, g, device, call }).await
    }

    /// Performs a native accessibility press (`AXPTranslatorRequest` `requestType = 7`, `actionType = 5`) on `object`.
    ///
    /// D31 compile-time witness: consumes [`ictl_tasks::SensitivePermit`] by value so `method="ax"` can never bypass
    /// high-risk button confirmations. Never retries after sending (prevents double-pressing on timeout); maps
    /// [`DeviceError::AxActionFailed`] to `Delivery::NotSent` without closing the healthy `remoteAXService` session.
    pub(in crate::tools) async fn native_ax_press(
        &self,
        g: &mut Inner,
        object: ictl_ax::ObjectRef,
        _permit: ictl_tasks::SensitivePermit,
    ) -> crate::error::Result<()> {
        #[cfg(test)]
        let test_hook = self.test_ax_press.lock().unwrap_or_else(|p| p.into_inner()).clone();
        #[cfg(test)]
        let res = if let Some(hook) = test_hook {
            hook(object)
        } else {
            let Some(device) = g.conn.device().cloned() else {
                return Err(Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::tr!("手机未连接", "Phone not connected"),
                ));
            };
            let wait = self.ax_wait();
            let t = self.ensure_tunnel(g, &device).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("无障碍点击失败（建隧道）：{e}", "Accessibility press failed (tunnel): {e}"),
                )
            })?;
            let r = t.ax_press(object, wait).await;
            if let Err(e) = &r
                && !matches!(e, DeviceError::AxActionFailed { .. })
            {
                t.close_ax().await;
            }
            g.session.ax_used = Some(Instant::now());
            r
        };
        #[cfg(not(test))]
        let res = {
            let Some(device) = g.conn.device().cloned() else {
                return Err(Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::tr!("手机未连接", "Phone not connected"),
                ));
            };
            let wait = self.ax_wait();
            let t = self.ensure_tunnel(g, &device).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("无障碍点击失败（建隧道）：{e}", "Accessibility press failed (tunnel): {e}"),
                )
            })?;
            let r = t.ax_press(object, wait).await;
            if let Err(e) = &r
                && !matches!(e, DeviceError::AxActionFailed { .. })
            {
                t.close_ax().await;
            }
            g.session.ax_used = Some(Instant::now());
            r
        };
        match res {
            Ok(()) => {
                g.dev.ax_restart.record_success();
                Ok(())
            }
            Err(e @ DeviceError::AxActionFailed { .. }) => {
                Err(Error::action(Delivery::NotSent, FailureStage::Send, e.to_string()))
            }
            Err(e) if matches!(e.ax_stuck(), Some((ictl_device::AxStuckKind::HandshakeUnanswered, _))) => {
                Err(Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!(
                        "无障碍点击失败（连接握手超时）：{e}",
                        "Accessibility press failed (handshake timeout): {e}"
                    ),
                ))
            }
            Err(e) => Err(Error::action(
                Delivery::Unknown,
                FailureStage::Send,
                ictl_l10n::trf!("无障碍点击失败：{e}", "Accessibility press failed: {e}"),
            )),
        }
    }

    /// One read of the screen through remoteAXService, as an element tree like WDA's `/source`: the frontmost app's
    /// tree as it is now and SpringBoard's elements over the app. Returns the tree, the screen (as turned now) and the
    /// frontmost app's process
    pub(crate) async fn ax_read(
        &self,
        g: &mut Inner,
        wait: Duration,
    ) -> crate::error::Result<(elements::Source, ScreenSize, i64)> {
        self.ax_read_with(g, wait, true).await
    }

    /// [`Self::ax_read`], SpringBoard's elements over the app left out unless `overlays` (they don't tell whether a
    /// list has stopped, and reading them takes as long again)
    async fn ax_read_with(
        &self,
        g: &mut Inner,
        wait: Duration,
        overlays: bool,
    ) -> crate::error::Result<(elements::Source, ScreenSize, i64)> {
        let s = self.ax_snapshot(g, wait, overlays).await?;
        self.ax_render(g, &s).await
    }

    /// One read of the screen as the phone gives it ([`Self::ax_read_with`] before it becomes a tree)
    pub(in crate::tools) async fn ax_snapshot(
        &self,
        g: &mut Inner,
        wait: Duration,
        overlays: bool,
    ) -> crate::error::Result<ictl_device::ax::AxScreen> {
        self.ax_snapshot_with(g, wait, overlays, true).await
    }

    /// Typed variant of [`Self::ax_snapshot_with`] preserving [`AxRetryErr`] so paste polling can distinguish
    /// `AxUnanswered` from tunnel timeouts and protocol errors without matching formatted strings.
    pub(super) async fn ax_snapshot_typed(
        &self,
        g: &mut Inner,
        wait: Duration,
        overlays: bool,
        restart_stuck: bool,
    ) -> std::result::Result<ictl_device::ax::AxScreen, AxRetryErr> {
        self.with_ax_retry(g, restart_stuck, AxScreenCall { wait, overlays }).await
    }

    /// Typed frontmost-PID lookup through [`Self::with_ax_retry`] so tunnel timeouts drop/rebuild the tunnel without
    /// restarting `axauditd` and callers can inspect the exact error variant.
    pub(super) async fn ax_frontmost_pid_typed(
        &self,
        g: &mut Inner,
        wait: Duration,
        restart_stuck: bool,
    ) -> std::result::Result<i64, AxRetryErr> {
        self.with_ax_retry(g, restart_stuck, AxFrontmostPidCall(wait)).await
    }

    /// [`Self::ax_snapshot`]; `restart_stuck`: an unanswered read may restart axauditd ([`Self::restart_stuck_ax`]).
    /// Not while pasting: an app waiting for the paste prompt's answer doesn't answer either, and a restarted
    /// axauditd gives the elements new references, so the field typed into isn't found again
    pub(in crate::tools) async fn ax_snapshot_with(
        &self,
        g: &mut Inner,
        wait: Duration,
        overlays: bool,
        restart_stuck: bool,
    ) -> crate::error::Result<ictl_device::ax::AxScreen> {
        self.ax_snapshot_typed(g, wait, overlays, restart_stuck).await.map_err(AxRetryErr::into_read_error)
    }

    /// Lightweight system-alert snapshot ([`ictl_device::Tunnel::ax_system_alert`]) with the same tunnel/axauditd
    /// recovery as [`Self::ax_snapshot_with`].
    async fn ax_alert_snapshot(
        &self,
        g: &mut Inner,
        wait: Duration,
    ) -> crate::error::Result<ictl_device::ax::AxScreen> {
        self.with_ax_retry(g, true, AxAlertCall(wait)).await.map_err(AxRetryErr::into_read_error)
    }

    /// Bounded single-shot system-alert snapshot preserving [`AxRetryErr`] (used by blind paste prompt polling):
    /// shares one `budget` across connect, frontmost lookup, and overlay / SpringBoard walk, never restarts
    /// `axauditd`, and does not tear down a healthy tunnel on a short probe timeout (`rebuild_on_timeout = false`;
    /// genuine `TunnelClosed` errors still rebuild once).
    pub(super) async fn ax_alert_snapshot_bounded(
        &self,
        g: &mut Inner,
        budget: Duration,
    ) -> std::result::Result<ictl_device::ax::AxScreen, AxRetryErr> {
        self.with_ax_retry_opts(g, false, false, AxAlertBoundedCall(budget)).await
    }

    /// Best-effort wrapper over [`Self::ax_alert_snapshot_bounded`] for sibling `tools` modules (`1A` privacy masks).
    pub(in crate::tools) async fn ax_alert_snapshot_bounded_opt(
        &self,
        g: &mut Inner,
        budget: Duration,
    ) -> Option<ictl_device::ax::AxScreen> {
        self.ax_alert_snapshot_bounded(g, budget).await.ok()
    }

    /// remoteAXService didn't answer or returned an empty tree: unless blocked by [`crate::core::AxRestartCooldown`]
    /// (`AX_RESTART_EVERY`), end axauditd on the phone ([`ictl_device::Tunnel::restart_ax_daemon`]). Whether it was
    /// ended, so the read is worth repeating
    pub(crate) async fn restart_stuck_ax(
        &self,
        g: &mut Inner,
        device: &ictl_device::Device,
        kind: ictl_device::AxStuckKind,
        why: &str,
    ) -> bool {
        // a background check (the page's alert and status polls) doesn't restart it: it may be dropped halfway for an
        // action, and the next action finds out for itself
        if crate::core::in_background() {
            return false;
        }
        if !g.dev.ax_restart.try_restart(kind, Instant::now(), AX_RESTART_EVERY) {
            return false;
        }
        let Ok(t) = self.ensure_tunnel(g, device).await else { return false };
        match t.restart_ax_daemon().await {
            Ok(n) if n > 0 => {
                self.log.log(&ax_restart_log_message(why));
                true
            }
            Ok(_) => false,
            Err(e) => {
                tracing::info!("{}", ictl_l10n::log_trf!("重启 axauditd 失败：{e}", "Restarting axauditd failed: {e}"));
                false
            }
        }
    }

    /// A read as an element tree like WDA's, the screen (as turned now) and the frontmost app's process
    pub(super) async fn ax_render(
        &self,
        g: &mut Inner,
        s: &ictl_device::ax::AxScreen,
    ) -> crate::error::Result<(elements::Source, ScreenSize, i64)> {
        self.ax_render_with_rotation(g, s, SpringBoardRotation::Measure).await
    }

    /// Like [`Self::ax_render`], with caller-supplied SpringBoard rotation control ([`SpringBoardRotation`]) so
    /// lock-screen reads measure rotation once and apply the same value to rendering and tap pinning.
    pub(super) async fn ax_render_with_rotation(
        &self,
        g: &mut Inner,
        s: &ictl_device::ax::AxScreen,
        springboard_rotation: SpringBoardRotation,
    ) -> crate::error::Result<(elements::Source, ScreenSize, i64)> {
        // On an iPad that isn't held upright, SpringBoard (home screen, lock screen, Touch ID prompt) gives its
        // elements in the panel's own portrait coordinates, while the app element and every other app give screen
        // coordinates. The flat native tree has no Window for `Tree::of` to see that from, so its frames are turned
        // to the screen below. The rotation is read before the size: `screen()` below takes it from
        // `last_rotation` when the app element has no frame. Only iPads were seen to do this; an iPhone that turns
        // its home screen (the Max sizes) is left as it was, as not tested. A foldable's inner display does it too
        // ([`turns_like_an_ipad`])
        // the application element covers the screen: its frame is the screen in points, as turned now
        let root = s.app.first().and_then(|e| e.frame).map(|f| ScreenSize { width: f.2, height: f.3 });
        let has_overlays = s.overlays.iter().any(|e| e.traits & ictl_ax::tree::trait_bit::STATUS_BAR == 0);
        let is_ipad = g.conn.info.as_ref().is_some_and(|i| i.product_type.starts_with("iPad"));
        // a phone with more than one display (a foldable): SpringBoard's application element keeps the cover
        // display's size while the inner one is lit, so the size comes from the display in use (asked at most every
        // 1.5 s; a phone with one display answers None at once after its first read)
        let (display, sizes) = match g.session.tunnel.as_mut() {
            Some(t) => {
                let display = t.target_display().await.and_then(|d| d.points);
                (display, t.display_sizes().to_vec())
            }
            None => (None, Vec::new()),
        };
        let inner = !is_ipad && turns_like_an_ipad(display, &sizes);
        let frame = read_screen_size(root, display, &sizes);
        let turned = frame.map(|r| r.width > r.height);
        let springboard_turn = if turns_springboard(is_ipad, inner, s.springboard_front, has_overlays) {
            match springboard_rotation {
                SpringBoardRotation::Measure => match rotation_check(inner, s.springboard_front, turned) {
                    Some(landscape) => self.springboard_rotation(g, landscape).await,
                    None => self.live_springboard_rotation(g).await,
                },
                SpringBoardRotation::Measured(r) => r,
            }
        } else {
            None
        };
        let size = match frame.map(|r| springboard_screen(r, springboard_turn, inner && s.springboard_front)) {
            Some(r) => {
                if let Some(udid) = g.conn.device().map(|d| d.udid.clone())
                    && g.persisted.record_screen(&udid, r.portrait())
                {
                    // committed in memory before the disk write: a read preempted while the size is saved must not
                    // leave the old view token, screen generation or an old drag's HID scaling in place
                    self.publish_new_screen_size(g, r.portrait()).await;
                }
                r
            }
            None => {
                // no frame, or a floating window's: the size recorded for the phone, the display in use's if none
                // is recorded yet or it is another display's (a fold since)
                self.record_display_size(g).await;
                self.screen(g).await?
            }
        };
        tracing::debug!(
            "native read: app pid {} with {} elements, {} over it, app frame {:?}, screen {}x{}",
            s.app_pid,
            s.app.len(),
            s.overlays.len(),
            s.app.first().and_then(|e| e.frame),
            size.width,
            size.height
        );
        let mut web = self.web_processes(g, &s.app).await;
        let sheets = self.sheet_offsets(g, s, &web, size).await;
        let moved = (!sheets.is_empty()).then(|| ictl_ax::node::moved(&s.app, &sheets, &mut web));
        let app = moved.as_deref().unwrap_or(&s.app);
        // When another app is in front on a turned iPad, `s.app` is already in screen coordinates while SpringBoard's
        // `s.overlays` (alerts, banners, paste prompts) are still in the panel's portrait coordinates.
        let turned_overlays = match springboard_turn {
            Some(rot) if !s.springboard_front && rot != Rotation::Portrait && has_overlays => {
                Some(turn_overlay_elements(&s.overlays, rot, size))
            }
            _ => None,
        };
        let overlays = turned_overlays.as_deref().unwrap_or(&s.overlays);
        let mut source = ictl_ax::node::to_node(app, overlays, size.width, size.height, &web, s.springboard_front);
        if s.springboard_front
            && let Some(rot) = springboard_turn
        {
            turn_springboard(&mut source, rot, size);
        }
        Ok((source, size, s.app_pid))
    }

    /// What the elements of the sheets other processes show over the app have to be moved by, by process (#523). Asks
    /// the phone only when the read has such a sheet. Not over SpringBoard: its widgets come without a host too
    async fn sheet_offsets(
        &self,
        g: &mut Inner,
        s: &ictl_device::ax::AxScreen,
        web: &std::collections::HashSet<i64>,
        size: ScreenSize,
    ) -> std::collections::HashMap<i64, (f64, f64)> {
        let mut out = std::collections::HashMap::new();
        if s.springboard_front {
            return out;
        }
        for sheet in ictl_ax::node::unplaced(&s.app, web) {
            let Some(t) = g.session.tunnel.as_mut() else { break };
            if let Some(o) = t.ax_sheet_offset(s.app_pid, &sheet, (size.width, size.height)).await {
                out.insert(sheet.pid, o);
            }
            g.session.ax_used = Some(Instant::now());
        }
        out
    }

    /// Which of the processes in a read are WebKit's web content (a page's elements, listed without a host): from
    /// the process list, read again only for a process not seen yet
    async fn web_processes(&self, g: &mut Inner, app: &[ictl_ax::Element]) -> std::collections::HashSet<i64> {
        let app_pid = app.first().map_or(0, ictl_ax::Element::pid);
        let mut pids: Vec<i64> = app.iter().map(ictl_ax::Element::pid).filter(|p| *p != app_pid).collect();
        pids.sort_unstable();
        pids.dedup();
        if pids.iter().any(|p| g.dev.web_pids.get(*p).is_none())
            && let Some(device) = g.conn.device().cloned()
            && let Ok(procs) = self.tunnel_processes(g, &device).await
        {
            for p in &pids {
                let exe = procs.iter().find(|(q, _)| *q as i64 == *p).map(|(_, e)| e.as_str()).unwrap_or("");
                let name = exe.rsplit('/').next().unwrap_or("");
                g.dev.web_pids.insert(*p, name.starts_with("com.apple.WebKit.WebContent"));
            }
        }
        pids.into_iter().filter(|p| g.dev.web_pids.get(*p) == Some(&true)).collect()
    }

    /// The screen's elements through remoteAXService (see [`Self::ax_read`])
    pub(crate) async fn ax_tree(&self, g: &mut Inner, wait: Duration) -> crate::error::Result<Tree> {
        self.ax_tree_with(g, wait, true).await
    }

    /// Same as [`Self::ax_tree`], optionally omitting SpringBoard overlays (used on intermediate `scroll_collect`
    /// viewports where overlays are checked at start and end only).
    pub(crate) async fn ax_tree_with(
        &self,
        g: &mut Inner,
        wait: Duration,
        overlays: bool,
    ) -> crate::error::Result<Tree> {
        let screen = self.ax_snapshot(g, wait, overlays).await?;
        let tree = self.snapshot_tree(g, &screen).await?;
        let has_overlay = screen.overlays.iter().any(|e| e.traits & ictl_ax::tree::trait_bit::STATUS_BAR == 0);
        // When a non-status-bar overlay is present, `tree.elements` mixes app and overlay elements, so we cannot tell
        // whether the app itself became rich; clear `sparse_pid` (the safe direction) instead of preserving it.
        let app_elements = (!has_overlay).then_some(tree.elements.len());
        g.cache.sparse_pid = next_sparse_pid(
            g.cache.sparse_pid,
            screen.app_pid,
            screen.springboard_front,
            app_elements,
            false,
            Instant::now(),
        );
        Ok(tree)
    }

    /// Single-RTT frontmost app PID query with the unified tunnel/axauditd retry logic.
    pub(super) async fn native_frontmost_pid(&self, g: &mut Inner) -> crate::error::Result<i64> {
        match self.with_ax_retry(g, true, AxFrontmostPidCall(self.ax_wait())).await {
            Ok(pid) => Ok(pid),
            Err(AxRetryErr::NotConnected) => Err(ictl_l10n::tr!("手机未连接", "Phone not connected").into()),
            Err(AxRetryErr::Tunnel(e)) => Err(e.into()),
            Err(AxRetryErr::Op(e)) => {
                Err(ictl_l10n::trf!("读前台 App 失败：{e}", "Reading the foreground app failed: {e}").into())
            }
        }
    }

    /// The frontmost app's bundle ID (one request, no walk)
    pub(crate) async fn native_foreground(&self, g: &mut Inner) -> crate::error::Result<String> {
        let pid = self.native_frontmost_pid(g).await?;
        self.bundle_of_pid(g, pid).await
    }

    pub(super) async fn bundle_of_pid(&self, g: &mut Inner, pid: i64) -> crate::error::Result<String> {
        if let Some(b) = g.dev.bundles.get(pid) {
            return Ok(b.clone());
        }
        let device = g.conn.device().cloned().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        let procs = self.tunnel_processes(g, &device).await?;
        let exe = procs
            .into_iter()
            .find(|(p, _)| *p as i64 == pid)
            .map(|(_, e)| e)
            .ok_or_else(|| ictl_l10n::trf!("前台进程 {pid} 已经不在了", "The foreground process {pid} is gone"))?;
        resolve_bundle_for_exe(&mut g.dev, pid, &exe, Instant::now(), async |include_system| {
            Ok(device.list_apps(include_system).await?)
        })
        .await
    }

    /// [`Self::status`] for a phone driven natively
    pub(crate) async fn native_status(
        &self,
        g: &mut Inner,
        unlock: &ictl_unlock::UnlockConfig,
    ) -> (String, StatusData) {
        let mut data = StatusData { native: true, ..Default::default() };
        let mut lines = vec![ictl_l10n::tr!(
            "控制方式: 原生(iOS 27 起不用 WDA:读界面经无障碍服务,触摸和按键经 HID)",
            "Control: native (no WDA from iOS 27: the screen through the accessibility service, touches and keys through HID)"
        )
        .to_owned()];
        let device = g.conn.device().cloned();
        // Run lockdown lock-state check in parallel with the tunnel AX foreground query.
        let lock_fut = async {
            let d =
                device.ok_or_else(|| crate::error::Error::from(ictl_l10n::tr!("手机未连接", "Phone not connected")))?;
            Ok::<bool, crate::error::Error>(d.passcode_locked().await?)
        };
        let (locked_res, fg_res) = tokio::join!(lock_fut, self.native_foreground(g));
        match locked_res {
            Ok(locked) => {
                data.locked = Some(locked);
                lines.push(ictl_l10n::trf!("锁屏: {}", "Locked: {}", lock_text(locked, false, unlock)));
            }
            Err(e) => lines.push(ictl_l10n::trf!("锁屏: 查不到({e})", "Locked: unknown ({e})")),
        }
        match fg_res {
            Ok(app) => {
                lines.push(ictl_l10n::trf!("前台 App: {app}", "Foreground app: {app}"));
                data.foreground = Some(app);
            }
            Err(e) => lines.push(ictl_l10n::trf!("前台 App: 查不到({e})", "Foreground app: unknown ({e})")),
        }
        if let Ok(s) = self.screen(g).await {
            lines.push(ictl_l10n::trf!("屏幕: {}x{} 点", "Screen: {}x{} points", fmt_g(s.width), fmt_g(s.height)));
            (data.width, data.height) = (Some(s.width), Some(s.height));
        }
        (lines.join("\n"), data)
    }

    /// The interface's rotation, from SpringBoard (a lockdown service: no tunnel, no screenshot)
    pub(crate) fn native_rotation<'a>(&'a self, g: &Inner) -> impl std::future::Future<Output = Option<Rotation>> + 'a {
        self.native_rotation_for(g.conn.device().cloned())
    }

    /// Like [`Self::native_rotation`], taking a cloned `Device` handle instead of borrowing `Inner` so callers can
    /// run it concurrently with tunnel AX queries via `tokio::join!`.
    pub(crate) async fn native_rotation_for(&self, device: Option<ictl_device::Device>) -> Option<Rotation> {
        #[cfg(test)]
        {
            let hook = self.test_interface_rotation.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(hook) = hook {
                return hook();
            }
        }
        Box::pin(device?.interface_rotation()).await.ok().flatten()
    }

    /// The rotation to turn SpringBoard's frames by: the one recorded in the last second if the app element's frame
    /// agrees with it (`landscape`: that frame is wider than high), or else read from SpringBoard and recorded. A
    /// settle or a wait reads the tree again and again, and each live read is a lockdown round trip (0.2–0.45 s
    /// over Wi-Fi when its connection has to be made anew)
    async fn springboard_rotation(&self, g: &mut Inner, landscape: Option<bool>) -> Option<Rotation> {
        let recorded = g.dev.last_rotation().map(|(at, r)| (at.elapsed(), r));
        if let Some(r) = recorded_rotation(recorded, landscape) {
            return Some(r);
        }
        self.live_springboard_rotation(g).await
    }

    /// SpringBoard's rotation read from the phone now, and recorded
    async fn live_springboard_rotation(&self, g: &mut Inner) -> Option<Rotation> {
        let r = self.native_rotation(g).await?;
        self.observe_rotation(g, r, crate::core::RotationSource::SpringBoard).await;
        Some(r)
    }

    /// Waits for the screen to settle after an action, as through WDA: the tree read again until two reads in a
    /// row are alike and nothing is loading, at most `max`. The first read waits a moment after the action (the
    /// app's reaction, a page's slide in), or two reads of the old screen would count as settled. The reads meanwhile
    /// are of the app alone; what SpringBoard shows over it is read once, for the tree returned
    /// `seed`: the read that just saw a swiped list stop, taken as the first one (it still has to be read the same
    /// again to count as settled)
    pub(crate) async fn native_settle(
        &self,
        g: &mut Inner,
        max: Duration,
        seed: Option<ictl_device::ax::AxScreen>,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<(String, bool, Tree)> {
        run_native_settle(&mut DaemonNativeSettleOps { daemon: self, g }, max, seed, may_continue).await
    }

    pub(in crate::tools) async fn snapshot_tree(
        &self,
        g: &mut Inner,
        s: &ictl_device::ax::AxScreen,
    ) -> crate::error::Result<Tree> {
        let (src, size, _) = self.ax_render(g, s).await?;
        let mut tree = Tree::of(&src, size);
        apply_ax_completeness(&mut tree, s);
        if tree.app_bundle.is_none()
            && let Some(bundle) = g.dev.bundles.get(s.app_pid)
        {
            tree.app_bundle = Some(bundle.clone());
        }
        // what a tap by text may go by (`IPHONE_CONTROL_TAP_KNOWN`), and typing as keys finds its field among
        // (`IPHONE_CONTROL_TYPE_KEYS`); the alert check reads no app elements and leaves the last read as it was
        if (self.cfg.tap_known || self.cfg.type_keys.is_some()) && !s.app.is_empty() {
            let refs = ictl_ax::node::element_refs(&s.app);
            g.cache.read = Some(LastRead { at: Instant::now(), tree: tree.clone(), refs, pid: s.app_pid });
        }
        Ok(tree)
    }

    /// One element as it is now, in a single request ([`ictl_device::Tunnel::ax_element`]). None when it is gone or
    /// wasn't answered; the caller then reads the screen
    pub(crate) async fn ax_element(&self, g: &mut Inner, object: ictl_ax::ObjectRef) -> Option<ictl_ax::Element> {
        let t = g.session.tunnel.as_mut()?;
        let e = t.ax_element(object, Duration::from_millis(600)).await.ok().flatten();
        g.session.ax_used = Some(Instant::now());
        e
    }

    /// One text field as it is now, including selection range/text ([`ictl_device::Tunnel::ax_typing_element`])
    pub(in crate::tools) async fn ax_typing_element(
        &self,
        g: &mut Inner,
        object: ictl_ax::ObjectRef,
    ) -> Option<ictl_ax::Element> {
        let t = g.session.tunnel.as_mut()?;
        let e = t.ax_typing_element(object, Duration::from_millis(600)).await.ok().flatten();
        g.session.ax_used = Some(Instant::now());
        e
    }

    /// The on-screen keyboard's `space` and return/submit keys under `app` ([`ictl_device::Tunnel::ax_keyboard_keys`]).
    /// Best-effort: returns empty keys if unavailable or timed out
    pub(in crate::tools) async fn ax_keyboard_keys(
        &self,
        g: &mut Inner,
        app: ictl_ax::ObjectRef,
    ) -> ictl_ax::KeyboardKeys {
        let Some(t) = g.session.tunnel.as_mut() else {
            return ictl_ax::KeyboardKeys::default();
        };
        let keys = t.ax_keyboard_keys(app, Duration::from_millis(600)).await.unwrap_or_default();
        g.session.ax_used = Some(Instant::now());
        keys
    }

    /// The element on top at a point of the screen, in one request ([`ictl_device::Tunnel::ax_element_at`]). None
    /// when nothing is there or it wasn't answered
    pub(crate) async fn ax_element_at(&self, g: &mut Inner, x: f64, y: f64) -> Option<ictl_ax::ObjectRef> {
        let t = g.session.tunnel.as_mut()?;
        let o = t.ax_element_at(x, y, Duration::from_millis(600)).await.ok().flatten();
        g.session.ax_used = Some(Instant::now());
        o
    }

    /// Single-point native accessibility hit-test (`request::HIT_TEST` / Type-6 + single-element attribute fetch)
    /// with unified tunnel/axauditd retry recovery. Avoids walking the full accessibility tree.
    pub(crate) async fn native_element_at(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
    ) -> crate::error::Result<Option<ictl_ax::Element>> {
        self.with_ax_retry(g, true, AxElementAtCall { x, y, wait: self.ax_wait() })
            .await
            .map_err(AxRetryErr::into_read_error)
    }

    /// `s`, a read of the app alone, with what SpringBoard shows over it, as a tree
    pub(in crate::tools) async fn with_overlays(
        &self,
        g: &mut Inner,
        mut s: ictl_device::ax::AxScreen,
    ) -> crate::error::Result<Tree> {
        if let Some(t) = g.session.tunnel.as_mut() {
            let overlays = t.ax_overlays_report(s.app_pid).await;
            s.apply_overlays(overlays);
            if s.springboard_front {
                g.cache.sparse_pid = None;
            }
        }
        self.snapshot_tree(g, &s).await
    }

    /// Like [`Self::with_overlays`], reusing the already-rendered `prev` tree when SpringBoard has no overlays,
    /// `springboard_front` did not change (e.g. after a respring refreshed SpringBoard's PID), and overlays weren't
    /// cut off (avoids a duplicate `ax_render` + `Tree::of` pass on the common overlay-free settle).
    pub(in crate::tools) async fn with_overlays_or(
        &self,
        g: &mut Inner,
        s: ictl_device::ax::AxScreen,
        prev: Tree,
    ) -> crate::error::Result<Tree> {
        run_with_overlays_or(s, prev, DaemonOverlaysOrOps { daemon: self, g }).await
    }

    /// The frontmost app's elements alone, as a read and as a tree
    async fn ax_app_read(&self, g: &mut Inner) -> crate::error::Result<(ictl_device::ax::AxScreen, Tree)> {
        let s = self.ax_snapshot(g, self.ax_wait(), false).await?;
        let (src, size, _) = self.ax_render(g, &s).await?;
        Ok((s, Tree::of(&src, size)))
    }

    /// After a swipe, waits for the list to stop (at most [`SCROLL_SETTLE`]): two reads in a row with the elements
    /// in the same place along the swipe. Says when it was still moving; a screen with few elements isn't waited for
    /// Also returns the read that saw it stop, confirmed by two reads, or the one read of a screen with few elements
    /// (not confirmed), for the next look at the screen ([`crate::core::SessionCaches::swiped_snap`]); none when it was still
    /// moving
    pub(crate) async fn native_scrolled(
        &self,
        g: &mut Inner,
        vertical: bool,
    ) -> (String, Option<(ictl_device::ax::AxScreen, bool)>) {
        let t0 = Instant::now();

        let Ok((snap, mut prev)) = self.ax_app_read(g).await else { return (String::new(), None) };
        g.cache.sparse_pid = next_sparse_pid(
            g.cache.sparse_pid,
            snap.app_pid,
            snap.springboard_front,
            Some(prev.elements.len()),
            false,
            Instant::now(),
        );
        if prev.elements.len() < VISUAL_SETTLE_BELOW {
            return (String::new(), Some((snap, false)));
        }
        while t0.elapsed() < SCROLL_SETTLE {
            let Ok((snap, cur)) = self.ax_app_read(g).await else { return (String::new(), None) };
            let still = cur.still_along_common(&prev, vertical, STILL_TOLERANCE);
            tracing::debug!(
                "scroll wait at {:.2} s: {} then {} elements, still: {still}",
                t0.elapsed().as_secs_f64(),
                prev.elements.len(),
                cur.elements.len()
            );
            if still {
                return (String::new(), Some((snap, true)));
            }
            prev = cur;
        }
        let note = ictl_l10n::trf!(
            "({:.1} 秒后列表还在动,可能还在滚动)",
            " (the list was still moving after {:.1} s, it may still be scrolling)",
            SCROLL_SETTLE.as_secs_f64()
        );
        (note, None)
    }

    /// Text (or selector match) appearing on screen, natively: the tree read again every 0.3 s
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn native_wait_for(
        &self,
        g: &mut Inner,
        text: &str,
        selector: &crate::protocol::ElementSelector,
        timeout: Duration,
        disappeared: bool,
        privacy_active: bool,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<String> {
        use super::observe::Waited;
        let t0 = Instant::now();
        let sel = ui_selector(text, selector);
        let desc = describe_selector(text, selector);
        // For `appeared` (`!disappeared`), check a fresh complete cached tree (e.g. just populated by `settle`) before
        // taking another AX snapshot. Never skip `ax_snapshot` for `disappeared`, since `native_cover` needs the live
        // snapshot and rendered XML to prevent false positives on lock/cover screens.
        const WAIT_CACHE_MAX_AGE: Duration = Duration::from_millis(500);
        if !disappeared
            && let Some((at, cached)) = g.cache.elements.as_ref()
            && at.elapsed() <= WAIT_CACHE_MAX_AGE
            && g.cache.after_last_action(*at)
            && !cached.incomplete
        {
            let match_tree = if privacy_active { cached.redacted_for_output() } else { cached.clone() };
            if let Some(result) = super::observe::wait_match(&match_tree, sel, &desc, false, t0.elapsed()) {
                return Ok(result);
            }
            if timeout.is_zero() {
                return Err(super::observe::wait_timeout(
                    &desc,
                    !selector.is_empty(),
                    timeout,
                    Waited::after(&match_tree, sel, false),
                ));
            }
        }
        // lockdown's last answer, and when (None: it failed)
        let mut lock: Option<(Instant, Option<bool>)> = None;
        loop {
            let screen = self.ax_snapshot(g, self.ax_wait(), true).await?;
            let (src, size, _) = self.ax_render(g, &screen).await?;
            let mut raw_tree = Tree::of(&src, size);
            apply_ax_completeness(&mut raw_tree, &screen);
            let match_tree = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree.clone() };
            let why = match super::observe::wait_match(&match_tree, sel, &desc, disappeared, t0.elapsed()) {
                Some(result) if !disappeared => {
                    g.cache.seen.saw_tree(&raw_tree);
                    g.cache.elements = Some((Instant::now(), raw_tree));
                    return Ok(result);
                }
                Some(result) => {
                    // the read first (costs nothing more), then lockdown: it says locked before the read shows the
                    // lock screen, but only on a phone with a passcode, so it can't be the only check. Asked at most
                    // every LOCK_ASK_EVERY (a new connection each time); a failure leaves it unknown, not the wait
                    let cover = native_cover(&src, &screen, &raw_tree);
                    if cover == Cover::Locked {
                        return Err(super::observe::wait_locked());
                    }
                    let locked = match lock {
                        Some((at, answer)) if at.elapsed() < LOCK_ASK_EVERY => answer,
                        _ => {
                            let answer = self.native_locked(g).await.inspect_err(|e| {
                                tracing::debug!("lock state while waiting for {desc:?} to disappear: {e}")
                            });
                            let answer = answer.ok();
                            lock = Some((Instant::now(), answer));
                            answer
                        }
                    };
                    match (cover, locked) {
                        (_, Some(true)) => return Err(super::observe::wait_locked()),
                        (Cover::None, Some(false)) => {
                            g.cache.seen.saw_tree(&raw_tree);
                            g.cache.elements = Some((Instant::now(), raw_tree));
                            return Ok(result);
                        }
                        _ => Waited::Covered,
                    }
                }
                None => Waited::after(&match_tree, sel, disappeared),
            };
            if t0.elapsed() >= timeout {
                return Err(super::observe::wait_timeout(&desc, !selector.is_empty(), timeout, why));
            }
            if !may_continue() {
                return Err(super::observe::wait_interrupted(&desc, t0.elapsed()));
            }
            self.sleep_until_shutdown(Duration::from_millis(300).min(timeout.saturating_sub(t0.elapsed()))).await;
            if !may_continue() {
                return Err(super::observe::wait_interrupted(&desc, t0.elapsed()));
            }
        }
    }

    /// A system alert over the screen, natively: inspects SpringBoard overlays when an app is in front (0 app
    /// elements walked) or SpringBoard itself when SpringBoard is in front. Reports system alerts only; app-owned
    /// `UIAlertController` dialogs are reported by settle's `alert_note(&tree)`.
    pub(crate) async fn native_alert(&self, g: &mut Inner) -> crate::error::Result<(String, Option<String>)> {
        self.native_alert_report(g).await.map(|r| (r.text, r.alert))
    }

    /// Like [`Self::native_alert`], also reporting whether the underlying alert snapshot and rendered tree completed
    /// without truncation or unreadable overlays (`complete`), so callers only mark `Outcome::alert_checked` when no
    /// alert could have been missed due to an incomplete read.
    pub(crate) async fn native_alert_report(&self, g: &mut Inner) -> crate::error::Result<AlertCheckResult> {
        let screen = self.ax_alert_snapshot(g, self.ax_wait()).await?;
        let tree = self.snapshot_tree(g, &screen).await?;
        Ok(alert_check_result(&screen, &tree))
    }
}

/// Builds an [`AlertCheckResult`] from a raw alert snapshot and its rendered [`Tree`], marking `complete = true` only
/// when both `screen.overlays_complete` and `!tree.incomplete` hold.
pub(super) fn alert_check_result(screen: &ictl_device::ax::AxScreen, tree: &Tree) -> AlertCheckResult {
    let complete = screen.overlays_complete && !tree.incomplete;
    let (text, alert) = match tree.alert().map(|a| a.label.clone()).filter(|l| !l.is_empty()) {
        Some(text) => (alert_msg(&text), Some(text)),
        None => (String::new(), None),
    };
    AlertCheckResult { text, alert, complete }
}

/// Native system-alert check result carrying completeness so callers only skip follow-up MCP `AlertCheck` calls when
/// the alert read succeeded with full overlay/tree coverage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlertCheckResult {
    pub(crate) text: String,
    pub(crate) alert: Option<String>,
    pub(crate) complete: bool,
}

pub(super) trait OverlaysOrOps {
    fn fetch_overlays(
        &mut self,
        app_pid: i64,
    ) -> impl std::future::Future<Output = Option<ictl_device::ax::AxOverlays>>;
    fn clear_sparse_pid(&mut self);
    fn render_tree(
        &mut self,
        s: &ictl_device::ax::AxScreen,
    ) -> impl std::future::Future<Output = crate::error::Result<Tree>>;
}

struct DaemonOverlaysOrOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl OverlaysOrOps for DaemonOverlaysOrOps<'_> {
    async fn fetch_overlays(&mut self, app_pid: i64) -> Option<ictl_device::ax::AxOverlays> {
        Some(self.g.session.tunnel.as_mut()?.ax_overlays_report(app_pid).await)
    }

    fn clear_sparse_pid(&mut self) {
        self.g.cache.sparse_pid = None;
    }

    async fn render_tree(&mut self, s: &ictl_device::ax::AxScreen) -> crate::error::Result<Tree> {
        self.daemon.snapshot_tree(self.g, s).await
    }
}

pub(super) async fn run_with_overlays_or<Ops: OverlaysOrOps>(
    mut s: ictl_device::ax::AxScreen,
    mut prev: Tree,
    mut ops: Ops,
) -> crate::error::Result<Tree> {
    let Some(overlays) = ops.fetch_overlays(s.app_pid).await else {
        return Ok(prev);
    };
    let has_overlay = overlays.has_overlay();
    let sb_changed = s.apply_overlays(overlays);
    if s.springboard_front {
        ops.clear_sparse_pid();
    }
    if !has_overlay && !sb_changed {
        if !s.overlays_complete {
            apply_ax_completeness(&mut prev, &s);
        } else {
            prev.overlays_incomplete = false;
        }
        return Ok(prev);
    }
    ops.render_tree(&s).await
}

/// Injectable operations for [`run_native_settle`] so unit tests deterministically verify shutdown wakeup across
/// `react_wait`, sparse `REACT` top-up, the 150 ms sparse confirmation pause, and the rich `sparse_hint` top-up.
pub(super) trait NativeSettleOps {
    fn ax_snapshot(&mut self) -> impl std::future::Future<Output = crate::error::Result<ictl_device::ax::AxScreen>>;
    fn snapshot_tree(
        &mut self,
        snap: &ictl_device::ax::AxScreen,
    ) -> impl std::future::Future<Output = crate::error::Result<Tree>>;
    fn with_overlays_or(
        &mut self,
        snap: ictl_device::ax::AxScreen,
        prev: Tree,
    ) -> impl std::future::Future<Output = crate::error::Result<Tree>>;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
    fn shutting_down(&self) -> bool;
    fn acted_at(&self) -> Option<Instant>;
    fn sparse_pid(&self) -> Option<(Instant, i64)>;
    fn set_sparse_pid(&mut self, val: Option<(Instant, i64)>);
    fn now(&self) -> Instant;
}

struct DaemonNativeSettleOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl NativeSettleOps for DaemonNativeSettleOps<'_> {
    async fn ax_snapshot(&mut self) -> crate::error::Result<ictl_device::ax::AxScreen> {
        self.daemon.ax_snapshot(self.g, self.daemon.ax_wait(), false).await
    }

    async fn snapshot_tree(&mut self, snap: &ictl_device::ax::AxScreen) -> crate::error::Result<Tree> {
        self.daemon.snapshot_tree(self.g, snap).await
    }

    async fn with_overlays_or(&mut self, snap: ictl_device::ax::AxScreen, prev: Tree) -> crate::error::Result<Tree> {
        self.daemon.with_overlays_or(self.g, snap, prev).await
    }

    async fn sleep(&mut self, dur: Duration) {
        self.daemon.sleep_until_shutdown(dur).await;
    }

    fn shutting_down(&self) -> bool {
        self.daemon.shutting_down()
    }

    fn acted_at(&self) -> Option<Instant> {
        self.g.cache.acted_at
    }

    fn sparse_pid(&self) -> Option<(Instant, i64)> {
        self.g.cache.sparse_pid
    }

    fn set_sparse_pid(&mut self, val: Option<(Instant, i64)>) {
        self.g.cache.sparse_pid = val;
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

async fn finish_cut_short_tree<Ops: NativeSettleOps>(
    ops: &mut Ops,
    snap: ictl_device::ax::AxScreen,
    prev: Tree,
) -> crate::error::Result<(String, bool, Tree)> {
    // When shutting down, skip the extra SpringBoard overlay AX RPC and return `prev` directly.
    let tree = if ops.shutting_down() { prev } else { ops.with_overlays_or(snap, prev).await? };
    Ok((super::observe::settle_cut_short(), false, tree))
}

pub(super) async fn run_native_settle<Ops: NativeSettleOps>(
    ops: &mut Ops,
    max: Duration,
    seed: Option<ictl_device::ax::AxScreen>,
    may_continue: &mut dyn FnMut() -> bool,
) -> crate::error::Result<(String, bool, Tree)> {
    let t0 = ops.now();
    let pre_now = ops.now();
    let sparse_hint = match &seed {
        Some(s) => is_known_sparse(ops.sparse_pid(), s.app_pid, s.springboard_front, pre_now),
        None => ops
            .sparse_pid()
            .is_some_and(|(at, _)| pre_now.saturating_duration_since(at) < crate::core::PidCache::<()>::FOR),
    };
    if let Some(left) = react_wait(ops.acted_at(), seed.is_some(), sparse_hint, pre_now) {
        ops.sleep(left).await;
    }
    // asked to stop (daemon stopping, task paused, caller gone) before any read: nothing to observe, return now
    // with no tree read (the caller keeps its previous cache)
    if !may_continue() {
        return Ok((super::observe::settle_cut_short(), false, Tree::default()));
    }
    let mut snap = match seed {
        Some(s) => s,
        None => ops.ax_snapshot().await?,
    };
    let mut prev = ops.snapshot_tree(&snap).await?;
    if !may_continue() {
        return finish_cut_short_tree(ops, snap, prev).await;
    }
    let now = ops.now();
    if prev.elements.len() < VISUAL_SETTLE_BELOW {
        // Fast path for a game/map already confirmed sparse: we already read `snap` (or reused `native_scrolled`'s
        // single read) so app-owned alerts (`UIAlertController`) stay visible and any jump to a rich UIKit screen
        // immediately falls through to the normal loop. Skip the re-check and jump straight to visual settle.
        if is_known_sparse(ops.sparse_pid(), snap.app_pid, snap.springboard_front, now) {
            ops.set_sparse_pid(Some((now, snap.app_pid)));
            tracing::debug!(
                "native settle: frontmost pid {} known sparse ({} elements), jumping to visual settle",
                snap.app_pid,
                prev.elements.len()
            );
            return Ok((String::new(), false, ops.with_overlays_or(snap, prev).await?));
        }
        // If we shortened `REACT` based on a prior sparse hint, finish waiting out `REACT` before re-checking.
        if let Some(left) = ops.acted_at().and_then(|t| REACT.checked_sub(ops.now().saturating_duration_since(t))) {
            ops.sleep(left).await;
            if !may_continue() {
                return finish_cut_short_tree(ops, snap, prev).await;
            }
        }
        // between two pages (a slide in or back) the tree can be nearly empty for a moment: once more. Few
        // elements twice, and the same: a screen whose changes the tree doesn't show (a game, a map), the caller
        // looks at the picture. Otherwise the tree goes on telling (Settings → General has 12 or 13 elements,
        // fewer while it slides in)
        ops.sleep(Duration::from_millis(150)).await;
        if !may_continue() {
            return finish_cut_short_tree(ops, snap, prev).await;
        }
        let again = ops.ax_snapshot().await?;
        let cur = ops.snapshot_tree(&again).await?;
        let sparse = cur.elements.len() < VISUAL_SETTLE_BELOW && cur.close_to(&prev, STILL_TOLERANCE);
        (snap, prev) = (again, cur);
        ops.set_sparse_pid(next_sparse_pid(
            ops.sparse_pid(),
            snap.app_pid,
            snap.springboard_front,
            Some(prev.elements.len()),
            sparse,
            ops.now(),
        ));
        if !may_continue() {
            return finish_cut_short_tree(ops, snap, prev).await;
        }
        if sparse {
            return Ok((String::new(), false, ops.with_overlays_or(snap, prev).await?));
        }
    } else {
        ops.set_sparse_pid(next_sparse_pid(
            ops.sparse_pid(),
            snap.app_pid,
            snap.springboard_front,
            Some(prev.elements.len()),
            false,
            now,
        ));
        // If a sparse-hint tap switched into a rich UIKit app, finish waiting out `REACT` before the confirming read.
        if sparse_hint
            && let Some(left) = ops.acted_at().and_then(|t| REACT.checked_sub(ops.now().saturating_duration_since(t)))
        {
            ops.sleep(left).await;
        }
    }
    loop {
        // stop between reads once asked to: a tree read is ~0.2 s, far less than the settle budget
        if !may_continue() {
            return finish_cut_short_tree(ops, snap, prev).await;
        }
        if ops.now().saturating_duration_since(t0) >= max {
            let msg = if prev.loading {
                ictl_l10n::trf!(
                    "{:.1} 秒内页面一直在加载(有加载圈),按最后的状态返回;要等结果出来用 iphone_wait_for",
                    "The page kept loading for {:.1} s (spinner shown), returning the last state; to wait for the result use iphone_wait_for",
                    max.as_secs_f64()
                )
            } else {
                ictl_l10n::trf!(
                    "{:.1} 秒内界面一直在变(可能有动画),按最后的状态返回",
                    "The screen kept changing for {:.1} s (perhaps an animation), returning the last state",
                    max.as_secs_f64()
                )
            };
            return Ok((msg, false, ops.with_overlays_or(snap, prev).await?));
        }
        snap = ops.ax_snapshot().await?;
        let cur = ops.snapshot_tree(&snap).await?;
        let same = cur.close_to(&prev, STILL_TOLERANCE);
        prev = cur;
        if same && !prev.loading {
            let tree = ops.with_overlays_or(snap, prev).await?;
            let msg = ictl_l10n::trf!(
                "界面已稳定({:.1} 秒)",
                "Screen settled ({:.1} s)",
                ops.now().saturating_duration_since(t0).as_secs_f64()
            );
            return Ok((msg, true, tree));
        }
    }
}

/// How long [`Daemon::native_settle`] should sleep before its first AX read.
/// Normal apps wait out [`REACT`] (300 ms); a known-sparse game/map after a swipe (`has_seed`) already waited out
/// the drag + scroll read and skips straight to visual settle, while a tap waits [`SPARSE_REACT`] (100 ms).
pub(super) fn react_wait(
    acted_at: Option<Instant>,
    has_seed: bool,
    sparse_hint: bool,
    now: Instant,
) -> Option<Duration> {
    if has_seed && sparse_hint {
        return None;
    }
    let target = if sparse_hint { SPARSE_REACT } else { REACT };
    let elapsed = now.saturating_duration_since(acted_at?);
    target.checked_sub(elapsed).filter(|d| !d.is_zero())
}

pub(in crate::tools) fn apply_ax_completeness(tree: &mut Tree, s: &ictl_device::ax::AxScreen) {
    tree.app_pid = Some(s.app_pid);
    if s.springboard_front {
        tree.app_bundle = Some(SPRINGBOARD.to_owned());
    }
    tree.incomplete |= !s.app_complete || !s.overlays_complete;
    tree.overlays_incomplete = !s.overlays_complete;
    if tree.incomplete_reason.is_none() {
        tree.incomplete_reason = s
            .app_cutoff
            .map(cutoff_reason)
            .or_else(|| (!s.app_complete).then_some(elements::IncompleteReason::Unreadable))
            .or_else(|| (!s.overlays_complete).then_some(elements::IncompleteReason::OverlaysIncomplete));
    }
}

fn cutoff_reason(c: ictl_ax::WalkCutoff) -> elements::IncompleteReason {
    match c {
        ictl_ax::WalkCutoff::ElementLimit => elements::IncompleteReason::ElementLimit,
        ictl_ax::WalkCutoff::Timeout => elements::IncompleteReason::Timeout,
        ictl_ax::WalkCutoff::DepthLimit => elements::IncompleteReason::DepthLimit,
        ictl_ax::WalkCutoff::Unreadable => elements::IncompleteReason::Unreadable,
    }
}

/// What is over the screen in a native read, for a wait for text to disappear
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cover {
    /// An app, or SpringBoard's home screen or Spotlight: what it shows is the screen
    None,
    /// The lock screen, known by its marks ([`elements::cover_sheet`])
    Locked,
    /// Notification center, control center, or the lock screen without the marks [`elements::cover_sheet`] knows it
    /// by, as it often reads natively: SpringBoard in front without app icons (6-7 elements: date, time,
    /// notifications, flashlight, camera; iPhone19,7, iOS 27.2.1), or another process in front with the lock
    /// screen's buttons ([`cover_mark`]). Lockdown says locked only on a phone with a passcode
    Other,
}

pub(super) fn native_cover(src: &elements::Source, screen: &ictl_device::ax::AxScreen, tree: &Tree) -> Cover {
    match elements::cover_sheet(src) {
        elements::CoverSheet::Locked => Cover::Locked,
        elements::CoverSheet::NotificationCenter => Cover::Other,
        elements::CoverSheet::None if screen.springboard_front && !unlocked_springboard(tree) => Cover::Other,
        elements::CoverSheet::None if tree.elements.iter().any(cover_mark) => Cover::Other,
        elements::CoverSheet::None => Cover::None,
    }
}

/// An element only the lock screen and notification center show, whichever process is in front: the flashlight
/// and camera buttons at the bottom, and the sleep lock screen's own elements. During a sleep focus the lock screen
/// is another process (`SleepLockScreen`), not SpringBoard, with SpringBoard's elements over it (iPhone19,7, iOS
/// 27.2.1, 2026-11-19 00:04)
fn cover_mark(e: &elements::Element) -> bool {
    e.name == "flashlight-orb-button"
        || e.name.starts_with("system-orb-button-")
        || e.name.starts_with("UIA.SleepLockScreen")
}

/// SpringBoard in front, recognisably unlocked: the home screen (app icons) or Spotlight
fn unlocked_springboard(tree: &Tree) -> bool {
    tree.elements.iter().any(|e| e.kind == "Icon" || e.name == "SpotlightSearchField")
}

/// Whether `current` remembers `app_pid` as a recently confirmed sparse non-SpringBoard app (within [`crate::core::PidCache::FOR`])
pub(super) fn is_known_sparse(
    current: Option<(Instant, i64)>,
    app_pid: i64,
    springboard_front: bool,
    now: Instant,
) -> bool {
    !springboard_front
        && current
            .is_some_and(|(at, p)| p == app_pid && now.saturating_duration_since(at) < crate::core::PidCache::<()>::FOR)
}

/// Updates [`crate::core::SessionCaches::sparse_pid`] from a read of the frontmost app's own elements.
///
/// Only a non-SpringBoard app confirmed sparse by `native_settle` is remembered (for [`crate::core::PidCache::FOR`]);
/// switching to SpringBoard, switching to another PID, reading with a SpringBoard overlay present
/// (`app_elements: None`, where the app's own element count cannot be isolated), or reading a tree with at least
/// `VISUAL_SETTLE_BELOW` elements clears it.
pub(super) fn next_sparse_pid(
    current: Option<(Instant, i64)>,
    app_pid: i64,
    springboard_front: bool,
    app_elements: Option<usize>,
    confirmed_sparse: bool,
    now: Instant,
) -> Option<(Instant, i64)> {
    let count = app_elements?;
    if springboard_front || count >= VISUAL_SETTLE_BELOW {
        return None;
    }
    if confirmed_sparse {
        return Some((now, app_pid));
    }
    current.filter(|(at, p)| *p == app_pid && now.saturating_duration_since(*at) < crate::core::PidCache::<()>::FOR)
}

/// Matches foreground process `(pid, exe)` against `dev`'s cached installed-app lists (borrowing in-place without
/// cloning, and including hidden system services such as `PDUIApp`), with a zero-RPC SpringBoard fast path, User-first
/// lazy loading (avoiding `installation_proxy` system-app fetches for user apps), and a bounded refresh cooldown
/// ([`crate::core::AppsRefreshCooldown::REFRESH_COOLDOWN`]) for processes absent from `installation_proxy`
/// (such as `CoreAuthUI`).
pub(in crate::tools) async fn resolve_bundle_for_exe<F>(
    dev: &mut crate::core::PerDevice,
    pid: i64,
    exe: &str,
    now: Instant,
    mut fetch_apps: F,
) -> crate::error::Result<String>
where
    F: AsyncFnMut(bool) -> crate::error::Result<Vec<ictl_device::AppInfo>>,
{
    // Zero-RPC fast path: SpringBoard is identified directly by executable path without listing installed apps.
    if let Some(b) = apps::bundle_of_process(exe, std::iter::empty()) {
        dev.bundles.insert(pid, b.clone());
        return Ok(b);
    }
    let mut refreshed = false;
    loop {
        let had_user = dev.cached_apps(false).is_some();
        let had_system = dev.cached_apps(true).is_some();
        // Check user apps first; only pull the much slower system-app list on a miss.
        let user = dev.ensure_apps(false, &mut fetch_apps).await?;
        if let Some(b) = apps::bundle_of_process(exe, user) {
            dev.bundles.insert(pid, b.clone());
            return Ok(b);
        }
        let system = dev.ensure_apps(true, &mut fetch_apps).await?;
        if let Some(b) = apps::bundle_of_process(exe, system) {
            dev.bundles.insert(pid, b.clone());
            return Ok(b);
        }
        // Installed since the cached list was read: refresh only the bucket(s) that came from cache, at most once per
        // `REFRESH_COOLDOWN`, so unlisted system UI helpers (e.g. CoreAuthUI) cannot cause repeated full fetches while
        // externally installed apps are picked up within at most `REFRESH_COOLDOWN`.
        if (had_user || had_system) && !refreshed && dev.try_refresh_apps_buckets(now, had_user, had_system) {
            refreshed = true;
            continue;
        }
        return Err(ictl_l10n::trf!(
            "看不出进程 {pid}（{exe}）是哪个 App",
            "Can't tell which app process {pid} ({exe}) is"
        )
        .into());
    }
}

/// A rotation recorded `age` ago, if it can still be used: it is recent, and it agrees with the live app frame
/// (`landscape`, if there is one). The interface turns when the foreground does (Home from a landscape-only app),
/// so a value recorded just before that is older than the screen it is applied to
pub(super) fn recorded_rotation(recorded: Option<(Duration, Rotation)>, landscape: Option<bool>) -> Option<Rotation> {
    recorded.filter(|(age, r)| *age < ROTATION_FRESH && landscape.is_none_or(|l| l == r.is_landscape())).map(|(_, r)| r)
}

/// Rotates SpringBoard overlay elements (in panel portrait coordinates on a turned iPad) into screen coordinates
/// while leaving the frontmost app's own elements untouched.
pub(super) fn turn_overlay_elements(
    overlays: &[ictl_ax::Element],
    rot: Rotation,
    screen: ScreenSize,
) -> Vec<ictl_ax::Element> {
    overlays
        .iter()
        .map(|e| {
            let mut out = e.clone();
            if let Some((x, y, w, h)) = e.frame {
                let r = rot.screen_rect(ictl_ui::Rect { x, y, w, h }, screen);
                out.frame = Some((r.x, r.y, r.w, r.h));
            }
            out
        })
        .collect()
}

/// How far apart two sizes' height-to-width ratios may be and still be one screen's shape: a zoomed display keeps its
/// panel's shape within rounding. Close to the margin: the DUO's cover (1.455) and inner display (1.422) are 2.3%
/// apart, but a frame of another display's size is matched by size first. A floating window of the screen's own
/// shape would still be taken for the screen
const SAME_SHAPE: f64 = 0.02;

/// The screen a native read is on, as turned now: the application element's frame `root`, unless the phone has more
/// than one display and the frame is another of its displays' size (`sizes`, portrait points) than the one in use
/// (`display`): then the display in use, turned like the frame. A foldable's SpringBoard keeps the cover display's
/// frame (466x678) while the inner one (669x951) is lit, and taps mapped with it missed. A frame of another shape
/// than the display in use is a window, not the screen (Spotlight in "Siri AI" floats at 551x352 over the inner
/// display, its elements in screen points): `None`, so the read keeps the size recorded before. Any other frame is
/// kept (a phone with one display, a zoomed display: its points aren't its `bounds / pointScale`, its shape is)
pub(super) fn read_screen_size(
    root: Option<ScreenSize>,
    display: Option<ScreenSize>,
    sizes: &[ScreenSize],
) -> Option<ScreenSize> {
    let root = root.filter(|r| r.width > 1.0 && r.height > 1.0)?;
    let same = |a: ScreenSize, b: ScreenSize| (a.width - b.width).abs() < 1.0 && (a.height - b.height).abs() < 1.0;
    let Some(d) = display.map(ScreenSize::portrait) else {
        return Some(root);
    };
    let framed = root.portrait();
    if same(framed, d) {
        return Some(root);
    }
    if !sizes.iter().any(|s| same(s.portrait(), framed)) {
        let shape = |s: ScreenSize| s.height / s.width;
        return ((shape(framed) / shape(d) - 1.0).abs() < SAME_SHAPE).then_some(root);
    }
    Some(if root.width > root.height { ScreenSize { width: d.height, height: d.width } } else { d })
}

/// Whether SpringBoard gives its elements in the panel's upright points on the display in use, as an iPad's does
/// ([`Daemon::ax_render`] turns them then): a foldable iPhone's inner display, the largest of the phone's displays
/// (`sizes`) while it is in use (`display`). Measured on iPhone19,4, iOS 27.3, unfolded: the home screen's Phone icon
/// listed at (284,48) in the panel's points was at (903,284) on the screen held top to the right, and at (448,67) for
/// (221,884) held upside down (computed; the screenshot had it at about (218,882)); the cover display and a phone with
/// one display give screen points
pub(super) fn turns_like_an_ipad(display: Option<ScreenSize>, sizes: &[ScreenSize]) -> bool {
    let area = |s: ScreenSize| s.width * s.height;
    match display {
        Some(d) if sizes.len() > 1 => {
            sizes.iter().all(|s| area(*s) <= area(d) + 1.0) && sizes.iter().any(|s| area(*s) + 1.0 < area(d))
        }
        _ => false,
    }
}

/// Whether a read turns SpringBoard's elements to the screen: on an iPad or a foldable's inner display (`inner`), with
/// SpringBoard in front or over the app in front
pub(super) fn turns_springboard(is_ipad: bool, inner: bool, springboard_front: bool, has_overlays: bool) -> bool {
    (is_ipad || inner) && (springboard_front || has_overlays)
}

/// How a read finds SpringBoard's rotation: `Some(landscape)`, a rotation recorded in the last second may be used if
/// it agrees with the app element's filtered screen-shaped frame (`landscape`: wider than high, if known); `None`,
/// read live from the phone. On a foldable's inner display SpringBoard's own frame stays upright (the cover's), and a
/// floating window (such as Spotlight's "Siri AI") has no screen-shaped frame (`turned.is_none()`), so neither can
/// confirm a recorded rotation; over a full-screen app, its frame confirms it as on an iPad
pub(super) fn rotation_check(inner: bool, springboard_front: bool, turned: Option<bool>) -> Option<Option<bool>> {
    if inner && (springboard_front || turned.is_none()) { None } else { Some(turned) }
}

/// The screen a SpringBoard read is on (`turn`: SpringBoard's rotation, `upright_frame`: its frame stays upright, as
/// on a foldable's inner display): the size turned by the rotation there; elsewhere the read's own size
pub(super) fn springboard_screen(size: ScreenSize, turn: Option<Rotation>, upright_frame: bool) -> ScreenSize {
    match turn {
        Some(r) if upright_frame => r.orient(size),
        _ => size,
    }
}

/// The size to record for the phone after a fold or unfold, before the next read: the display in use (`display`,
/// portrait points) when nothing is recorded yet or the recorded size is another of the phone's displays' (`sizes`);
/// `None` otherwise. A recorded size that is no display's (a zoomed display, a frame [`read_screen_size`] kept) is
/// left as the read gave it, or this and the read would overwrite each other at every read and tap
pub(crate) fn display_size_to_record(
    saved: Option<ScreenSize>,
    display: ScreenSize,
    sizes: &[ScreenSize],
) -> Option<ScreenSize> {
    let same = |a: ScreenSize, b: ScreenSize| (a.width - b.width).abs() < 1.0 && (a.height - b.height).abs() < 1.0;
    let d = display.portrait();
    match saved.map(ScreenSize::portrait) {
        None => Some(d),
        Some(s) if same(s, d) => None,
        Some(s) if sizes.iter().any(|x| same(x.portrait(), s)) => Some(d),
        Some(_) => None,
    }
}

/// SpringBoard's tree on an iPad turned `rot`, or an iPhone's lock screen held sideways
/// ([`super::unlock::lock_screen_on_screen`]), its elements in the panel's portrait coordinates, put in screen
/// coordinates. The application element is already in them, and so are other apps' trees.
pub(super) fn turn_springboard(source: &mut elements::Source, rot: Rotation, screen: ScreenSize) {
    fn turn(n: &mut ictl_ui::Node, rot: Rotation, screen: ScreenSize) {
        n.frame = rot.screen_rect(n.frame, screen);
        for c in &mut n.children {
            turn(c, rot, screen);
        }
    }
    for root in &mut source.roots {
        for child in &mut root.children {
            turn(child, rot, screen);
        }
    }
}

#[cfg(test)]
mod sparse_tests {
    use super::*;

    #[test]
    fn sparse_app_pid_is_remembered_only_for_confirmed_non_springboard_apps() {
        let t0 = Instant::now();
        // An unconfirmed read does not mark an app sparse
        assert_eq!(next_sparse_pid(None, 500, false, Some(1), false, t0), None);
        // SpringBoard is never marked sparse even if confirmed with few elements
        assert_eq!(next_sparse_pid(None, 99, true, Some(1), true, t0), None);
        // Confirmed sparse non-SpringBoard app is remembered and matches `is_known_sparse`
        let s = next_sparse_pid(None, 500, false, Some(1), true, t0);
        assert_eq!(s, Some((t0, 500)));
        assert!(is_known_sparse(s, 500, false, t0 + Duration::from_secs(30)));
        assert!(!is_known_sparse(s, 500, true, t0 + Duration::from_secs(30)));
        // TTL expiry clears `sparse_pid` and disables fast path (PID reuse guard)
        let expired = t0 + crate::core::PidCache::<()>::FOR;
        assert!(!is_known_sparse(s, 500, false, expired));
        assert_eq!(next_sparse_pid(s, 500, false, Some(1), false, expired), None);
        // Another low-element read of the same PID keeps it while fresh
        assert_eq!(next_sparse_pid(s, 500, false, Some(0), false, t0 + Duration::from_secs(5)), Some((t0, 500)));
        // A read with SpringBoard overlays present (`None` app count) clears `sparse_pid` instead of preserving it
        assert_eq!(next_sparse_pid(s, 500, false, None, false, t0), None);
        // Switching to a different PID or SpringBoard clears it
        assert_eq!(next_sparse_pid(s, 600, false, Some(1), false, t0), None);
        assert_eq!(next_sparse_pid(s, 99, true, Some(1), false, t0), None);
        // Seeing >= VISUAL_SETTLE_BELOW elements (e.g. an in-app UIKit sheet) clears it
        assert_eq!(next_sparse_pid(s, 500, false, Some(VISUAL_SETTLE_BELOW), false, t0), None);
    }

    #[tokio::test]
    async fn sparse_fast_path_preserves_app_and_springboard_alerts() {
        let d = crate::core::tests::test_daemon("sparse-alerts");
        let mut g = d.inner.lock().await;
        g.persisted = serde_json::from_str(r#"{"screen":{"width":430.0,"height":932.0}}"#).unwrap();
        let make_alert = |label: &str| ictl_ax::Element {
            xc_type: 7, // Alert
            label: label.into(),
            frame: Some((40.0, 300.0, 350.0, 200.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        // 1. App-owned UIAlertController inside a sparse app stays visible because fast path keeps `snap.app`
        let app_root = ictl_ax::Element {
            xc_type: 2, // Application
            frame: Some((0.0, 0.0, 430.0, 932.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let mut app_alert = make_alert("确认退出游戏");
        app_alert.parent = Some(0);
        let app_alert_snap = ictl_device::ax::AxScreen {
            app: vec![app_root, app_alert],
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 500,
            springboard_front: false,
            at: Instant::now(),
        };
        let tree = d.snapshot_tree(&mut g, &app_alert_snap).await.unwrap();
        assert_eq!(tree.alert().map(|a| a.label.as_str()), Some("确认退出游戏"));
        // 2. SpringBoard system alert over a sparse app is also detected
        let sb_alert_snap = ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: true,
            app_cutoff: None,
            overlays: vec![make_alert("允许通知")],
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 500,
            springboard_front: false,
            at: Instant::now(),
        };
        let tree = d.snapshot_tree(&mut g, &sb_alert_snap).await.unwrap();
        assert_eq!(tree.alert().map(|a| a.label.as_str()), Some("允许通知"));
    }

    #[tokio::test]
    async fn landscape_ipad_rotates_springboard_overlays_without_rotating_app() {
        let d = crate::core::tests::test_daemon("ipad-overlay-turn");
        let mut g = d.inner.lock().await;
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: "IPAD-TEST".into(),
            name: "iPad".into(),
            product_type: "iPad11,1".into(),
            product_version: "27.0".into(),
        });
        d.observe_rotation(&mut g, Rotation::TopToLeft, crate::core::RotationSource::SpringBoard).await;
        let app_root = ictl_ax::Element {
            xc_type: 2,
            frame: Some((0.0, 0.0, 1024.0, 768.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let app_btn = ictl_ax::Element {
            parent: Some(0),
            xc_type: 9,
            label: "AppButton".into(),
            frame: Some((100.0, 200.0, 120.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        // Overlay button in portrait panel coords (x=100, y=50, w=80, h=40)
        let overlay_btn = ictl_ax::Element {
            xc_type: 9,
            label: "Allow Paste".into(),
            frame: Some((100.0, 50.0, 80.0, 40.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let snap = ictl_device::ax::AxScreen {
            app: vec![app_root, app_btn],
            app_complete: true,
            app_cutoff: None,
            overlays: vec![overlay_btn],
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 500,
            springboard_front: false,
            at: Instant::now(),
        };
        let tree = d.snapshot_tree(&mut g, &snap).await.unwrap();
        let app_el = tree.elements.iter().find(|e| e.label == "AppButton").unwrap();
        // App element stays in screen coordinates: center = (160, 222)
        assert_eq!(app_el.center, (160, 222));
        let overlay_el = tree.elements.iter().find(|e| e.label == "Allow Paste").unwrap();
        let expected = Rotation::TopToLeft.screen_rect(
            ictl_ui::Rect { x: 100.0, y: 50.0, w: 80.0, h: 40.0 },
            ScreenSize { width: 1024.0, height: 768.0 },
        );
        let expected_center =
            ((expected.x + expected.w / 2.0).round() as i64, (expected.y + expected.h / 2.0).round() as i64);
        assert_eq!(overlay_el.center, expected_center);
    }
}
