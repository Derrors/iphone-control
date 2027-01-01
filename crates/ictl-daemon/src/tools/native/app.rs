//! Native app lifecycle (launch, terminate) and URL scheme resolution.

use super::super::*;

/// How long an app may take to come to the front
const LAUNCH_WAIT: Duration = Duration::from_secs(8);
/// How long a killed app's processes may take to be gone
const TERMINATE_WAIT: Duration = Duration::from_secs(2);

/// Quiet window waited **after** `launch_foreground` returns (via [`super::close_ax_and_leave`]) during which
/// `remoteAXService` stays closed before the first frontmost poll:
/// - Reopening at 250 ms while the outgoing app was still frontmost still reproduced a residual `axauditd` deadlock
///   (1/40 across 600–750 ms on iPhone16,2 iOS 27.2.1: 1/10 at 600 ms).
/// - At 600 ms, slower system apps (e.g. Music, Calendar, Clock cold starts) still kept the outgoing app frontmost
///   until up to ~841 ms from request start (with `launch_foreground` RPC itself taking at least ~34 ms, ~807 ms
///   after return; 20/20 Music warm launches still saw the outgoing app at 600 ms).
/// - Waiting 860 ms after `launch_foreground` returns covers those observed leave times (~900 ms total on fast USB)
///   even if tunnel or `app_service` reconnects make `launch_foreground` itself slow, and also subsumes the app's
///   ~0.5 s zoom-in animation during which a tap is lost (previously a separate 800 ms settle floor, same as WDA's
///   `LAUNCH_MIN`).
///
/// Kept separate from [`super::hid::HOME_ANIMATION`] (600 ms, governed by the Home animation). Slower third-party
/// apps that take longer than 860 ms after launch returns to take the foreground fall back to
/// [`crate::core::AxRestartCooldown`].
pub(super) const LAUNCH_QUIET: Duration = Duration::from_millis(860);
/// Poll interval after [`LAUNCH_QUIET`] while waiting for the launched app to reach the foreground
pub(super) const LAUNCH_POLL: Duration = Duration::from_millis(250);

/// Result of probing system alerts during launch short-circuit or post-launch verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct AlertProbe {
    pub(in crate::tools) alert: Option<String>,
    /// True only when the alert probe succeeded with complete overlay/tree coverage so MCP may skip a redundant
    /// `Request::AlertCheck`.
    pub(in crate::tools) complete: bool,
}

/// Outcome of launching an app or URL, carrying whether a complete post-launch alert check confirmed no blocking alert.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::tools) struct LaunchOutcome {
    pub(in crate::tools) launch: ictl_wda::Launch,
    pub(in crate::tools) alert_checked: bool,
}

/// Injectable operations for [`run_native_launch`] so unit tests pin `close_ax` before `launch_foreground`,
/// [`LAUNCH_QUIET`] after `launch_foreground` returns before the first AX frontmost poll, `launched_pid` direct
/// matching, and complete-alert-only `alert_checked` propagation.
pub(in crate::tools) trait NativeLaunchOps: super::LeaveOps {
    /// Starts the target app in the foreground and returns its PID (`0` when unknown).
    fn launch_foreground(&mut self) -> impl std::future::Future<Output = crate::error::Result<u64>>;
    /// Single-RTT AX query returning the current foreground process ID.
    fn frontmost_pid(&mut self) -> impl std::future::Future<Output = crate::error::Result<i64>>;
    /// Caches `pid -> bundle_id` once `frontmost_pid()` matches `launched_pid`.
    fn record_bundle_pid(&mut self, pid: i64, bundle_id: &str);
    /// Resolves a non-matching foreground PID to its bundle ID (e.g. outgoing app, `PRIVACY_SHEET`, or URL redirect).
    fn bundle_of_pid(&mut self, pid: i64) -> impl std::future::Future<Output = Option<String>>;
    /// Probes system alerts, distinguishing query errors and incomplete overlays from a verified clean screen.
    fn alert(&mut self) -> impl std::future::Future<Output = crate::error::Result<AlertProbe>>;
    fn now(&self) -> Instant;
    /// Daemon shutdown under way (SIGTERM/SIGINT): the launch was already sent, so the wait for the app to reach the
    /// foreground is cut short rather than kept up to [`LAUNCH_WAIT`] (8 s).
    fn shutting_down(&self) -> bool {
        false
    }
}

