//! Coupled device-attachment and lease-ownership state transitions for [`crate::core::Inner`].
//!
//! This is intentionally a leaf module with no submodules: [`ConnectionState::device`] and [`ConnectionState::lease`]
//! are private here so no other module in `ictl-daemon` can mutate them without also keeping
//! [`crate::admission::Gate`] generations/holds, stream revocations, [`ictl_tasks::Tasks`] observation boundaries,
//! and Wi-Fi transport teardown in sync.
//!
//! Two non-cloneable compile-time witness tokens enforce the cross-struct invariants:
//! - [`GateAdvanceToken`] is constructible only inside this module and required by
//!   [`crate::admission::Gate::advance`] and [`crate::admission::Gate::advance_attachment`], so gate generations
//!   cannot advance behind [`ConnectionState`]'s back.
//! - [`AttachmentBoundary`] is returned by [`ConnectionState::mark_boundary`] and consumed by
//!   [`ConnectionState::replace_device`] / [`ConnectionState::clear_device`], allowing callers like `attach` and
//!   `drain_old` to keep the previous [`Device`] alive across `forget_device().await` (for pasteboard restoration)
//!   while proving at compile time that boundary invalidation has already occurred before the device handle changes.

use std::collections::HashMap;
use std::time::Instant;

use ictl_device::{Device, DeviceInfo, Endpoint, Link};

use crate::admission::{Gate, ShutdownWitness};
use crate::machine::DeviceState;

/// Compile-time capability token constructible only inside `core::conn`, required by
/// [`Gate::advance`] and [`Gate::advance_attachment`].
pub(crate) struct GateAdvanceToken(());

/// Compile-time proof that an attachment boundary (`connected_at`, `handoff_backoff`,
/// [`Gate::advance_attachment`], [`Gate::revoke_streams`], and [`ictl_tasks::Tasks::connection_changed`])
/// has been recorded for the transition currently in progress.
pub(crate) struct AttachmentBoundary(());

/// Controlled device attachment, link inventory, lease, handoff, and offline grace tracking.
///
/// Only the ownership/attachment fields coupled to [`Gate`] (`device`, `lease`) are private;
/// all other fields remain `pub` for direct access inside `ictl-daemon`.
pub(crate) struct ConnectionState {
    pub state: DeviceState,
    pub state_reason: Option<&'static str>,
    device: Option<Device>,
    pub info: Option<DeviceInfo>,
    /// 最近一轮巡检时 USB 上接着的全部设备
    pub connected: Vec<Endpoint>,
    /// usbmuxd Listen generation under which the current USB attachment was selected.
    pub usb_mux_generation: u64,
    pub links: HashMap<String, Vec<Link>>,
    /// The previous attachment while waiting for this phone to reappear.
    pub missing: Option<crate::devices::Missing>,
    pub handoff: Option<Link>,
    /// Next retry deadline and consecutive timeout count after [`crate::core::Daemon::drain_for_handoff`] timed out
    /// waiting on in-flight short work, preventing back-to-back 5 s gate closures and stream revocations.
    pub handoff_backoff: Option<(Instant, u32)>,
    pub offline_wifi: bool,
    /// Wall-clock timestamp when the current attachment became ready (used for doctor's sustained Wi-Fi duration check).
    pub connected_at: Instant,
    /// The lease of the device this instance controls or is to control (docs/dev/multi-instance-plan.md 4.1)
    lease: Option<crate::lease::Lease>,
    /// 每次 USB 接入的设备信息；字段不齐时限制重试频率
    pub infos: HashMap<String, crate::devices::CachedInfo>,
    /// 连续列不出设备的次数（usbmuxd 抖一下不立刻当成离线）
    pub list_errors: u32,
    pub offline_since: Option<Instant>,
    /// The device that went offline, for the notification once it has been gone long enough (its details are gone)
    pub offline_target: Option<crate::notify::Target>,
}

