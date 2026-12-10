//! Admission (docs/dev/multi-instance-plan.md 4.1): work on the device that goes on without the device lock
//! (`Inner`) holds a [`Pass`] for as long as it runs: crash reports and uninstalling, installs, re-signing, Web
//! Inspector, screen streams. Each pass holds its lease and records the generation of its device attachment.
//!
//! Switching to another device closes the gate (nothing new is let in, "switching"), ends the streams
//! ([`Pass::revoked`]: their clients connect again), then waits a bounded time for the passes to go
//! ([`Gate::drain`]), without holding the device lock: a pass's work may need it to finish. Long work (a re-signing
//! takes up to 15 minutes, an install minutes) isn't waited for: the switch is refused at once, saying what is under
//! way ([`Gate::close_guard`]). An automatic handoff leaves the gate and streams open during long work or an active
//! closer. Releasing the last blocking pass or closer wakes the supervisor to reconsider the handoff
//! ([`Gate::try_pause_for_handoff`]).
//!
//! Temporary closers ([`Handoff`] and [`SwitchGuard`]) hold unique tokens so overlapping closers keep the gate closed
//! until the last token drops. Shutdown sets a separate irreversible latch ([`Gate::close_for_shutdown`]) that no
//! guard drop can reopen.
//!
//! Requests that hold the device lock throughout need no pass: the switch closes the gate under that lock, and a
//! request that gets the lock afterwards finds it closed ([`Gate::check_open`]).

use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Work that takes long enough not to be waited for by a switch
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Long {
    Resign,
    Install,
}

impl Long {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Resign => ictl_l10n::tr!("正在重签 WDA", "re-signing WDA"),
            Self::Install => ictl_l10n::tr!("正在安装 App", "installing an app"),
        }
    }
}

/// Why [`Gate::close_guard`] refused to close the gate
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloseError {
    /// Long work (re-signing, installing) is under way; a switch does not wait for it
    LongWork(Vec<Long>),
    /// The daemon has entered shutdown and permanently closed the gate
    ShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseKind {
    Handoff,
    Switch,
}

#[derive(Debug, Default)]
struct State {
    /// Advances only when the controlled device's lease is taken or released (switching or going offline).
    lease_generation: u64,
    /// Advances on every lease change and every attachment/route transition (handoff, reconnect, Wi-Fi blink).
    generation: u64,
    /// The lease of this generation, held by every pass taken under it ([`crate::lease::Hold`])
    hold: Option<crate::lease::Hold>,
    /// Permanent latch set by [`Gate::close_for_shutdown`]; once set, dropping any guard never reopens the gate.
    shutting_down: bool,
    /// Active temporary closers (`Handoff` / `SwitchGuard`). The gate stays closed until this is empty.
    closers: Vec<(u64, CloseKind)>,
    short: usize,
    long: Vec<(u64, Long)>,
    handoff_wake: Option<Arc<tokio::sync::Notify>>,
    next: u64,
}

impl State {
    fn is_closed(&self) -> bool {
        self.shutting_down || !self.closers.is_empty()
    }

    fn push_closer(&mut self, kind: CloseKind) -> u64 {
        self.next += 1;
        let id = self.next;
        self.closers.push((id, kind));
        id
    }

    fn take_handoff_wake_if_ready(&mut self) -> Option<Arc<tokio::sync::Notify>> {
        if !self.shutting_down && self.closers.is_empty() && self.long.is_empty() {
            self.handoff_wake.take()
        } else {
            None
        }
    }
}

#[derive(Debug)]
pub struct Gate {
    state: Mutex<State>,
    released: tokio::sync::Notify,
    /// Moved on to end the streams of the passes taken before ([`Pass::revoked`])
    revoked: tokio::sync::watch::Sender<u64>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            released: tokio::sync::Notify::new(),
            revoked: tokio::sync::watch::channel(0).0,
        }
    }
}

/// Private RAII token for one temporary gate closure; removes only its own `id` on drop.
#[derive(Debug)]
struct CloseToken<'a> {
    gate: &'a Gate,
    id: u64,
}