async fn finish_native_launch<Ops: NativeLaunchOps>(ops: &mut Ops, launch: ictl_wda::Launch) -> LaunchOutcome {
    match ops.alert().await {
        Ok(AlertProbe { alert: Some(alert), .. }) => {
            LaunchOutcome { launch: ictl_wda::Launch::Blocked(alert), alert_checked: false }
        }
        Ok(AlertProbe { alert: None, complete }) => LaunchOutcome { launch, alert_checked: complete },
        Err(e) => {
            tracing::debug!("post-launch alert check failed: {e}");
            LaunchOutcome { launch, alert_checked: false }
        }
    }
}

/// Core state machine for [`Daemon::native_launch`] (covers both `launch_app` and `open_url`):
/// closes `remoteAXService`, starts the foreground launch, and waits out [`LAUNCH_QUIET`] after launch returns via
/// [`super::close_ax_and_leave`] before sending any AX poll so `axauditd` cannot deadlock on the suspending outgoing
/// app. Matches the returned `launched_pid` directly against `frontmost_pid` before falling back to process/app list
/// lookup.
pub(in crate::tools) async fn run_native_launch<Ops: NativeLaunchOps>(
    bundle_id: &str,
    mut ops: Ops,
) -> crate::error::Result<LaunchOutcome> {
    let t0 = ops.now();
    let launched_pid = super::close_ax_and_leave(LAUNCH_QUIET, &mut ops, async |o| o.launch_foreground().await).await?;
    let launched_pid = i64::try_from(launched_pid).ok().filter(|&p| p > 0);
    loop {
        // daemon stopping: the launch RPC was already sent; report what is known now (`Slow` keeps the client's
        // "check with a screenshot" wording and the launch is not repeated)
        if ops.shutting_down() {
            return Ok(LaunchOutcome { launch: ictl_wda::Launch::Slow, alert_checked: false });
        }
        // Poll foreground PID with a single-RTT FRONTMOST_APP request instead of a full 400+ element tree walk.
        let front_pid = ops.frontmost_pid().await?;
        let elapsed = ops.now().saturating_duration_since(t0);
        if launched_pid == Some(front_pid) {
            ops.record_bundle_pid(front_pid, bundle_id);
            return Ok(finish_native_launch(&mut ops, ictl_wda::Launch::Foreground).await);
        }
        let front = ops.bundle_of_pid(front_pid).await;
        if front.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(bundle_id)) {
            return Ok(finish_native_launch(&mut ops, ictl_wda::Launch::Foreground).await);
        }
        if front.as_deref() == Some(ictl_wda::client::PRIVACY_SHEET) {
            return Ok(LaunchOutcome {
                launch: ictl_wda::Launch::Blocked(
                    ictl_l10n::tr!(
                        "第一次打开时的隐私说明页(点「继续」或「接受并继续」后才进入 App)",
                        "the privacy notice shown on first launch (tap Continue or Accept & Continue to get into the app)"
                    )
                    .into(),
                ),
                alert_checked: false,
            });
        }
        if elapsed >= LAUNCH_WAIT {
            return Ok(finish_native_launch(&mut ops, ictl_wda::Launch::Slow).await);
        }
        if elapsed >= Duration::from_secs(1)
            && let Ok(AlertProbe { alert: Some(alert), .. }) = ops.alert().await
        {
            return Ok(LaunchOutcome { launch: ictl_wda::Launch::Blocked(alert), alert_checked: false });
        }
        ops.sleep(LAUNCH_POLL).await;
    }
}

struct DaemonNativeLaunchOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    device: ictl_device::Device,
    bundle_id: &'a str,
    url: Option<&'a str>,
}

impl super::LeaveOps for DaemonNativeLaunchOps<'_> {
    async fn close_ax(&mut self) {
        self.daemon.close_ax(self.g).await;
    }

    async fn sleep(&mut self, dur: Duration) {
        self.daemon.sleep_until_shutdown(dur).await;
    }
}

