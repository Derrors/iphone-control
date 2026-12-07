//! Native app lifecycle (launch, terminate) and URL scheme resolution.

use super::super::*;

/// How long an app may take to come to the front
const LAUNCH_WAIT: Duration = Duration::from_secs(8);
/// How long a killed app's processes may take to be gone
const TERMINATE_WAIT: Duration = Duration::from_secs(2);

/// Quiet window counted from just before `launch_foreground` (via [`super::close_ax_and_leave`]) during which
/// `remoteAXService` stays closed before the first frontmost poll:
/// - Reopening at 250 ms while the outgoing app was still frontmost still reproduced a residual `axauditd` deadlock
///   (1/40 across 600–750 ms on iPhone16,2 iOS 27.2.1: 1/10 at 600 ms).
/// - At 600 ms, slower system apps (e.g. Music, Calendar, Clock cold starts) still kept the outgoing app frontmost
///   until up to ~841 ms (20/20 Music warm launches still saw the outgoing app at 600 ms), risking the same reopen
///   race.
/// - Waiting 900 ms covers those observed leave times (0/20 outgoing app on first poll for Music/Clock) while adding
///   only +35–72 ms median over 600 ms because [`LAUNCH_SETTLE`] is already 800 ms.
///
/// Kept separate from [`super::hid::HOME_ANIMATION`] (600 ms, governed by the Home animation). Slower third-party
/// apps that take longer than 900 ms to take the foreground fall back to [`crate::core::AxRestartCooldown`].
pub(super) const LAUNCH_QUIET: Duration = Duration::from_millis(900);
/// Poll interval after [`LAUNCH_QUIET`] while waiting for the launched app to reach the foreground
pub(super) const LAUNCH_POLL: Duration = Duration::from_millis(250);
/// The app's zoom-in takes about half a second; a tap during it is lost (the same as WDA's `LAUNCH_MIN`)
pub(super) const LAUNCH_SETTLE: Duration = Duration::from_millis(800);

/// Injectable operations for [`run_native_launch`] so unit tests pin `close_ax` before `launch_foreground` and
/// [`LAUNCH_QUIET`] before the first AX frontmost poll.
pub(super) trait NativeLaunchOps {
    fn close_ax(&mut self) -> impl std::future::Future<Output = ()>;
    fn launch_foreground(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn frontmost_bundle(&mut self) -> impl std::future::Future<Output = crate::error::Result<Option<String>>>;
    fn alert(&mut self) -> impl std::future::Future<Output = Option<String>>;
    fn now(&self) -> Instant;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
}

struct LaunchLeave<'a, Ops>(&'a mut Ops);

impl<Ops: NativeLaunchOps> super::LeaveOps for LaunchLeave<'_, Ops> {
    type Out = ();
    type Err = crate::error::Error;

    fn close_ax(&mut self) -> impl std::future::Future<Output = ()> {
        self.0.close_ax()
    }

    fn leave(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>> {
        self.0.launch_foreground()
    }

    fn now(&self) -> Instant {
        self.0.now()
    }

    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()> {
        self.0.sleep(dur)
    }
}

