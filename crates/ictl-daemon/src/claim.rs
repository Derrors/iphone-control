//! Which device the supervision round controls, under which lease (docs/dev/multi-instance-plan.md 4.1).
//!
//! - Selected (`IPHONE_UDID`, `select`, or a named instance's own device): only that one. Another instance holding
//!   it: [`DeviceState::ClaimedElsewhere`], tried again every round. Disconnected: the lease is kept, so plugged back
//!   in it isn't taken by someone else meanwhile (D11: never another device silently).
//! - Automatic (only without named instances): the device in use while it is connected, else the first one no one
//!   holds. Disconnected: the lease goes, another may be chosen.
//! - The default instance while named instances are registered or being added: only the device selected for it, or
//!   the one it controls already (until `instance add` pins it, docs/dev/multi-instance-plan.md 4.4), unless a named
//!   instance has that one; no other is chosen. None of these is [`DeviceState::NeedsSelection`].
//!
//! The registry is read every round (one `readdir`): an instance being added is seen at once.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ictl_device::{Endpoint, Link};

use crate::core::{Daemon, Inner};
use crate::lease::{Claim, Holder, Lease};
use crate::machine::DeviceState;

/// How long a lease a probe holds is waited for in the background, and how often it is tried
const PROBE_WAIT: Duration = Duration::from_secs(2);
const PROBE_RETRY: Duration = Duration::from_millis(200);

/// Single-lock coordinator for background probe-lease retries.
///
/// Replaces the former three separate fields (`claimed`, `claim_for`, `claiming: AtomicBool`):
/// - Switching targets or calling [`Self::cancel_unless`] aborts the superseded task immediately and advances
///   `generation`, preventing an old retry task from starving a new target or storing a stale lease/wakeup.
/// - Task exit, abort, or panic clears only its own generation slot via [`TaskCleanup`], so a panic can never wedge
///   background claiming permanently.
/// - UDID comparisons are case-insensitive throughout (`eq_ignore_ascii_case`).
#[derive(Default)]
pub(crate) struct Claimer {
    inner: Mutex<ClaimerState>,
}

#[derive(Default)]
struct ClaimerState {
    generation: u64,
    target: Option<String>,
    lease: Option<Lease>,
    task: Option<tokio::task::JoinHandle<()>>,
}

struct TaskCleanup {
    claimer: Weak<Claimer>,
    generation: u64,
}

impl Drop for TaskCleanup {
    fn drop(&mut self) {
        if let Some(claimer) = self.claimer.upgrade() {
            let mut st = claimer.lock();
            if st.generation == self.generation {
                st.task = None;
            }
        }
    }
}

impl Drop for Claimer {
    fn drop(&mut self) {
        let task = self.lock().task.take();
        if let Some(h) = task {
            h.abort();
        }
    }
}

impl Claimer {
    fn lock(&self) -> std::sync::MutexGuard<'_, ClaimerState> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Takes any lease acquired in the background if it belongs to `udid`, dropping any mismatched stale lease outside
    /// the lock.
    pub(crate) fn take_for(&self, udid: &str) -> Option<Lease> {
        let taken = { self.lock().lease.take() };
        taken.filter(|l| l.is_for(udid))
    }

    /// Cancels any background claim (and drops any acquired lease) that is not for `keep_udid`.
    pub(crate) fn cancel_unless(&self, keep_udid: Option<&str>) {
        let (aborted_task, dropped_lease) = {
            let mut st = self.lock();
            let task = if st.target.as_deref().is_some_and(|t| keep_udid.is_none_or(|u| !t.eq_ignore_ascii_case(u))) {
                st.generation += 1;
                st.target = None;
                st.task.take()
            } else {
                None
            };
            let lease = if st.lease.as_ref().is_some_and(|l| keep_udid.is_none_or(|u| !l.is_for(u))) {
                st.lease.take()
            } else {
                None
            };
            (task, lease)
        };
        if let Some(h) = aborted_task {
            h.abort();
        }
        drop(dropped_lease);
    }