impl NativeLaunchOps for DaemonNativeLaunchOps<'_> {
    async fn launch_foreground(&mut self) -> crate::error::Result<u64> {
        Ok(self.daemon.tunnel_launch_foreground(self.g, &self.device, self.bundle_id, self.url).await?)
    }

    async fn frontmost_pid(&mut self) -> crate::error::Result<i64> {
        self.daemon.native_frontmost_pid(self.g).await
    }

    fn record_bundle_pid(&mut self, pid: i64, bundle_id: &str) {
        self.g.dev.bundles.insert(pid, bundle_id.to_owned());
    }

    async fn bundle_of_pid(&mut self, pid: i64) -> Option<String> {
        self.daemon.bundle_of_pid(self.g, pid).await.ok()
    }

    async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
        let r = self.daemon.native_alert_report(self.g).await?;
        Ok(AlertProbe { alert: r.alert, complete: r.complete })
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn shutting_down(&self) -> bool {
        self.daemon.shutting_down()
    }
}

/// Resolves the app that opens `url`: `http`/`https` returns Safari with 0 RPCs; invalid/scheme-less URLs fail with
/// 0 RPCs; otherwise checks User apps first and lazily fetches System apps only on a miss.
pub(in crate::tools) async fn resolve_app_for_url_with<F>(
    dev: &mut crate::core::PerDevice,
    url: &str,
    mut fetch_apps: F,
) -> crate::error::Result<String>
where
    F: AsyncFnMut(bool) -> crate::error::Result<Vec<ictl_device::AppInfo>>,
{
    let err = || -> crate::error::Error {
        ictl_l10n::trf!("手机上没有 App 能打开 {url}", "No app on the phone opens {url}").into()
    };
    if apps::url_scheme(url).is_none() {
        return Err(err());
    }
    if let Some(b) = apps::app_for_url(url, std::iter::empty()) {
        return Ok(b);
    }
    let user = dev.ensure_apps(false, &mut fetch_apps).await?;
    if let Some(b) = apps::app_for_url(url, user) {
        return Ok(b);
    }
    let system = dev.ensure_apps(true, &mut fetch_apps).await?;
    apps::app_for_url(url, system).ok_or_else(err)
}

/// Finds running PIDs belonging to `bundle_id` without fetching System apps when `bundle_id` is SpringBoard or already
/// present in the User apps bucket (even if the User app is currently stopped).
pub(in crate::tools) async fn terminate_pids_for_bundle<F>(
    dev: &mut crate::core::PerDevice,
    procs: &[(u64, String)],
    bundle_id: &str,
    mut fetch_apps: F,
) -> crate::error::Result<Vec<u64>>
where
    F: AsyncFnMut(bool) -> crate::error::Result<Vec<ictl_device::AppInfo>>,
{
    if procs.is_empty() {
        return Ok(Vec::new());
    }
    if bundle_id == "com.apple.springboard" {
        return Ok(procs
            .iter()
            .filter(|(_, exe)| apps::bundle_of_process(exe, std::iter::empty()).as_deref() == Some(bundle_id))
            .map(|(p, _)| *p)
            .collect());
    }
    let user = dev.ensure_apps(false, &mut fetch_apps).await?;
    if user.iter().any(|a| a.bundle_id == bundle_id) {
        return Ok(procs
            .iter()
            .filter(|(_, exe)| apps::bundle_of_process(exe, user).as_deref() == Some(bundle_id))
            .map(|(p, _)| *p)
            .collect());
    }
    dev.ensure_apps(true, &mut fetch_apps).await?;
    let user = dev.cached_apps(false).unwrap_or(&[]);
    let system = dev.cached_apps(true).unwrap_or(&[]);
    Ok(procs
        .iter()
        .filter(|(_, exe)| apps::bundle_of_process(exe, user.iter().chain(system.iter())).as_deref() == Some(bundle_id))
        .map(|(p, _)| *p)
        .collect())
}

/// What [`wait_for_exit`] asks the phone: which of the processes to end are still there
trait ExitOps {
    fn still_running(&mut self, pids: &[u64]) -> impl std::future::Future<Output = crate::error::Result<bool>>;
}