impl ConnectionState {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            state: DeviceState::Absent,
            state_reason: None,
            device: None,
            info: None,
            connected: Vec::new(),
            usb_mux_generation: 0,
            links: HashMap::new(),
            missing: None,
            handoff: None,
            handoff_backoff: None,
            offline_wifi: false,
            connected_at: now,
            lease: None,
            infos: HashMap::new(),
            list_errors: 0,
            offline_since: Some(now),
            offline_target: None,
        }
    }

    /// Currently attached controlled device handle, if any.
    pub(crate) fn device(&self) -> Option<&Device> {
        self.device.as_ref()
    }

    /// Currently held device lease, if any.
    pub(crate) fn lease(&self) -> Option<&crate::lease::Lease> {
        self.lease.as_ref()
    }

    /// Updates the holder hint recorded inside the active lease file without exposing `&mut Lease`.
    pub(crate) fn describe_lease(&mut self, holder: crate::lease::Holder) {
        if let Some(l) = self.lease.as_mut()
            && let Err(e) = l.describe(holder)
        {
            tracing::debug!("describing the lease of {} failed: {e}", l.udid());
        }
    }

    /// Installs `lease` in place of any previously held lease, revoking streams if an earlier lease was replaced
    /// and advancing [`Gate`]'s lease & attachment generations with the new lease's [`crate::lease::Hold`].
    ///
    /// Returns `(previous_lease, new_attachment_generation)`.
    pub(crate) fn take_lease(&mut self, lease: crate::lease::Lease, gate: &Gate) -> (Option<crate::lease::Lease>, u64) {
        let hold = lease.hold();
        let old = self.lease.replace(lease);
        if old.is_some() {
            gate.revoke_streams();
        }
        let generation = gate.advance(Some(hold), GateAdvanceToken(()));
        (old, generation)
    }

    /// Releases the currently held lease (if any), revoking active streams and advancing [`Gate`] with `Hold = None`.
    ///
    /// Strict no-op (does not revoke streams or advance generations) when no lease is held.
    pub(crate) fn release_lease(&mut self, gate: &Gate) -> Option<crate::lease::Lease> {
        let old = self.lease.take()?;
        gate.revoke_streams();
        gate.advance(None, GateAdvanceToken(()));
        Some(old)
    }

    /// Extracts the active lease during daemon shutdown so the caller can `std::mem::forget` it
    /// (keeping the kernel `flock` alive for any detached blocking re-sign thread until process exit).
    ///
    /// Requires a [`ShutdownWitness`] from [`Gate::close_for_shutdown`] rather than a runtime `assert!`,
    /// guaranteeing zero panic risk on the shutdown path.
    pub(crate) fn take_lease_for_shutdown(&mut self, _shutdown: ShutdownWitness) -> Option<crate::lease::Lease> {
        self.lease.take()
    }

    /// Records an attachment boundary: refreshes `connected_at`, clears `handoff_backoff`, advances the gate's
    /// attachment generation, revokes active streams, and marks any active task on `udid` for re-observation.
    ///
    /// Returns an [`AttachmentBoundary`] token authorizing subsequent [`Self::replace_device`] or
    /// [`Self::clear_device`]. Callers such as `Round::Waiting` may discard the token when keeping the device
    /// handle alive across a brief wireless sleep window.
    pub(crate) fn mark_boundary(&mut self, udid: &str, gate: &Gate, tasks: &ictl_tasks::Tasks) -> AttachmentBoundary {
        self.connected_at = Instant::now();
        self.handoff_backoff = None;
        gate.advance_attachment(GateAdvanceToken(()));
        gate.revoke_streams();
        tasks.connection_changed(udid);
        AttachmentBoundary(())
    }

    /// Replaces the attached device after an [`AttachmentBoundary`] has been recorded.
    /// Disconnects any previous Wi-Fi transport before swapping and returns the previous [`Device`].
    pub(crate) fn replace_device(&mut self, next: Device, _boundary: AttachmentBoundary) -> Option<Device> {
        if let Some(old) = &self.device {
            old.disconnect_wifi();
        }
        self.device.replace(next)
    }

    /// Clears the attached device after an [`AttachmentBoundary`] has been recorded, disconnecting its Wi-Fi
    /// transport (if any) and returning the removed [`Device`].
    pub(crate) fn clear_device(&mut self, _boundary: AttachmentBoundary) -> Option<Device> {
        let old = self.device.take();
        if let Some(d) = &old {
            d.disconnect_wifi();
        }
        old
    }

    /// Immediately detaches the current device (recording its attachment boundary, clearing `device`, and
    /// disconnecting Wi-Fi). Strict no-op when no device is attached.
    pub(crate) fn detach_device(&mut self, gate: &Gate, tasks: &ictl_tasks::Tasks) -> Option<Device> {
        let udid = self.device.as_ref()?.udid.clone();
        let boundary = self.mark_boundary(&udid, gate, tasks);
        self.clear_device(boundary)
    }

    /// Clears an active link `handoff` marker and, if one was present, advances the gate's attachment generation
    /// so actions queued during the handoff (when `endpoint_id` was hidden) cannot run on the newly ready link.
    pub(crate) fn finish_handoff(&mut self, gate: &Gate) -> bool {
        let ended = self.handoff.take().is_some();
        if ended {
            gate.advance_attachment(GateAdvanceToken(()));
        }
        ended
    }

    #[cfg(test)]
    pub(crate) fn set_device_for_test(&mut self, device: Option<Device>) {
        self.device = device;
    }

    #[cfg(test)]
    pub(crate) fn set_lease_for_test(&mut self, lease: Option<crate::lease::Lease>) {
        self.lease = lease;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ictl_device::{Device, Endpoint, Link};

    use super::ConnectionState;
    use crate::admission::Gate;
    use crate::lease::{Claim, Holder, try_claim};
    use crate::protocol::Request;

    fn endpoint(udid: &str, device_id: u32, link: Link) -> Endpoint {
        Endpoint {
            udid: udid.into(),
            device_id,
            link,
            network_address: (link == Link::Wifi).then(|| "127.0.0.1:62078".parse().unwrap()),
        }
    }

    /// Verifies coupled lease <-> Gate transitions:
    /// - initial `take_lease` advances both lease & attachment generations and sets Gate's `Hold` without revoking streams;
    /// - replacing an existing lease revokes active streams, advances both generations, updates `Hold`, and returns old;
    /// - `release_lease` revokes streams, advances both generations, clears `Hold`, and is a no-op when already `None`.
    #[tokio::test]
    async fn connection_take_and_release_lease_stay_in_sync_with_gate() {
        let dir = std::env::temp_dir().join(format!("ictl-conn-lease-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Arc::new(Gate::default());
        let mut conn = ConnectionState::new(Instant::now());

        const UDID_A: &str = "00008130-000000000000000A";
        const UDID_B: &str = "00008130-000000000000000B";
        let holder = Holder::instance("default");

        // Empty release is a strict no-op: no generation bump, no stream revocation.
        let initial_pass = gate.admit(None).unwrap();
        assert!(conn.release_lease(&gate).is_none());
        assert_eq!(gate.lease_generation(), 0);
        assert_eq!(gate.generation(), 0);
        assert!(!initial_pass.is_revoked());
        drop(initial_pass);

        // Initial take_lease: installs lease, advances both generations, does NOT revoke streams.
        let Claim::Got(lease_a) = try_claim(&dir, UDID_A, holder.clone()).unwrap() else {
            panic!("expected fresh lease A");
        };
        let pre_take_pass = gate.admit(None).unwrap();
        let (old, gen1) = conn.take_lease(lease_a, &gate);
        assert!(old.is_none());
        assert_eq!(gen1, 1);
        assert_eq!(gate.lease_generation(), 1);
        assert_eq!(gate.generation(), 1);
        assert_eq!(conn.lease().map(|l| l.udid()), Some(UDID_A));
        assert!(!pre_take_pass.is_revoked(), "initial lease take must not revoke streams");
        drop(pre_take_pass);

        // Replacing lease A with lease B: MUST revoke active streams, advance both generations, and swap Hold.
        let pass_on_a = gate.admit(None).unwrap();
        let Claim::Got(lease_b) = try_claim(&dir, UDID_B, holder.clone()).unwrap() else {
            panic!("expected fresh lease B");
        };
        let (old_a, gen2) = conn.take_lease(lease_b, &gate);
        assert_eq!(old_a.as_ref().map(|l| l.udid()), Some(UDID_A));
        assert_eq!(gen2, 2);
        assert_eq!(gate.lease_generation(), 2);
        assert_eq!(gate.generation(), 2);
        assert_eq!(conn.lease().map(|l| l.udid()), Some(UDID_B));
        assert!(pass_on_a.is_revoked(), "replacing a lease must revoke active streams");
        assert!(!pass_on_a.same_lease());
        // Dropping old_a alone does not unlock A while pass_on_a still carries A's Hold; dropping pass_on_a unlocks A.
        drop(old_a);
        assert!(matches!(try_claim(&dir, UDID_A, holder.clone()).unwrap(), Claim::Held(_)));
        drop(pass_on_a);
        assert!(matches!(try_claim(&dir, UDID_A, holder.clone()).unwrap(), Claim::Got(_)));

        // Releasing lease B: MUST revoke active streams, advance both generations, and clear Gate's Hold.
        let pass_on_b = gate.admit(None).unwrap();
        let released = conn.release_lease(&gate).expect("lease B should be released");
        assert_eq!(released.udid(), UDID_B);
        assert!(conn.lease().is_none());
        assert_eq!(gate.lease_generation(), 3);
        assert_eq!(gate.generation(), 3);
        assert!(pass_on_b.is_revoked(), "releasing a lease must revoke active streams");
        assert!(!pass_on_b.same_lease());
        drop(released);
        drop(pass_on_b);
        assert!(
            matches!(try_claim(&dir, UDID_B, holder.clone()).unwrap(), Claim::Got(_)),
            "Gate must drop Hold on release_lease so the file lock is actually freed"
        );

        // Second release is again a no-op.
        assert!(conn.release_lease(&gate).is_none());
        assert_eq!(gate.lease_generation(), 3);
        assert_eq!(gate.generation(), 3);

        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Verifies coupled device-attachment <-> Gate <-> Tasks transitions:
    /// - `mark_boundary` + `replace_device` advances attachment generation ONLY (not `lease_generation`),
    ///   revokes streams, clears `handoff_backoff`, refreshes `connected_at`, and forces task re-observation;
    /// - `detach_device` on `None` is a strict no-op; on `Some` performs all boundary actions and clears `device`;
    /// - `finish_handoff` advances attachment generation iff `handoff` was `Some`.
    #[tokio::test]
    async fn connection_device_transitions_always_record_boundary_and_advance_gate() {
        let dir = std::env::temp_dir().join(format!("ictl-conn-device-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Arc::new(Gate::default());
        let tasks = ictl_tasks::Tasks::load(Some(dir.join("tasks")));
        let past = Instant::now() - Duration::from_secs(60);
        let mut conn = ConnectionState::new(past);

        // Detaching when no device is attached must be a strict no-op.
        let pass0 = gate.admit(None).unwrap();
        assert!(conn.detach_device(&gate, &tasks).is_none());
        assert_eq!(gate.generation(), 0);
        assert_eq!(gate.lease_generation(), 0);
        assert!(!pass0.is_revoked());
        drop(pass0);

        // Attach first device via mark_boundary + replace_device.
        let udid = "00008130-00000000000000AA";
        let (task, token) = tasks.open("test", "tester", Some(udid), Vec::new(), None).unwrap();
        task.observed();
        let tap = Request::Tap { x: 1.0, y: 2.0, count: 1 };
        assert!(tasks.admit(&tap, Some(&token), &mut None, &mut None).await.is_ok());

        conn.handoff_backoff = Some((Instant::now() + Duration::from_secs(10), 2));
        let pass1 = gate.admit(None).unwrap();
        let boundary = conn.mark_boundary(udid, &gate, &tasks);
        let prev = conn.replace_device(Device::from_endpoint(&endpoint(udid, 1, Link::Usb)), boundary);
        assert!(prev.is_none());
        assert_eq!(conn.device().map(|d| d.device_id()), Some(1));
        assert_eq!(gate.generation(), 1, "mark_boundary must advance attachment generation");
        assert_eq!(gate.lease_generation(), 0, "attachment boundary must not advance lease_generation");
        assert!(pass1.is_revoked(), "mark_boundary must revoke streams");
        assert!(conn.handoff_backoff.is_none(), "mark_boundary must clear handoff_backoff");
        assert!(conn.connected_at > past, "mark_boundary must refresh connected_at");
        assert!(
            tasks.admit(&tap, Some(&token), &mut None, &mut None).await.is_err(),
            "mark_boundary must notify tasks.connection_changed so task requires re-observation"
        );
        drop(pass1);

        // Replace with a second endpoint and verify old device is returned.
        task.observed();
        let pass2 = gate.admit(None).unwrap();
        let boundary2 = conn.mark_boundary(udid, &gate, &tasks);
        let old = conn
            .replace_device(Device::from_endpoint(&endpoint(udid, 2, Link::Wifi)), boundary2)
            .expect("previous device must be returned");
        assert_eq!(old.device_id(), 1);
        assert_eq!(conn.device().map(|d| d.device_id()), Some(2));
        assert_eq!(gate.generation(), 2);
        assert_eq!(gate.lease_generation(), 0);
        assert!(pass2.is_revoked());
        drop(pass2);

        // detach_device on Some(dev) records boundary and clears device.
        task.observed();
        let pass3 = gate.admit(None).unwrap();
        let detached = conn.detach_device(&gate, &tasks).expect("device should detach");
        assert_eq!(detached.device_id(), 2);
        assert!(conn.device().is_none());
        assert_eq!(gate.generation(), 3);
        assert_eq!(gate.lease_generation(), 0);
        assert!(pass3.is_revoked());
        assert!(tasks.admit(&tap, Some(&token), &mut None, &mut None).await.is_err());
        drop(pass3);

        // finish_handoff advances attachment generation iff handoff was Some.
        assert!(!conn.finish_handoff(&gate));
        assert_eq!(gate.generation(), 3);
        conn.handoff = Some(Link::Wifi);
        assert!(conn.finish_handoff(&gate));
        assert!(conn.handoff.is_none());
        assert_eq!(gate.generation(), 4, "finish_handoff must advance attachment generation when ending handoff");
        assert_eq!(gate.lease_generation(), 0);

        tasks.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Verifies `take_lease_for_shutdown` consumes a `ShutdownWitness` from `Gate::close_for_shutdown`
    /// and extracts the lease intact (without advancing/dropping it early) while keeping the gate closed.
    #[test]
    fn take_lease_for_shutdown_consumes_shutdown_witness() {
        let dir = std::env::temp_dir().join(format!("ictl-conn-shutdown-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Arc::new(Gate::default());
        let mut conn = ConnectionState::new(Instant::now());
        const UDID_C: &str = "00008130-00000000000000CC";
        let Claim::Got(lease) = try_claim(&dir, UDID_C, Holder::instance("default")).unwrap() else {
            panic!("expected fresh lease");
        };
        let _ = conn.take_lease(lease, &gate);
        let gen_before = gate.generation();

        let witness = gate.close_for_shutdown();
        let extracted = conn.take_lease_for_shutdown(witness).expect("active lease extracted for forget");
        assert_eq!(extracted.udid(), UDID_C);
        assert!(conn.lease().is_none());
        assert!(gate.check_open().is_err(), "gate remains irreversibly closed for shutdown");
        assert_eq!(gate.generation(), gen_before);
        drop(extracted);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
