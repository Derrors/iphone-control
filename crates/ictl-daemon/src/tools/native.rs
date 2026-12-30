//! Native control of iOS 27 and later, without WebDriverAgent (`ICTL_IOS_BACKEND`, docs/dev/ios27-native.md):
//! the screen through remoteAXService (`ictl_ax`, made into the element tree WDA's `/source` gives), touches,
//! keys and Home through HID, text through the pasteboard, apps and links through CoreDevice AppService, the lock
//! state through lockdown.
//!
//! The tools keep their WDA code; where WDA isn't there they come here when [`Daemon::native`] says so.

mod app;
mod ax;
mod hid;
mod unlock;

#[cfg(test)]
mod tests;

use ictl_device::DeviceInfo;

use super::observe;
use super::*;
use crate::config::IosBackend;

pub(super) use app::{AlertProbe, LaunchOutcome};
#[cfg(test)]
pub(super) use app::{NativeLaunchOps, resolve_app_for_url_with, run_native_launch, terminate_pids_for_bundle};
#[cfg(test)]
pub(in crate::tools) use ax::AxRetryErr;
pub(crate) use ax::display_size_to_record;
#[cfg(test)]
pub(super) use ax::{apply_ax_completeness, resolve_bundle_for_exe};
pub(super) use hid::takes_typing;
#[cfg(test)]
pub(super) use hid::{NativePasteOps, PastePromptCheck, run_native_fill_secret_paste};

/// See [`IosBackend::drives_natively`]
fn native_for(backend: IosBackend, info: Option<&DeviceInfo>) -> bool {
    backend.drives_natively(info)
}

/// Shared leave operations for [`close_ax_and_leave`]: close the open `remoteAXService` session before a leave action
/// (`Home`, bottom-edge swipe-up, `launch_app`, `open_url`) and wait out the post-leave quiet window before AX may
/// reopen.
pub(super) trait LeaveOps {
    fn close_ax(&mut self) -> impl std::future::Future<Output = ()>;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
}

/// Closes `remoteAXService` right before a leave action so `axauditd` cannot start or continue an automatic
/// `treeDump` while the outgoing app is suspending, performs `leave`, and waits out the full `quiet` window **after**
/// `leave` returns before AX may reopen. Counting `quiet` from after `leave` guarantees slow tunnel or service
/// reconnects inside `leave` (after a tunnel drop, idle expiry, or slow Wi-Fi) cannot eat the quiet window and trigger
/// a premature AX poll while the outgoing app is still frontmost.
pub(super) async fn close_ax_and_leave<Ops, Out, Err, F>(
    quiet: Duration,
    ops: &mut Ops,
    leave: F,
) -> std::result::Result<Out, Err>
where
    Ops: LeaveOps,
    F: AsyncFnOnce(&mut Ops) -> std::result::Result<Out, Err>,
{
    ops.close_ax().await;
    let out = leave(ops).await?;
    ops.sleep(quiet).await;
    Ok(out)
}

/// Whether a CoreDevice tunnel operation error indicates the userspace tunnel itself is dead or (when
/// `include_timeout` is true) stalled and should be dropped and rebuilt.
///
/// Explicitly excludes [`ictl_device::DeviceError::AxUnanswered`] / [`ictl_device::DeviceError::AxEmpty`] (which
/// belong to `axauditd` on the phone) and single-stream peer resets (`ConnectionReset`, `"stream closed"`).
pub(super) fn tunnel_needs_rebuild<T>(r: &ictl_device::Result<T>, include_timeout: bool) -> bool {
    match r {
        Err(e) if e.is_tunnel_closed() => true,
        Err(ictl_device::DeviceError::Timeout(_)) => include_timeout,
        _ => false,
    }
}