    /// Starts retrying `udid`'s lease in the background after a probe held it.
    ///
    /// Deduplicates when the same `udid` already has an active retry task or acquired lease; otherwise aborts any
    /// superseded task immediately and starts retrying the new target.
    pub(crate) fn start(
        self: &Arc<Self>,
        devices_dir: PathBuf,
        udid: String,
        holder: Holder,
        wake: Arc<tokio::sync::Notify>,
    ) {
        self.start_with(udid, PROBE_WAIT, PROBE_RETRY, wake, move |u| {
            let dir = devices_dir.clone();
            let h = holder.clone();
            async move { crate::lease::try_claim_async(&dir, &u, h).await }
        });
    }

    pub(crate) fn start_with<F, Fut>(
        self: &Arc<Self>,
        udid: String,
        wait: Duration,
        retry: Duration,
        wake: Arc<tokio::sync::Notify>,
        mut probe: F,
    ) where
        F: FnMut(String) -> Fut + 'static,
        Fut: std::future::Future<Output = std::io::Result<Claim>> + 'static,
    {
        let (old_task, old_lease) = {
            let mut st = self.lock();
            if st.target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(&udid))
                && (st.task.is_some() || st.lease.as_ref().is_some_and(|l| l.is_for(&udid)))
            {
                return;
            }
            let old_task = st.task.take();
            let old_lease = st.lease.as_ref().is_some_and(|l| !l.is_for(&udid)).then(|| st.lease.take()).flatten();
            st.generation += 1;
            let my_gen = st.generation;
            st.target = Some(udid.clone());
            let weak = Arc::downgrade(self);
            let handle = tokio::task::spawn_local(async move {
                let _cleanup = TaskCleanup { claimer: weak.clone(), generation: my_gen };
                let deadline = tokio::time::Instant::now() + wait;
                while tokio::time::Instant::now() < deadline {
                    if !retry.is_zero() {
                        tokio::time::sleep(retry).await;
                    }
                    let Some(claimer) = weak.upgrade() else { return };
                    if !claimer.still_active(my_gen, &udid) {
                        return;
                    }
                    match probe(udid.clone()).await {
                        Ok(Claim::Got(l)) => {
                            if claimer.store_if_current(my_gen, &udid, l) {
                                wake.notify_one();
                            }
                            return;
                        }
                        Ok(Claim::Held(Some(h))) if !h.is_probe() => return,
                        Ok(Claim::Held(_)) => {}
                        Err(_) => return,
                    }
                }
            });
            st.task = Some(handle);
            (old_task, old_lease)
        };
        if let Some(h) = old_task {
            h.abort();
        }
        drop(old_lease);
    }

    /// Whether a background claim is waiting for `udid`: its retry task running, or its lease already taken
    fn waiting_for(&self, udid: &str) -> bool {
        let st = self.lock();
        st.target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(udid))
            && (st.task.is_some() || st.lease.as_ref().is_some_and(|l| l.is_for(udid)))
    }

    fn still_active(&self, expected_gen: u64, udid: &str) -> bool {
        let st = self.lock();
        st.generation == expected_gen && st.target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(udid))
    }

    fn store_if_current(&self, expected_gen: u64, udid: &str, lease: Lease) -> bool {
        let (stored, to_drop) = {
            let mut st = self.lock();
            if st.generation == expected_gen && st.target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(udid)) {
                (true, st.lease.replace(lease))
            } else {
                (false, Some(lease))
            }
        };
        drop(to_drop);
        stored
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, udid: &str, lease: Lease) {
        let mut st = self.lock();
        st.generation += 1;
        st.target = Some(udid.to_owned());
        st.lease = Some(lease);
    }

    #[cfg(test)]
    pub(crate) fn target(&self) -> Option<String> {
        self.lock().target.clone()
    }

    #[cfg(test)]
    pub(crate) fn has_task(&self) -> bool {
        self.lock().task.is_some()
    }
}

