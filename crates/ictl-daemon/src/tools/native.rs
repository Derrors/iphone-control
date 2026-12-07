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

pub(crate) use ax::AX_WAIT;

/// See [`IosBackend::drives_natively`]
fn native_for(backend: IosBackend, info: Option<&DeviceInfo>) -> bool {
    backend.drives_natively(info)
}

/// Operations for [`close_ax_and_leave`]: close the open `remoteAXService` session before running a leave action
/// (`Home`, bottom-edge swipe-up, `launch_app`, `open_url`), then wait out any `quiet` window before AX may reopen.
pub(super) trait LeaveOps {
    type Out;
    type Err;
    fn close_ax(&mut self) -> impl std::future::Future<Output = ()>;
    fn leave(&mut self) -> impl std::future::Future<Output = std::result::Result<Self::Out, Self::Err>>;
    fn now(&self) -> Instant;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
}

/// Closes `remoteAXService` right before a leave action so `axauditd` cannot start or continue an automatic
/// `treeDump` while the outgoing app is suspending, performs `leave`, and waits until `quiet` has elapsed from the
/// leave action before returning so the caller does not reopen AX prematurely.
pub(super) async fn close_ax_and_leave<Ops: LeaveOps>(
    quiet: Duration,
    mut ops: Ops,
) -> std::result::Result<Ops::Out, Ops::Err> {
    ops.close_ax().await;
    let started = ops.now();
    let out = ops.leave().await?;
    if let Some(left) = quiet.checked_sub(ops.now().saturating_duration_since(started)).filter(|d| !d.is_zero()) {
        ops.sleep(left).await;
    }
    Ok(out)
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
}