impl Drop for CloseToken<'_> {
    fn drop(&mut self) {
        let wake = {
            let mut s = self.gate.lock();
            let before = s.closers.len();
            s.closers.retain(|(i, _)| *i != self.id);
            if !std::thread::panicking() {
                debug_assert_eq!(s.closers.len() + 1, before, "CloseToken released twice or missing");
            }
            s.take_handoff_wake_if_ready()
        };
        if let Some(wake) = wake {
            wake.notify_one();
        }
    }
}

/// Keeps admission closed through cleanup and disconnect, including while Inner is released.
#[derive(Debug)]
pub(crate) struct Handoff<'a> {
    _token: CloseToken<'a>,
}

/// Keeps admission closed across a device switch (`drain_old` through `select_from`), releasing its closer token on
/// any early return, cancellation, or panic.
#[derive(Debug)]
pub(crate) struct SwitchGuard<'a> {
    _token: CloseToken<'a>,
}

/// Outcome of [`Gate::drain_while_generation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    /// All in-flight short work finished while the expected attachment generation remained current.
    Drained,
    /// Either the attachment/lease generation advanced past `expected_gen` or daemon shutdown began.
    Superseded,
    /// The drain budget elapsed with `usize` short operations still in progress.
    TimedOut(usize),
}

/// Non-cloneable compile-time proof that [`Gate::close_for_shutdown`] has irreversibly closed the gate.
///
/// Consumed by [`crate::core::ConnectionState::take_lease_for_shutdown`] so the shutdown path can extract the
/// active lease for `std::mem::forget` without any runtime `assert!` / panic risk that could drop the `flock`
/// while a detached re-signing thread is still writing to the device.
#[derive(Debug)]
pub(crate) struct ShutdownWitness(());

/// Held by work on the device that goes on without the device lock
#[derive(Debug)]
pub struct Pass {
    gate: Arc<Gate>,
    lease_generation: u64,
    generation: u64,
    epoch: u64,
    long: Option<u64>,
    /// The lease the work runs under stays held until it ends, even once the instance let go of it
    _hold: Option<crate::lease::Hold>,
}