/// What this round controls ([`Daemon::round_target`])
pub(crate) enum Round {
    /// This device, its lease held
    Device(Endpoint),
    /// The active attachment is missing during its short handoff or sleep window.
    Waiting,
    /// None connected that it may take: offline
    Offline,
    /// None, and the state says why ([`DeviceState::ClaimedElsewhere`], [`DeviceState::NeedsSelection`]), or a probe
    /// has the selected one for a moment: not offline
    Held,
}

/// Whether this round is bound to a specific device by explicit ownership (pin, restricted default,
/// or active task) or free to pick automatically. Kept separate from wireless sleep/handoff waits.
enum Ownership {
    Fixed(String),
    Automatic,
}

impl Ownership {
    fn fixed(&self) -> Option<&str> {
        match self {
            Self::Fixed(u) => Some(u.as_str()),
            Self::Automatic => None,
        }
    }
}

/// What a round found for a device it would control
enum Leased {
    Yes,
    /// Another instance controls it
    Elsewhere(String),
    /// Not now: a probe holds it (taken in the background, see [`Daemon::claim_later`]) or it couldn't be tried
    NotNow,
}

impl Daemon {
    /// Registry scan when this is the default instance and named instances exist (or the registry cannot be read).
    /// Returns `None` when unrestricted. Reused by [`Self::round_target_at`] so it only scans once per round.
    fn restricted_scan(&self) -> Option<std::io::Result<crate::registry::CachedScan>> {
        if self.cfg.instance.is_some() {
            return None;
        }
        let scan = self.registry.cached_scan(&self.cfg.registry_dir());
        scan.as_ref().map_or(true, |s| s.any()).then_some(scan)
    }

    /// Whether this is the default instance while named ones are registered or being added: then it controls only
    /// the device selected for it. A registry that can't be read counts as having some
    pub(crate) fn restricted(&self) -> bool {
        self.restricted_scan().is_some()
    }

    /// How this instance's lease describes it
    pub(crate) fn holder(&self, g: &Inner) -> Holder {
        Holder::instance(self.cfg.instance_name()).with_device(g.conn.info.as_ref())
    }

    /// A background claim (and what it got) that isn't for `udid` is cancelled: the lease let go of, so a device
    /// waited for once isn't held idle while another one is controlled
    fn cancel_claim_unless(&self, udid: Option<&str>) {
        self.claimer.cancel_unless(udid);
    }

    /// The device this round controls, with its lease taken
    pub(crate) async fn round_target(self: &Arc<Self>, g: &mut Inner) -> Round {
        let r = self.round_target_at(g, Instant::now()).await;
        // whatever is waited for in the background is for the device chosen, or for none any more
        match &r {
            Round::Device(d) => self.cancel_claim_unless(Some(&d.udid)),
            Round::Offline => self.cancel_claim_unless(None),
            Round::Held | Round::Waiting => {}
        }
        r
    }