/// Core state machine for [`Daemon::native_launch`] (covers both `launch_app` and `open_url`):
/// closes `remoteAXService`, starts the foreground launch, and waits out [`LAUNCH_QUIET`] via
/// [`super::close_ax_and_leave`] before sending any AX poll so `axauditd` cannot deadlock on the suspending outgoing
/// app.
pub(super) async fn run_native_launch<Ops: NativeLaunchOps>(
    bundle_id: &str,
    mut ops: Ops,
) -> crate::error::Result<ictl_wda::Launch> {
    let t0 = ops.now();
    super::close_ax_and_leave(LAUNCH_QUIET, LaunchLeave(&mut ops)).await?;
    loop {
        // Poll foreground PID with a single-RTT FRONTMOST_APP request instead of a full 400+ element tree walk.
        let front = ops.frontmost_bundle().await?;
        let elapsed = ops.now().saturating_duration_since(t0);
        if front.as_deref() == Some(bundle_id) {
            if let Some(left) = LAUNCH_SETTLE.checked_sub(elapsed).filter(|d| !d.is_zero()) {
                ops.sleep(left).await;
            }
            if let Some(alert) = ops.alert().await {
                return Ok(ictl_wda::Launch::Blocked(alert));
            }
            return Ok(ictl_wda::Launch::Foreground);
        }
        if front.as_deref() == Some(ictl_wda::client::PRIVACY_SHEET) {
            return Ok(ictl_wda::Launch::Blocked(
                ictl_l10n::tr!(
                    "第一次打开时的隐私说明页(点「继续」或「接受并继续」后才进入 App)",
                    "the privacy notice shown on first launch (tap Continue or Accept & Continue to get into the app)"
                )
                .into(),
            ));
        }
        if elapsed >= Duration::from_secs(1)
            && let Some(alert) = ops.alert().await
        {
            return Ok(ictl_wda::Launch::Blocked(alert));
        }
        if elapsed >= LAUNCH_WAIT {
            if let Some(alert) = ops.alert().await {
                return Ok(ictl_wda::Launch::Blocked(alert));
            }
            return Ok(ictl_wda::Launch::Slow);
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

impl NativeLaunchOps for DaemonNativeLaunchOps<'_> {
    async fn close_ax(&mut self) {
        self.daemon.close_ax(self.g).await;
    }

    async fn launch_foreground(&mut self) -> crate::error::Result<()> {
        self.daemon.ensure_tunnel(self.g, &self.device).await?.launch_foreground(self.bundle_id, self.url).await?;
        Ok(())
    }

    async fn frontmost_bundle(&mut self) -> crate::error::Result<Option<String>> {
        let pid = self.daemon.native_frontmost_pid(self.g).await?;
        Ok(self.daemon.bundle_of_pid(self.g, pid).await.ok())
    }

    async fn alert(&mut self) -> Option<String> {
        self.daemon.native_alert(self.g).await.ok().and_then(|(_, alert)| alert)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

impl Daemon {
    /// Launches `bundle_id` in front (with `url`, the link for it to open) and waits for it to be there
    pub(crate) async fn native_launch(
        &self,
        g: &mut Inner,
        bundle_id: &str,
        url: Option<&str>,
    ) -> crate::error::Result<ictl_wda::Launch> {
        let device = g.conn.device.clone().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        run_native_launch(bundle_id, DaemonNativeLaunchOps { daemon: self, g, device, bundle_id, url }).await
    }

    /// Ends `bundle_id`'s process (SIGKILL through CoreDevice); Ok(false) when it wasn't running
    pub(crate) async fn native_terminate(&self, g: &mut Inner, bundle_id: &str) -> crate::error::Result<bool> {
        let device = g.conn.device.clone().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        let procs = self.ensure_tunnel(g, &device).await?.processes().await?;
        let mut apps = self.list_apps(g, false).await?;
        apps.extend(self.list_apps(g, true).await?);
        let pids: Vec<u64> = procs
            .iter()
            .filter(|(_, exe)| apps::bundle_of_process(exe, &apps).as_deref() == Some(bundle_id))
            .map(|(p, _)| *p)
            .collect();
        for pid in &pids {
            self.ensure_tunnel(g, &device).await?.signal(*pid, 9).await?;
            // the frontmost-app cache must not name a pid that may be reused
            g.dev.bundles.remove(*pid as i64);
        }
        // gone before this says so: a launch right after one killed failed with «The process identifier of the
        // launched application could not be determined. It may have already terminated.»
        let deadline = Instant::now() + TERMINATE_WAIT;
        while !pids.is_empty() && Instant::now() < deadline {
            let procs = self.ensure_tunnel(g, &device).await?.processes().await?;
            if !procs.iter().any(|(p, _)| pids.contains(p)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(!pids.is_empty())
    }

    /// The app that opens `url`
    pub(crate) async fn native_app_for_url(&self, g: &mut Inner, url: &str) -> crate::error::Result<String> {
        let mut apps = self.list_apps(g, false).await?;
        apps.extend(self.list_apps(g, true).await?);
        apps::app_for_url(url, &apps)
            .ok_or_else(|| ictl_l10n::trf!("手机上没有 App 能打开 {url}", "No app on the phone opens {url}").into())
    }
}