/// The answer for work refused while switching devices
pub fn switching() -> String {
    ictl_l10n::tr!(
        "正在切换设备，这个操作没有执行；切换完成后再试",
        "Switching devices; this wasn't carried out. Try again once the switch is done"
    )
    .into()
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The current attachment generation
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// The current device lease generation
    pub fn lease_generation(&self) -> u64 {
        self.lock().lease_generation
    }

    /// A new device lease was taken, or the lease was released (`None`). Advances both lease and attachment generations.
    ///
    /// Requires a [`crate::core::conn::GateAdvanceToken`] (constructible only inside `core::conn`) so lease
    /// ownership in [`crate::core::ConnectionState`] and gate generations/holds can never diverge.
    pub(crate) fn advance(&self, hold: Option<crate::lease::Hold>, _token: crate::core::conn::GateAdvanceToken) -> u64 {
        let generation = {
            let mut s = self.lock();
            s.lease_generation += 1;
            s.generation += 1;
            s.hold = hold;
            s.generation
        };
        // Notify after updating state and dropping the lock so `drain_while_generation` never misses the wakeup.
        self.released.notify_waiters();
        generation
    }

    /// The attachment or route of the same leased device changed (handoff, reconnect, or brief Wi-Fi sleep).
    /// Invalidates attachment-bound observations and streams without revoking lease ownership of in-flight work.
    ///
    /// Requires a [`crate::core::conn::GateAdvanceToken`] (constructible only inside `core::conn`).
    pub(crate) fn advance_attachment(&self, _token: crate::core::conn::GateAdvanceToken) -> u64 {
        let generation = {
            let mut s = self.lock();
            s.generation += 1;
            s.generation
        };
        self.released.notify_waiters();
        generation
    }

    #[cfg(test)]
    pub(crate) fn advance_for_test(&self, hold: Option<crate::lease::Hold>) -> u64 {
        let generation = {
            let mut s = self.lock();
            s.lease_generation += 1;
            s.generation += 1;
            s.hold = hold;
            s.generation
        };
        self.released.notify_waiters();
        generation
    }

    #[cfg(test)]
    pub(crate) fn advance_attachment_for_test(&self) -> u64 {
        let generation = {
            let mut s = self.lock();
            s.generation += 1;
            s.generation
        };
        self.released.notify_waiters();
        generation
    }

    /// `Err`: a switch is under way. For requests that hold the device lock throughout
    pub fn check_open(&self) -> Result<(), String> {
        if self.lock().is_closed() { Err(switching()) } else { Ok(()) }
    }

    /// Lets work in, unless a switch is under way. Taken with the device lock held, after the device was looked up
    pub fn admit(self: &Arc<Self>, long: Option<Long>) -> Result<Pass, String> {
        let mut s = self.lock();
        if s.is_closed() {
            return Err(switching());
        }
        let id = long.map(|what| {
            s.next += 1;
            let id = s.next;
            s.long.push((id, what));
            id
        });
        if id.is_none() {
            s.short += 1;
        }
        let hold = s.hold.clone();
        Ok(Pass {
            gate: self.clone(),
            lease_generation: s.lease_generation,
            generation: s.generation,
            epoch: *self.revoked.borrow(),
            long: id,
            _hold: hold,
        })
    }

    /// Closes the gate for an automatic handoff and revokes streams, returning a [`Handoff`] token.
    ///
    /// Returns `None` immediately without closing or revoking if shutdown has begun. If long work or another closer
    /// (such as an active [`SwitchGuard`]) is already holding the gate, records `wake` and returns `None` so the
    /// supervisor retries as soon as the last blocker drops.
    pub fn try_pause_for_handoff(&self, wake: &Arc<tokio::sync::Notify>) -> Option<Handoff<'_>> {
        let mut s = self.lock();
        if s.shutting_down {
            return None;
        }
        if !s.long.is_empty() || !s.closers.is_empty() {
            s.handoff_wake = Some(wake.clone());
            return None;
        }
        let id = s.push_closer(CloseKind::Handoff);
        self.revoke_streams();
        Some(Handoff { _token: CloseToken { gate: self, id } })
    }

    /// Permanently closes the gate for daemon shutdown and clears any deferred handoff wakeup.
    ///
    /// Irreversible: dropping any in-flight [`SwitchGuard`] or [`Handoff`] afterwards never reopens the gate.
    /// Returns a [`ShutdownWitness`] authorizing [`crate::core::ConnectionState::take_lease_for_shutdown`].
    /// Callers remain responsible for revoking active streams via [`Self::revoke_streams`].
    pub(crate) fn close_for_shutdown(&self) -> ShutdownWitness {
        {
            let mut s = self.lock();
            s.shutting_down = true;
            s.handoff_wake = None;
        }
        // Wake any `drain_while_generation` waiter after updating `shutting_down` so it drops its closer immediately.
        self.released.notify_waiters();
        ShutdownWitness(())
    }

    /// Closes the gate for a switch and returns a [`SwitchGuard`] that releases its closer token on drop.
    ///
    /// If shutdown has begun, returns [`CloseError::ShuttingDown`]. If long work (re-signing, installing) is under
    /// way, leaves the gate unchanged and returns [`CloseError::LongWork`]. If a [`Handoff`] already holds a closer
    /// token, stacks a second token so the gate stays closed until both drop.
    pub(crate) fn close_guard(&self) -> Result<SwitchGuard<'_>, CloseError> {
        let mut s = self.lock();
        if s.shutting_down {
            return Err(CloseError::ShuttingDown);
        }
        if !s.long.is_empty() {
            return Err(CloseError::LongWork(s.long.iter().map(|(_, w)| *w).collect()));
        }
        let id = s.push_closer(CloseKind::Switch);
        Ok(SwitchGuard { _token: CloseToken { gate: self, id } })
    }

    /// Ends the streams of the passes held now
    pub fn revoke_streams(&self) {
        self.revoked.send_modify(|e| *e += 1);
    }

    /// The work let in that is still going on, short and long
    pub fn in_progress(&self) -> usize {
        let s = self.lock();
        s.short + s.long.len()
    }

    /// The short work let in that is still going on
    fn short(&self) -> usize {
        self.lock().short
    }

    /// Waits up to `within` for the short work's passes to go. Long work isn't waited for: a switch is refused while
    /// there is any ([`Self::close_guard`]), a daemon stopping doesn't wait for it. `Err`: how many are still held
    pub async fn drain(&self, within: Duration) -> Result<(), usize> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.short() == 0 {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return match self.short() {
                    0 => Ok(()),
                    left => Err(left),
                };
            }
        }
    }

    /// Like [`Self::drain`], but returns [`DrainOutcome::Superseded`] immediately if `generation` advances past
    /// `expected_gen` or daemon shutdown begins while waiting, so an automatic handoff drops its [`Handoff`] closer
    /// right away instead of keeping a newly selected device's gate closed for up to `within`.
    pub(crate) async fn drain_while_generation(&self, within: Duration, expected_gen: u64) -> DrainOutcome {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let s = self.lock();
                if s.shutting_down || s.generation != expected_gen {
                    return DrainOutcome::Superseded;
                }
                if s.short == 0 {
                    return DrainOutcome::Drained;
                }
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                let s = self.lock();
                return if s.shutting_down || s.generation != expected_gen {
                    DrainOutcome::Superseded
                } else if s.short == 0 {
                    DrainOutcome::Drained
                } else {
                    DrainOutcome::TimedOut(s.short)
                };
            }
        }
    }
}