    pub(crate) async fn round_target_at(self: &Arc<Self>, g: &mut Inner, now: Instant) -> Round {
        let ownership = if let Some(u) = self.pinned(g) {
            Ownership::Fixed(u)
        } else if let Some(scan) = self.restricted_scan() {
            // the device controlled now is kept, as if selected (`instance add` is about to pin it): none other is
            // chosen, and none a named instance has or is getting
            let keep = g
                .conn
                .device()
                .map(|d| d.udid.clone())
                .filter(|u| scan.as_ref().is_ok_and(|s| s.reserved_by(u).is_none()));
            match keep {
                Some(u) => Ownership::Fixed(u),
                None => {
                    self.let_go(g).await;
                    self.cancel_claim_unless(None);
                    self.set_state(g, DeviceState::NeedsSelection);
                    return Round::Held;
                }
            }
        } else if let Some(task) = self.tasks.active() {
            Ownership::Fixed(task.udid().to_owned())
        } else {
            Ownership::Automatic
        };
        if let Some((udid, link)) = g.conn.device().map(|d| (d.udid.clone(), d.link()))
            && g.persisted.wifi_enabled(&udid)
            && !g.persisted.wifi_is_blocked(&udid)
            && ownership.fixed().is_none_or(|u| u.eq_ignore_ascii_case(&udid))
            && !g.conn.connected.iter().any(|e| e.udid.eq_ignore_ascii_case(&udid))
        {
            let missing = g.conn.missing.get_or_insert_with(|| crate::devices::Missing {
                udid,
                link,
                since: now,
                was_ready: g.conn.state == crate::machine::DeviceState::Ready,
            });
            let grace = match missing.link {
                Link::Usb => self.cfg.wifi_handoff,
                Link::Wifi => crate::core::TICK * 3,
            };
            if now.duration_since(missing.since) < grace {
                return Round::Waiting;
            }
        }
        // A sleeping wireless phone in automatic mode holds its slot only while its wireless route is valid.
        let automatic = matches!(ownership, Ownership::Automatic);
        let mut sleep_hold = None;
        if automatic && let Some(m) = g.conn.missing.as_ref() {
            let stale =
                m.link != Link::Wifi || !g.persisted.wifi_enabled(&m.udid) || g.persisted.wifi_is_blocked(&m.udid);
            if stale {
                g.conn.missing = None;
                g.conn.offline_wifi = false;
            } else {
                sleep_hold = Some(m.udid.clone());
            }
        }
        let udids: Vec<&str> = g.conn.connected.iter().map(|d| d.udid.as_str()).collect();
        // just started, nothing controlled yet: in automatic mode go on with the last device that was ready (kept in
        // state.json), not whichever usbmuxd happens to list first
        let current = g.conn.device().map(|d| d.udid.as_str()).or(g.persisted.last_udid.as_deref());
        let preferred = ownership.fixed().or(sleep_hold.as_deref());
        let first = crate::machine::pick_device(&udids, preferred, current);
        // automatic: the others in turn, when the first is someone else's
        let order: Vec<usize> = match (first, automatic) {
            (None, _) => Vec::new(),
            (Some(i), false) => vec![i],
            (Some(i), true) => std::iter::once(i).chain((0..g.conn.connected.len()).filter(|&j| j != i)).collect(),
        };
        let (mut elsewhere, mut not_now, mut retrying) = (None, false, false);
        for i in order {
            let d = g.conn.connected[i].clone();
            if ownership.fixed().is_some_and(|u| !u.eq_ignore_ascii_case(&d.udid)) {
                continue;
            }
            if sleep_hold.as_ref().is_some_and(|u| !u.eq_ignore_ascii_case(&d.udid)) {
                continue;
            }
            match self.lease_for(g, &d.udid).await {
                Leased::Yes => {
                    self.read_leased(g, &d).await;
                    if d.link == Link::Wifi && g.persisted.wifi_is_blocked(&d.udid) {
                        return Round::Offline;
                    }
                    return Round::Device(d);
                }
                Leased::Elsewhere(by) => {
                    if automatic && sleep_hold.as_ref().is_some_and(|u| u.eq_ignore_ascii_case(&d.udid)) {
                        sleep_hold = None;
                        g.conn.missing = None;
                    }
                    elsewhere = elsewhere.or(Some(by));
                }
                Leased::NotNow => {
                    not_now = true;
                    retrying |= self.claimer.waiting_for(&d.udid);
                }
            }
        }
        match (elsewhere, &ownership, &sleep_hold) {
            // the one selected is someone else's: say so, and keep none of it
            (Some(by), Ownership::Fixed(_), _) => {
                self.let_go(g).await;
                self.set_state(g, DeviceState::ClaimedElsewhere { by });
                Round::Held
            }
            (None, Ownership::Fixed(_), _) | (None, Ownership::Automatic, Some(_)) if not_now => Round::Held,
            // the only one connected is held by a probe for a moment: its retry is waited for, not cancelled
            (None, Ownership::Automatic, None) if retrying => Round::Held,
            _ => Round::Offline,
        }
    }

    /// After an offline round: in automatic mode the lease goes with the device; selected, it stays (plugged back in,
    /// the device is still this instance's)
    pub(crate) fn offline_lease(&self, g: &mut Inner) {
        if self.pinned(g).is_none()
            && g.conn.missing.is_none()
            && self.tasks.active().is_none()
            && let Some(l) = g.conn.release_lease(&self.gate)
        {
            tracing::info!("let go of the lease of {}", l.udid());
        }
    }