/// Injectable operations for [`run_tunnel_retry`] so unit tests can drive dead-tunnel rebuild and timeout-retry gating.
pub(super) trait TunnelRetryOps<Out> {
    fn attempt(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>;
    fn drop_tunnel(&mut self) -> impl std::future::Future<Output = ()>;
}

/// Core retry state machine for CoreDevice tunnel calls (`processes`, `launch_foreground`, `signal`):
/// - [`ictl_device::DeviceError::is_tunnel_closed`]: drops the dead tunnel, rebuilds once, and retries.
/// - [`ictl_device::DeviceError::Timeout`]: always drops the stalled tunnel so later calls start fresh; retries once
///   only when `retry_timeout` is true (read-only queries such as `processes`).
/// - All other errors (device refusal, single-stream reset, tunnel-open failure): returned untouched without dropping.
pub(super) async fn run_tunnel_retry<Out, Ops: TunnelRetryOps<Out>>(
    retry_timeout: bool,
    mut ops: Ops,
) -> ictl_device::Result<Out> {
    let mut rebuilt = false;
    loop {
        let r = match ops.attempt().await {
            Ok(r) => r,
            Err(e) => return Err(e),
        };
        if tunnel_needs_rebuild(&r, true) {
            ops.drop_tunnel().await;
            let may_retry = tunnel_needs_rebuild(&r, retry_timeout);
            if may_retry && !std::mem::replace(&mut rebuilt, true) {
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
        return r;
    }
}

trait TunnelCall {
    type Out;
    fn run<'t>(
        &'t mut self,
        t: &'t mut Tunnel,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't;
}

struct DaemonTunnelRetryOps<'a, C> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    device: &'a ictl_device::Device,
    call: C,
}

impl<C: TunnelCall> TunnelRetryOps<C::Out> for DaemonTunnelRetryOps<'_, C> {
    async fn attempt(&mut self) -> std::result::Result<ictl_device::Result<C::Out>, ictl_device::DeviceError> {
        let t = self.daemon.ensure_tunnel(self.g, self.device).await?;
        Ok(self.call.run(t).await)
    }

    async fn drop_tunnel(&mut self) {
        self.daemon.drop_tunnel(self.g).await;
    }
}

struct ProcessesCall;

impl TunnelCall for ProcessesCall {
    type Out = Vec<(u64, String)>;
    fn run<'t>(
        &'t mut self,
        t: &'t mut Tunnel,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        t.processes()
    }
}

struct LaunchForegroundCall<'a> {
    bundle_id: &'a str,
    url: Option<&'a str>,
}

impl TunnelCall for LaunchForegroundCall<'_> {
    type Out = u64;
    fn run<'t>(
        &'t mut self,
        t: &'t mut Tunnel,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        t.launch_foreground(self.bundle_id, self.url)
    }
}

struct SignalCall {
    pid: u64,
    signal: u32,
}

impl TunnelCall for SignalCall {
    type Out = ();
    fn run<'t>(
        &'t mut self,
        t: &'t mut Tunnel,
    ) -> impl std::future::Future<Output = ictl_device::Result<Self::Out>> + 't {
        t.signal(self.pid, self.signal)
    }
}

impl Daemon {
    /// The current phone is driven natively (no WDA): see [`native_for`]
    pub(crate) fn native(&self, g: &Inner) -> bool {
        native_for(self.cfg.ios_backend, g.conn.info.as_ref())
    }

    /// Closes the cached `remoteAXService` session if a tunnel is open, without tearing down the tunnel itself.
    pub(crate) async fn close_ax(&self, g: &mut Inner) {
        if let Some(t) = g.session.tunnel.as_mut() {
            t.close_ax().await;
        }
    }

    async fn with_tunnel_retry<C: TunnelCall>(
        &self,
        g: &mut Inner,
        device: &ictl_device::Device,
        retry_timeout: bool,
        call: C,
    ) -> ictl_device::Result<C::Out> {
        run_tunnel_retry(retry_timeout, DaemonTunnelRetryOps { daemon: self, g, device, call }).await
    }

    /// Lists running processes via CoreDevice AppService, rebuilding the tunnel once on dead tunnel or timeout.
    pub(super) async fn tunnel_processes(
        &self,
        g: &mut Inner,
        device: &ictl_device::Device,
    ) -> ictl_device::Result<Vec<(u64, String)>> {
        self.with_tunnel_retry(g, device, true, ProcessesCall).await
    }

    /// Launches an app in front via CoreDevice AppService, rebuilding the tunnel once if the userspace tunnel had died
    /// (and dropping a timed-out tunnel without blindly replaying the launch).
    ///
    /// Trade-off when `url` is `Some`: `TunnelClosed` retries once even for URL opens. In practice a dead `jktcp`
    /// adapter fails on write/connect before any bytes leave the host (e.g. first launch after Wi-Fi sleep); a
    /// mid-RPC tunnel tear-down could theoretically deliver the URL twice, which is acceptable compared to failing the
    /// wake-up launch, while `Timeout` drops the tunnel without retrying.
    pub(super) async fn tunnel_launch_foreground(
        &self,
        g: &mut Inner,
        device: &ictl_device::Device,
        bundle_id: &str,
        url: Option<&str>,
    ) -> ictl_device::Result<u64> {
        self.with_tunnel_retry(g, device, false, LaunchForegroundCall { bundle_id, url }).await
    }

    /// Sends a signal to `pid` via CoreDevice AppService, rebuilding the tunnel once if the userspace tunnel had died
    /// (and dropping a timed-out tunnel without blindly replaying the signal).
    pub(super) async fn tunnel_signal(
        &self,
        g: &mut Inner,
        device: &ictl_device::Device,
        pid: u64,
        signal: u32,
    ) -> ictl_device::Result<()> {
        self.with_tunnel_retry(g, device, false, SignalCall { pid, signal }).await
    }
}