/// Waits until every pid in `pids` has left the process list, at most until `deadline`: `Ok(true)` only once its
/// disappearance was seen, `Ok(false)` when the deadline passed first, `Err` when the phone couldn't be asked
async fn wait_for_exit<Ops: ExitOps>(ops: &mut Ops, pids: &[u64], deadline: Instant) -> crate::error::Result<bool> {
    loop {
        if !ops.still_running(pids).await? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct DaemonExitOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    device: ictl_device::Device,
}

impl ExitOps for DaemonExitOps<'_> {
    async fn still_running(&mut self, pids: &[u64]) -> crate::error::Result<bool> {
        let procs = self.daemon.tunnel_processes(self.g, &self.device).await?;
        Ok(procs.iter().any(|(p, _)| pids.contains(p)))
    }
}

impl Daemon {
    /// Launches `bundle_id` in front (with `url`, the link for it to open) and waits for it to be there
    pub(in crate::tools) async fn native_launch(
        &self,
        g: &mut Inner,
        bundle_id: &str,
        url: Option<&str>,
    ) -> crate::error::Result<LaunchOutcome> {
        let device = g
            .conn
            .device()
            .cloned()
            .ok_or_else(|| Error::preflight(ictl_l10n::tr!("手机未连接", "Phone not connected")))?;
        run_native_launch(bundle_id, DaemonNativeLaunchOps { daemon: self, g, device, bundle_id, url }).await
    }

    /// Ends `bundle_id`'s process (SIGKILL through CoreDevice); Ok(false) when it wasn't running, Err when the signal
    /// went out but a process was still listed at [`TERMINATE_WAIT`] (its exit is unconfirmed)
    pub(crate) async fn native_terminate(&self, g: &mut Inner, bundle_id: &str) -> crate::error::Result<bool> {
        let device = g
            .conn
            .device()
            .cloned()
            .ok_or_else(|| Error::preflight(ictl_l10n::tr!("手机未连接", "Phone not connected")))?;
        let procs = self.tunnel_processes(g, &device).await.map_err(Error::preflight)?;
        let pids = terminate_pids_for_bundle(&mut g.dev, &procs, bundle_id, async |include_system| {
            Ok(device.list_apps(include_system).await?)
        })
        .await
        .map_err(Error::preflight)?;
        for pid in &pids {
            self.tunnel_signal(g, &device, *pid, 9).await?;
            // the frontmost-app cache must not name a pid that may be reused
            g.dev.bundles.remove(*pid as i64);
        }
        if pids.is_empty() {
            return Ok(false);
        }
        // gone before this says so: a launch right after one killed failed with «The process identifier of the
        // launched application could not be determined. It may have already terminated.»
        let mut ops = DaemonExitOps { daemon: self, g, device };
        if wait_for_exit(&mut ops, &pids, Instant::now() + TERMINATE_WAIT).await? {
            return Ok(true);
        }
        let listed: Vec<String> = pids.iter().map(u64::to_string).collect();
        Err(Error::action(
            Delivery::Unknown,
            FailureStage::Send,
            ictl_l10n::trf!(
                "已向 {bundle_id} 的进程 {} 发送结束信号，但进程没有在 {} 秒内消失（未确认已结束）；截图确认后再操作",
                "Sent the end signal to {bundle_id}'s process {}, but it didn't go away within {} s (its exit is unconfirmed); check with a screenshot before going on",
                listed.join(", "),
                TERMINATE_WAIT.as_secs()
            ),
        ))
    }

    /// The app that opens `url`
    pub(crate) async fn native_app_for_url(&self, g: &mut Inner, url: &str) -> crate::error::Result<String> {
        let device = g.conn.device().cloned();
        resolve_app_for_url_with(&mut g.dev, url, async |include_system| {
            let device = device.as_ref().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
            Ok(device.list_apps(include_system).await?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Alive(bool);

    impl ExitOps for Alive {
        async fn still_running(&mut self, pids: &[u64]) -> crate::error::Result<bool> {
            Ok(self.0 && !pids.is_empty())
        }
    }

    /// `02.3`: a process still in the list when the wait runs out is not reported as ended, only one seen gone is
    #[tokio::test]
    async fn a_process_that_outlives_the_deadline_is_not_reported_ended() {
        let deadline = Instant::now() + Duration::from_millis(20);
        assert!(
            !wait_for_exit(&mut Alive(true), &[700], deadline).await.unwrap(),
            "a process still listed at the deadline must not count as ended"
        );
        assert!(Instant::now() >= deadline, "the whole wait is used before giving up");
        assert!(wait_for_exit(&mut Alive(false), &[700], Instant::now()).await.unwrap());
    }
}