    /// This instance's lease of `udid`, taken now if no one holds it
    async fn lease_for(self: &Arc<Self>, g: &mut Inner, udid: &str) -> Leased {
        if g.conn.lease().is_some_and(|l| l.is_for(udid)) {
            return Leased::Yes;
        }
        // automatic, the device of before gone: its session and lease go first, and another device is taken only
        // once the work let in on that one has ended (a switch's steps 2 to 6, docs/dev/multi-instance-plan.md 4.1)
        if g.conn.lease().is_some() {
            self.let_go(g).await;
        }
        if self.gate.in_progress() > 0 {
            return Leased::NotNow;
        }
        let claim = match self.claimer.take_for(udid) {
            Some(l) => Ok(Claim::Got(l)),
            None => crate::lease::try_claim_async(&self.cfg.devices_dir(), udid, self.holder(g)).await,
        };
        match claim {
            Ok(Claim::Got(lease)) => {
                self.took(g, lease);
                Leased::Yes
            }
            // this process's own: work under a lease let go of still holds it (`crate::lease::Hold`)
            Ok(Claim::Held(Some(h))) if h.is_own(self.cfg.instance_name()) => Leased::NotNow,
            Ok(Claim::Held(Some(h))) if h.instance_name().is_some() => {
                Leased::Elsewhere(h.instance_name().unwrap_or_default().to_owned())
            }
            Ok(Claim::Held(_)) => {
                self.claim_later(udid.to_owned(), self.holder(g));
                Leased::NotNow
            }
            Err(e) => {
                tracing::warn!("taking the lease of {udid} failed: {e}");
                Leased::NotNow
            }
        }
    }

    /// A lease taken, in place of the one held before: what is let in from now on belongs to it, and whatever another
    /// instance left on the phone is looked for again (docs/dev/multi-instance-plan.md 4.6)
    pub(crate) fn took(&self, g: &mut Inner, lease: crate::lease::Lease) {
        let udid = lease.udid().to_owned();
        let (old, generation) = g.conn.take_lease(lease, &self.gate);
        if let Some(old) = old {
            tracing::info!("let go of the lease of {}", old.udid());
        }
        tracing::info!("took the lease of {udid} (generation {generation})");
        if crate::hidmark::is_left(&self.cfg.hid_marker_dir(), &udid) {
            g.session.hid_orphans.entry(udid.to_ascii_uppercase()).or_insert(0);
        }
    }

    /// A probe (another instance reading the device's details for a moment) holds the lease: it is tried again in the
    /// background for a short while, without holding up the round or the requests behind it; the next round takes it
    fn claim_later(self: &Arc<Self>, udid: String, holder: Holder) {
        self.claimer.start(self.cfg.devices_dir(), udid, holder, self.wake.clone());
    }

    /// No device and no lease any more: the session goes, the streams end, work let in under the lease is no longer
    /// current. For a device gone or not to be controlled; a switch to another one goes through
    /// `Daemon::select` (`crate::switch`), which waits for that work
    pub(crate) async fn let_go(&self, g: &mut Inner) {
        g.conn.missing = None;
        g.conn.handoff = None;
        g.conn.offline_wifi = false;
        if g.conn.detach_device(&self.gate, &self.tasks).is_some() {
            g.conn.offline_target = Some(ictl_l10n::in_own_lang(|| crate::notify::Target::of(g.conn.info.as_ref())));
            g.conn.info = None;
            self.forget_device(g).await;
        }
        if let Some(l) = g.conn.release_lease(&self.gate) {
            tracing::info!("let go of the lease of {}", l.udid());
        }
    }

