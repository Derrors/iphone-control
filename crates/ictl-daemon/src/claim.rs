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

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ictl_device::{Endpoint, Link};

use crate::core::{Daemon, Inner};
use crate::lease::{Claim, Holder};
use crate::machine::DeviceState;

/// How long a lease a probe holds is waited for in the background, and how often it is tried
const PROBE_WAIT: Duration = Duration::from_secs(2);
const PROBE_RETRY: Duration = Duration::from_millis(200);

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
        let mut target = self.claim_for.lock().unwrap_or_else(|p| p.into_inner());
        if target.as_deref().is_some_and(|t| udid.is_none_or(|u| !t.eq_ignore_ascii_case(u))) {
            *target = None;
        }
        drop(target);
        let mut got = self.claimed.lock().unwrap_or_else(|p| p.into_inner());
        if got.as_ref().is_some_and(|l| udid.is_none_or(|u| !l.is_for(u))) {
            *got = None;
        }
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
                .device
                .as_ref()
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
            Ownership::Fixed(task.udid.clone())
        } else {
            Ownership::Automatic
        };
        if let Some(d) = &g.conn.device
            && g.persisted.wifi_enabled(&d.udid)
            && !g.persisted.wifi_is_blocked(&d.udid)
            && ownership.fixed().is_none_or(|u| u.eq_ignore_ascii_case(&d.udid))
            && !g.conn.connected.iter().any(|e| e.udid.eq_ignore_ascii_case(&d.udid))
        {
            let missing = g.conn.missing.get_or_insert_with(|| crate::devices::Missing {
                udid: d.udid.clone(),
                link: d.link(),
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
        let current = g.conn.device.as_ref().map(|d| d.udid.as_str()).or(g.persisted.screen_udid.as_deref());
        let preferred = ownership.fixed().or(sleep_hold.as_deref());
        let first = crate::machine::pick_device(&udids, preferred, current);
        // automatic: the others in turn, when the first is someone else's
        let order: Vec<usize> = match (first, automatic) {
            (None, _) => Vec::new(),
            (Some(i), false) => vec![i],
            (Some(i), true) => std::iter::once(i).chain((0..g.conn.connected.len()).filter(|&j| j != i)).collect(),
        };
        let (mut elsewhere, mut not_now) = (None, false);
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
                Leased::NotNow => not_now = true,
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
            _ => Round::Offline,
        }
    }

    /// After an offline round: in automatic mode the lease goes with the device; selected, it stays (plugged back in,
    /// the device is still this instance's)
    pub(crate) fn offline_lease(&self, g: &mut Inner) {
        if self.pinned(g).is_none()
            && g.conn.missing.is_none()
            && self.tasks.active().is_none()
            && let Some(l) = g.conn.lease.take()
        {
            tracing::info!("let go of the lease of {}", l.udid());
            self.gate.revoke_streams();
            self.gate.advance(None);
        }
    }

    /// This instance's lease of `udid`, taken now if no one holds it
    async fn lease_for(self: &Arc<Self>, g: &mut Inner, udid: &str) -> Leased {
        if g.conn.lease.as_ref().is_some_and(|l| l.is_for(udid)) {
            return Leased::Yes;
        }
        // automatic, the device of before gone: its session and lease go first, and another device is taken only
        // once the work let in on that one has ended (a switch's steps 2 to 6, docs/dev/multi-instance-plan.md 4.1)
        if g.conn.lease.is_some() {
            self.let_go(g).await;
        }
        if self.gate.in_progress() > 0 {
            return Leased::NotNow;
        }
        let waited = self.claimed.lock().unwrap_or_else(|p| p.into_inner()).take();
        let claim = match waited {
            Some(l) if l.is_for(udid) => Ok(Claim::Got(l)),
            _ => crate::lease::try_claim_async(&self.cfg.devices_dir(), udid, self.holder(g)).await,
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
        let hold = lease.hold();
        if let Some(old) = g.conn.lease.replace(lease) {
            tracing::info!("let go of the lease of {}", old.udid());
            self.gate.revoke_streams();
        }
        let generation = self.gate.advance(Some(hold));
        tracing::info!("took the lease of {udid} (generation {generation})");
        if crate::hidmark::is_left(&self.cfg.hid_marker_dir(), &udid) {
            g.session.hid_orphans.entry(udid.to_ascii_uppercase()).or_insert(0);
        }
    }

    /// A probe (another instance reading the device's details for a moment) holds the lease: it is tried again in the
    /// background for a short while, without holding up the round or the requests behind it; the next round takes it
    fn claim_later(self: &Arc<Self>, udid: String, holder: Holder) {
        if self.claiming.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.claim_for.lock().unwrap_or_else(|p| p.into_inner()) = Some(udid.clone());
        let d = self.clone();
        tokio::task::spawn_local(async move {
            let deadline = tokio::time::Instant::now() + PROBE_WAIT;
            while tokio::time::Instant::now() < deadline {
                tokio::time::sleep(PROBE_RETRY).await;
                // cancelled: another device was chosen meanwhile
                if d.claim_for.lock().unwrap_or_else(|p| p.into_inner()).as_deref() != Some(udid.as_str()) {
                    break;
                }
                match crate::lease::try_claim_async(&d.cfg.devices_dir(), &udid, holder.clone()).await {
                    Ok(Claim::Got(l)) => {
                        // kept only while it is still the one wanted (checked with the target's lock held, as a
                        // cancellation takes it before it drops what was got)
                        let target = d.claim_for.lock().unwrap_or_else(|p| p.into_inner());
                        if target.as_deref() == Some(udid.as_str()) {
                            *d.claimed.lock().unwrap_or_else(|p| p.into_inner()) = Some(l);
                            d.wake.notify_one();
                        }
                        break;
                    }
                    Ok(Claim::Held(Some(h))) if !h.is_probe() => break,
                    Ok(Claim::Held(_)) => {}
                    Err(_) => break,
                }
            }
            d.claiming.store(false, Ordering::SeqCst);
        });
    }

    /// No device and no lease any more: the session goes, the streams end, work let in under the lease is no longer
    /// current. For a device gone or not to be controlled; a switch to another one goes through
    /// `Daemon::select` (`crate::switch`), which waits for that work
    pub(crate) async fn let_go(&self, g: &mut Inner) {
        g.conn.missing = None;
        g.conn.handoff = None;
        g.conn.offline_wifi = false;
        if let Some(d) = &g.conn.device {
            d.disconnect_wifi();
            let udid = d.udid.clone();
            self.connection_changed(g, &udid);
            g.conn.offline_target = Some(ictl_l10n::in_own_lang(|| crate::notify::Target::of(g.conn.info.as_ref())));
            g.conn.device = None;
            g.conn.info = None;
            self.forget_device(g).await;
        }
        if let Some(l) = g.conn.lease.take() {
            tracing::info!("let go of the lease of {}", l.udid());
            self.gate.revoke_streams();
            self.gate.advance(None);
        }
    }

    /// The lease's hint follows what is known of the device
    pub(crate) fn describe_lease(&self, g: &mut Inner) {
        let holder = self.holder(g);
        if let Some(l) = g.conn.lease.as_mut()
            && let Err(e) = l.describe(holder)
        {
            tracing::debug!("describing the lease of {} failed: {e}", l.udid());
        }
    }
}