impl Pass {
    /// Whether the exact attachment it was taken under is still active (no handoff, blink, or lease change)
    pub fn current(&self) -> bool {
        self.gate.generation() == self.generation
    }

    /// Whether the device lease it was taken under is still held (survives same-device route changes or Wi-Fi blinks,
    /// but turns false once the lease is replaced or released)
    pub fn same_lease(&self) -> bool {
        self.gate.lease_generation() == self.lease_generation
    }

    /// Whether streams under this pass have already been revoked ([`Gate::revoke_streams`])
    pub fn is_revoked(&self) -> bool {
        *self.gate.revoked.borrow() != self.epoch
    }

    /// Resolves once the streams of this pass are to end ([`Gate::revoke_streams`])
    pub async fn revoked(&self) {
        let mut rx = self.gate.revoked.subscribe();
        let _ = rx.wait_for(|e| *e != self.epoch).await;
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let wake = {
            let mut s = self.gate.lock();
            match self.long {
                Some(id) => {
                    s.long.retain(|(i, _)| *i != id);
                    s.take_handoff_wake_if_ready()
                }
                None => {
                    s.short = s.short.saturating_sub(1);
                    None
                }
            }
        };
        if let Some(wake) = wake {
            wake.notify_one();
        }
        self.gate.released.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closed, nothing new gets in; a long piece of work is named; draining waits for the short ones and gives up at
    /// its deadline
    #[tokio::test]
    async fn a_closed_gate_drains_with_a_deadline() {
        let gate = Arc::new(Gate::default());
        let short = gate.admit(None).unwrap();
        let resign = gate.admit(Some(Long::Resign)).unwrap();
        assert_eq!(gate.close_guard().unwrap_err(), CloseError::LongWork(vec![Long::Resign]));
        gate.check_open().unwrap();
        drop(resign);
        let guard = gate.close_guard().expect("gone once dropped");
        assert!(gate.admit(None).is_err() && gate.check_open().is_err());
        let p = gate.clone();
        let t = tokio::spawn(async move { p.drain(Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t.is_finished(), "waits for the short one");
        t.abort();
        assert_eq!(gate.drain(Duration::from_millis(100)).await, Err(1), "the short one is still held");
        let g = gate.clone();
        let t = tokio::spawn(async move { g.drain(Duration::from_secs(15)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(short);
        assert_eq!(t.await.unwrap(), Ok(()));
        drop(guard);
        gate.check_open().unwrap();

        // Shutdown draining waits for short work, not long work.
        let short2 = gate.admit(None).unwrap();
        let resign2 = gate.admit(Some(Long::Resign)).unwrap();
        gate.close_for_shutdown();
        let g = gate.clone();
        let t = tokio::spawn(async move { g.drain(Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t.is_finished(), "waits for the short one, not for the long one");
        drop(short2);
        assert_eq!(t.await.unwrap(), Ok(()), "drains once short work ends even while long work stays held");
        drop(resign2);
    }

    /// A pass knows when its lease is no longer the one held, and when its stream is to end
    #[tokio::test]
    async fn a_pass_follows_its_lease_and_its_stream() {
        let gate = Arc::new(Gate::default());
        let p = gate.admit(None).unwrap();
        assert!(p.current() && p.same_lease());
        let ended = tokio::time::timeout(Duration::from_millis(50), p.revoked()).await;
        assert!(ended.is_err(), "not revoked yet");
        gate.revoke_streams();
        tokio::time::timeout(Duration::from_secs(1), p.revoked()).await.unwrap();
        gate.advance_attachment_for_test();
        assert!(!p.current() && p.same_lease(), "attachment change invalidates observations/streams but keeps lease");
        gate.advance_for_test(None);
        assert!(!p.current() && !p.same_lease());
        let later = gate.admit(None).unwrap();
        assert!(later.current() && later.same_lease());
        tokio::time::timeout(Duration::from_millis(50), later.revoked()).await.expect_err("taken after the revocation");
    }

    /// `close_guard` refuses when long work is active without closing the gate, and its RAII guard reopens the gate on
    /// drop (early return, future cancellation, or unwind)
    #[test]
    fn switch_guard_reopens_gate_on_drop_and_leaves_open_when_long_work_runs() {
        let gate = Arc::new(Gate::default());
        let install = gate.admit(Some(Long::Install)).unwrap();
        assert_eq!(gate.close_guard().err(), Some(CloseError::LongWork(vec![Long::Install])));
        gate.check_open().expect("gate stays open when long work rejects a switch");
        drop(install);

        {
            let _guard = gate.close_guard().expect("no long work");
            assert!(gate.check_open().is_err(), "gate is closed while SwitchGuard is alive");
        }
        gate.check_open().expect("dropping SwitchGuard reopens the gate");

        let g = gate.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = g.close_guard().expect("close for unwind test");
            panic!("simulated failure during switch");
        }));
        assert!(res.is_err());
        gate.check_open().expect("unwinding through SwitchGuard reopens the gate");
    }

    /// Overlapping `Handoff` and `SwitchGuard` keep the gate closed regardless of drop order, and a handoff blocked by
    /// an active `SwitchGuard` does not revoke streams and is woken once that switch guard drops.
    #[tokio::test]
    async fn overlapping_handoff_and_switch_guard_keep_gate_closed_until_last_drops() {
        let gate = Arc::new(Gate::default());
        let wake = Arc::new(tokio::sync::Notify::new());

        // Drop order 1: Handoff drops before SwitchGuard.
        let handoff = gate.try_pause_for_handoff(&wake).expect("open gate admits handoff");
        assert!(gate.check_open().is_err() && gate.admit(None).is_err());
        let switch = gate.close_guard().expect("switch guard stacks on top of active handoff");
        drop(handoff);
        assert!(
            gate.check_open().is_err() && gate.admit(None).is_err(),
            "dropping Handoff must not reopen the gate while SwitchGuard is still held"
        );
        drop(switch);
        gate.check_open().expect("gate reopens once last closer drops");

        // Drop order 2: SwitchGuard drops before Handoff.
        let handoff = gate.try_pause_for_handoff(&wake).expect("open gate admits handoff");
        let switch = gate.close_guard().expect("switch guard stacks on top of active handoff");
        drop(switch);
        assert!(
            gate.check_open().is_err() && gate.admit(None).is_err(),
            "dropping SwitchGuard must not reopen the gate while Handoff is still held"
        );
        drop(handoff);
        gate.check_open().expect("gate reopens once Handoff drops");

        // Reverse acquisition order: SwitchGuard active -> try_pause_for_handoff returns None without revoking streams,
        // registers `wake`, and notifies `wake` once the SwitchGuard drops.
        let stream = gate.admit(None).unwrap();
        let switch = gate.close_guard().expect("open gate admits switch guard");
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        assert!(gate.try_pause_for_handoff(&wake).is_none(), "handoff must not stack onto an active SwitchGuard");
        assert!(!stream.is_revoked(), "refused handoff must not revoke streams");
        tokio::select! {
            biased;
            () = &mut notified => panic!("handoff_wake must not fire while SwitchGuard is still held"),
            () = tokio::task::yield_now() => {}
        }
        drop(switch);
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("dropping the last closer must wake a deferred handoff");
        gate.check_open().expect("gate is open after SwitchGuard drops");
        let handoff = gate.try_pause_for_handoff(&wake).expect("handoff succeeds after SwitchGuard drops");
        assert!(stream.is_revoked(), "accepted handoff revokes streams");
        drop(handoff);
        drop(stream);
        gate.check_open().unwrap();
    }

    /// Shutdown closure is irreversible across normal drops, task cancellation, and panic unwinds, clears deferred
    /// handoff wakes, and rejects subsequent `close_guard` / `try_pause_for_handoff` calls.
    #[tokio::test]
    async fn shutdown_close_is_irreversible_across_guard_drops_cancels_and_panics() {
        // (a) Normal drop of both Handoff and SwitchGuard after shutdown.
        let gate = Arc::new(Gate::default());
        let wake = Arc::new(tokio::sync::Notify::new());
        let handoff = gate.try_pause_for_handoff(&wake).expect("handoff");
        let switch = gate.close_guard().expect("switch");
        gate.close_for_shutdown();
        drop(handoff);
        assert!(gate.check_open().is_err() && gate.admit(None).is_err());
        drop(switch);
        assert!(
            gate.check_open().is_err() && gate.admit(None).is_err() && gate.admit(Some(Long::Install)).is_err(),
            "dropping all guards after shutdown must never reopen the gate"
        );
        assert_eq!(gate.close_guard().unwrap_err(), CloseError::ShuttingDown);
        assert!(gate.try_pause_for_handoff(&wake).is_none());

        // (b) Aborting a spawned task holding SwitchGuard after shutdown.
        let gate = Arc::new(Gate::default());
        let acquired = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let acq = acquired.clone();
        let task = tokio::spawn(async move {
            let _guard = g.close_guard().expect("switch guard");
            acq.notify_one();
            std::future::pending::<()>().await;
        });
        tokio::time::timeout(Duration::from_secs(1), acquired.notified()).await.unwrap();
        gate.close_for_shutdown();
        task.abort();
        let _ = task.await;
        assert!(gate.check_open().is_err() && gate.admit(None).is_err(), "aborted guard must not reopen shutdown gate");

        // (c) Panic unwind dropping SwitchGuard after shutdown.
        let gate = Arc::new(Gate::default());
        let g = gate.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = g.close_guard().expect("switch guard");
            g.close_for_shutdown();
            panic!("simulated panic during shutdown");
        }));
        assert!(res.is_err());
        assert!(gate.check_open().is_err() && gate.admit(None).is_err(), "unwound guard must not reopen shutdown gate");

        // (d) Shutdown clears deferred handoff_wake from both Long work and SwitchGuard without notifying.
        let gate = Arc::new(Gate::default());
        let wake = Arc::new(tokio::sync::Notify::new());
        let resign = gate.admit(Some(Long::Resign)).unwrap();
        assert!(gate.try_pause_for_handoff(&wake).is_none());
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        gate.close_for_shutdown();
        drop(resign);
        tokio::select! {
            biased;
            () = &mut notified => panic!("shutdown must suppress deferred long-work handoff wakeup"),
            () = tokio::task::yield_now() => {}
        }

        let gate = Arc::new(Gate::default());
        let wake = Arc::new(tokio::sync::Notify::new());
        let switch = gate.close_guard().expect("switch guard");
        assert!(gate.try_pause_for_handoff(&wake).is_none());
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        gate.close_for_shutdown();
        drop(switch);
        tokio::select! {
            biased;
            () = &mut notified => panic!("shutdown must suppress deferred closer handoff wakeup"),
            () = tokio::task::yield_now() => {}
        }
        assert!(gate.check_open().is_err());
    }

    /// Concurrent drainers (Handoff + SwitchGuard): cancelling one drainer preserves the other's closed gate, and
    /// dropping the last short pass wakes every waiting drainer via `notify_waiters`.
    #[tokio::test]
    async fn concurrent_drainers_and_cancellation_preserve_other_closers() {
        // Scenario 1: cancel SwitchGuard mid-drain while Handoff is still draining.
        let gate = Arc::new(Gate::default());
        let wake = Arc::new(tokio::sync::Notify::new());
        let p1 = gate.admit(None).unwrap();
        let p2 = gate.admit(None).unwrap();

        let handoff_ready = Arc::new(tokio::sync::Notify::new());
        let handoff_drained = Arc::new(tokio::sync::Notify::new());
        let release_handoff = Arc::new(tokio::sync::Notify::new());
        let t1 = {
            let g = gate.clone();
            let w = wake.clone();
            let ready = handoff_ready.clone();
            let drained = handoff_drained.clone();
            let release = release_handoff.clone();
            tokio::spawn(async move {
                let _handoff = g.try_pause_for_handoff(&w).expect("handoff");
                ready.notify_one();
                assert_eq!(g.drain(Duration::from_secs(5)).await, Ok(()));
                drained.notify_one();
                release.notified().await;
            })
        };
        tokio::time::timeout(Duration::from_secs(1), handoff_ready.notified()).await.unwrap();
        assert!(p1.is_revoked() && p2.is_revoked(), "handoff must revoke in-flight streams");

        let switch_ready = Arc::new(tokio::sync::Notify::new());
        let t2 = {
            let g = gate.clone();
            let ready = switch_ready.clone();
            tokio::spawn(async move {
                let _switch = g.close_guard().expect("switch guard stacks on handoff");
                ready.notify_one();
                let _ = g.drain(Duration::from_secs(5)).await;
            })
        };
        tokio::time::timeout(Duration::from_secs(1), switch_ready.notified()).await.unwrap();

        // Abort the switch drainer mid-drain: Handoff must keep the gate closed.
        t2.abort();
        let _ = t2.await;
        assert!(
            gate.check_open().is_err() && gate.admit(None).is_err(),
            "aborting SwitchGuard mid-drain must not reopen Handoff's gate"
        );

        drop(p1);
        drop(p2);
        tokio::time::timeout(Duration::from_secs(1), handoff_drained.notified())
            .await
            .expect("Handoff drainer must complete once short passes drop");
        assert!(gate.check_open().is_err(), "gate stays closed while Handoff is still held after drain");
        release_handoff.notify_one();
        t1.await.unwrap();
        gate.check_open().expect("gate reopens once Handoff drops");

        // Scenario 2: two concurrent drainers both wake when the last short pass drops (`notify_waiters`).
        let p = gate.admit(None).unwrap();
        let _handoff = gate.try_pause_for_handoff(&wake).expect("handoff");
        let _switch = gate.close_guard().expect("switch");
        let g1 = gate.clone();
        let g2 = gate.clone();
        let d1 = tokio::spawn(async move { g1.drain(Duration::from_secs(5)).await });
        let d2 = tokio::spawn(async move { g2.drain(Duration::from_secs(5)).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!d1.is_finished() && !d2.is_finished(), "both drainers must be parked on released");
        drop(p);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(500), d1).await.expect("first drainer wakes").unwrap(),
            Ok(())
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(500), d2).await.expect("second drainer wakes").unwrap(),
            Ok(())
        );
    }
}