    /// The lease's hint follows what is known of the device
    pub(crate) fn describe_lease(&self, g: &mut Inner) {
        let holder = self.holder(g);
        g.conn.describe_lease(holder);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::lease::try_claim;

    const A: &str = "00008130-00000000000000AA";
    const B: &str = "00008130-00000000000000BB";

    async fn local<F: std::future::Future>(f: F) -> F::Output {
        tokio::task::LocalSet::new().run_until(f).await
    }

    fn temp_devices_dir(_tag: &str) -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// Switching from target A to target B while A's retry task is active aborts A immediately instead of starving B
    /// behind an occupied `claiming` flag, and acquires B's lease and wakes the supervisor.
    #[tokio::test]
    async fn claimer_target_switch_aborts_previous_task_immediately_without_starving_new_target() {
        local(async {
            let _dir = temp_devices_dir("switch");
            let dir = _dir.path().to_path_buf();
            let claimer = Arc::new(Claimer::default());
            let a_entered = Arc::new(tokio::sync::Notify::new());
            let a_dropped = Arc::new(AtomicBool::new(false));
            let wake_a = Arc::new(tokio::sync::Notify::new());

            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }

            {
                let entered = a_entered.clone();
                let dropped = a_dropped.clone();
                claimer.start_with(A.into(), Duration::from_secs(5), Duration::ZERO, wake_a, move |_| {
                    let entered = entered.clone();
                    let dropped = dropped.clone();
                    async move {
                        let _flag = DropFlag(dropped);
                        entered.notify_one();
                        std::future::pending::<std::io::Result<Claim>>().await
                    }
                });
            }
            tokio::time::timeout(Duration::from_secs(1), a_entered.notified()).await.expect("task A started");

            // Immediately switch to B while task A is parked.
            let wake_b = Arc::new(tokio::sync::Notify::new());
            let b_notified = wake_b.notified();
            tokio::pin!(b_notified);
            b_notified.as_mut().enable();
            {
                let d = dir.clone();
                claimer.start_with(B.into(), Duration::from_secs(5), Duration::ZERO, wake_b.clone(), move |u| {
                    let d = d.clone();
                    async move { try_claim(&d, &u, Holder::instance("default")) }
                });
            }
            tokio::time::timeout(Duration::from_secs(1), b_notified)
                .await
                .expect("target switch must not starve new target B");
            assert!(a_dropped.load(Ordering::SeqCst), "superseded task A must be aborted immediately");
            let lease_b = claimer.take_for(B).expect("lease for B must be stored");
            assert!(lease_b.is_for(B));
            drop(lease_b);
        })
        .await;
    }

    /// If a claim is cancelled right as its probe returns `Claim::Got(lease)` — both when `target` becomes `None` and
    /// in an ABA sequence where the same target `A` is restarted with a newer generation — the generation check rejects
    /// the stale completion, drops the lease immediately (freeing the flock), and never triggers `wake`.
    #[tokio::test]
    async fn claimer_stale_completion_after_cancel_drops_lease_and_never_wakes() {
        local(async {
            let _dir = temp_devices_dir("stale");
            let dir = _dir.path().to_path_buf();
            let claimer = Arc::new(Claimer::default());
            let wake = Arc::new(tokio::sync::Notify::new());
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let finished = Arc::new(tokio::sync::Notify::new());

            // Subcase 1: cancelled for another target (`target` becomes `None`).
            {
                let c = claimer.clone();
                let d = dir.clone();
                let done = finished.clone();
                claimer.start_with(A.into(), Duration::from_secs(5), Duration::ZERO, wake.clone(), move |u| {
                    let c = c.clone();
                    let d = d.clone();
                    let done = done.clone();
                    async move {
                        let res = try_claim(&d, &u, Holder::instance("default"));
                        // Cancel for another target right before returning `Claim::Got(lease)` (no await in between)
                        // so `store_if_current` observes the mismatch deterministically.
                        c.cancel_unless(Some(B));
                        done.notify_one();
                        res
                    }
                });
            }
            tokio::time::timeout(Duration::from_secs(1), finished.notified()).await.expect("probe ran");
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            tokio::select! {
                biased;
                () = &mut notified => panic!("stale completion after cancel must not wake supervisor"),
                () = tokio::task::yield_now() => {}
            }
            assert!(claimer.take_for(A).is_none(), "stale lease must not be stored");
            assert!(
                matches!(try_claim(&dir, A, Holder::instance("probe")), Ok(Claim::Got(_))),
                "stale lease flock must be dropped immediately"
            );

            // Subcase 2 (ABA): cancelled and immediately restarted for the SAME target `A` with a newer generation;
            // `target` still matches `A`, so only the `generation` check prevents storing the stale lease or waking.
            let wake_aba = Arc::new(tokio::sync::Notify::new());
            let aba_notified = wake_aba.notified();
            tokio::pin!(aba_notified);
            aba_notified.as_mut().enable();
            let aba_done = Arc::new(tokio::sync::Notify::new());
            {
                let c = claimer.clone();
                let d = dir.clone();
                let done = aba_done.clone();
                let wake_new = Arc::new(tokio::sync::Notify::new());
                claimer.start_with(A.into(), Duration::from_secs(5), Duration::ZERO, wake_aba.clone(), move |u| {
                    let c = c.clone();
                    let d = d.clone();
                    let done = done.clone();
                    let wake_new = wake_new.clone();
                    async move {
                        let res = try_claim(&d, &u, Holder::instance("default"));
                        c.cancel_unless(None);
                        c.start_with(A.into(), Duration::from_secs(5), Duration::ZERO, wake_new, |_| async {
                            std::future::pending::<std::io::Result<Claim>>().await
                        });
                        done.notify_one();
                        res
                    }
                });
            }
            tokio::time::timeout(Duration::from_secs(1), aba_done.notified()).await.expect("ABA probe ran");
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            tokio::select! {
                biased;
                () = &mut aba_notified => panic!("stale ABA completion for same target must not wake supervisor"),
                () = tokio::task::yield_now() => {}
            }
            assert!(claimer.take_for(A).is_none(), "stale ABA lease must not be stored");
            assert!(
                matches!(try_claim(&dir, A, Holder::instance("probe")), Ok(Claim::Got(_))),
                "stale ABA lease flock must be dropped immediately"
            );
            claimer.cancel_unless(None);
        })
        .await;
    }

    /// `TaskCleanup::drop` clears only its own generation (never wiping out a newer target's task), same-target dedup
    /// is case-insensitive, and `cancel_unless` immediately aborts parked retry tasks and drops mismatched leases.
    #[tokio::test]
    async fn claimer_cleanup_preserves_newer_task_and_cancel_aborts_immediately() {
        local(async {
            let _dir = temp_devices_dir("cleanup-cancel");
            let dir = _dir.path().to_path_buf();
            let claimer = Arc::new(Claimer::default());
            let a_entered = Arc::new(tokio::sync::Notify::new());
            let a_dropped = Arc::new(AtomicBool::new(false));
            let b_entered = Arc::new(tokio::sync::Notify::new());
            let b_dropped = Arc::new(AtomicBool::new(false));

            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }

            {
                let entered = a_entered.clone();
                let dropped = a_dropped.clone();
                claimer.start_with(
                    A.into(),
                    Duration::from_secs(5),
                    Duration::ZERO,
                    Arc::new(tokio::sync::Notify::new()),
                    move |_| {
                        let entered = entered.clone();
                        let dropped = dropped.clone();
                        async move {
                            let _flag = DropFlag(dropped);
                            entered.notify_one();
                            std::future::pending::<std::io::Result<Claim>>().await
                        }
                    },
                );
            }
            tokio::time::timeout(Duration::from_secs(1), a_entered.notified()).await.expect("task A started");

            // Switch to B while A is parked: A's `TaskCleanup::drop` runs after B's handle is installed and must not
            // clear B's slot.
            {
                let entered = b_entered.clone();
                let dropped = b_dropped.clone();
                claimer.start_with(
                    B.into(),
                    Duration::from_secs(5),
                    Duration::ZERO,
                    Arc::new(tokio::sync::Notify::new()),
                    move |_| {
                        let entered = entered.clone();
                        let dropped = dropped.clone();
                        async move {
                            let _flag = DropFlag(dropped);
                            entered.notify_one();
                            std::future::pending::<std::io::Result<Claim>>().await
                        }
                    },
                );
            }
            tokio::time::timeout(Duration::from_secs(1), b_entered.notified()).await.expect("task B started");
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(a_dropped.load(Ordering::SeqCst), "task A must have unwound and run TaskCleanup");
            assert!(claimer.has_task(), "task A's TaskCleanup must not clear newer target B's task slot");

            // Same-target deduplication is case-insensitive: lowercase B must not abort B or spawn a duplicate.
            let dup_ran = Arc::new(AtomicBool::new(false));
            {
                let dup = dup_ran.clone();
                claimer.start_with(
                    B.to_ascii_lowercase(),
                    Duration::from_secs(5),
                    Duration::ZERO,
                    Arc::new(tokio::sync::Notify::new()),
                    move |_| {
                        let dup = dup.clone();
                        async move {
                            dup.store(true, Ordering::SeqCst);
                            Ok(Claim::Held(None))
                        }
                    },
                );
            }
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(!dup_ran.load(Ordering::SeqCst), "case-insensitive dedup must not spawn duplicate task for B");
            assert!(!b_dropped.load(Ordering::SeqCst), "case-insensitive dedup must not abort active task B");

            // `cancel_unless(None)` must abort parked task B immediately.
            claimer.cancel_unless(None);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(b_dropped.load(Ordering::SeqCst), "cancel_unless must abort parked task B immediately");
            assert!(!claimer.has_task(), "cancel_unless clears task slot");

            // `cancel_unless(Some(B))` drops a mismatched stored lease for A immediately (freeing flock).
            let Claim::Got(lease_a) = try_claim(&dir, A, Holder::instance("default")).unwrap() else { panic!() };
            claimer.seed_for_test(A, lease_a);
            assert!(matches!(try_claim(&dir, A, Holder::instance("probe")), Ok(Claim::Held(_))));
            claimer.cancel_unless(Some(B));
            assert!(
                matches!(try_claim(&dir, A, Holder::instance("probe")), Ok(Claim::Got(_))),
                "cancel_unless must immediately drop mismatched stored lease"
            );
        })
        .await;
    }

    /// A panic inside a background probe clears the task slot via RAII so subsequent retries (including mixed-case
    /// UDIDs) can restart cleanly instead of remaining permanently wedged.
    #[tokio::test]
    async fn claimer_task_panic_clears_slot_via_raii_allowing_restart() {
        local(async {
            let _dir = temp_devices_dir("panic");
            let dir = _dir.path().to_path_buf();
            let claimer = Arc::new(Claimer::default());
            let wake = Arc::new(tokio::sync::Notify::new());
            let panicked = Arc::new(tokio::sync::Notify::new());

            {
                let p = panicked.clone();
                claimer.start_with(A.into(), Duration::from_secs(5), Duration::ZERO, wake.clone(), move |_| {
                    let p = p.clone();
                    async move {
                        p.notify_one();
                        panic!("simulated probe panic");
                    }
                });
            }
            tokio::time::timeout(Duration::from_secs(1), panicked.notified()).await.expect("panicking probe ran");
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(!claimer.has_task(), "RAII TaskCleanup must clear task slot after panic");

            // Restart with lowercase UDID: case-insensitive match must succeed and wake.
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let d = dir.clone();
                claimer.start_with(
                    A.to_ascii_lowercase(),
                    Duration::from_secs(5),
                    Duration::ZERO,
                    wake.clone(),
                    move |u| {
                        let d = d.clone();
                        async move { try_claim(&d, &u, Holder::instance("default")) }
                    },
                );
            }
            tokio::time::timeout(Duration::from_secs(1), notified)
                .await
                .expect("restarted claimer after panic must acquire lease and wake");
            let lease_a = claimer.take_for(A).expect("case-insensitive take_for must return lease");
            assert!(lease_a.is_for(A));
            drop(lease_a);
        })
        .await;
    }
}
