//! The screen's elements through remoteAXService ([`ictl_ax`]), without WebDriverAgent: the session lives on the
//! tunnel like the HID session, and is opened again when the phone closed it.

use std::time::{Duration, Instant};

use ictl_ax::{Element, ObjectRef};
use idevice::ReadWrite;

use crate::{DeviceError, Result, Tunnel, limit};

pub type AxSession = ictl_ax::Session<Box<dyn ReadWrite>>;

/// The handshake answers in tens of milliseconds over USB
const CONNECT_WAIT: Duration = Duration::from_secs(8);
/// A walk of the app reads at most this many elements, within this long
const WALK_LIMIT: usize = 400;
const WALK_BUDGET: Duration = Duration::from_secs(4);
/// At most this many of SpringBoard's elements are read over the app (the status bar and what covers the app)
const OVERLAY_LIMIT: usize = 80;
const OVERLAY_BUDGET: Duration = Duration::from_secs(2);

impl From<ictl_ax::AxError> for DeviceError {
    fn from(e: ictl_ax::AxError) -> Self {
        match e {
            ictl_ax::AxError::Timeout(what) => Self::AxUnanswered(format!("remoteAXService: {what}").into()),
            other => Self::Idevice(other.to_string()),
        }
    }
}

/// After axauditd is ended, how long launchd is given before the next connection starts it again
const AX_DAEMON_RESTART: Duration = Duration::from_secs(1);

/// SpringBoard's process number is looked up again this long after it was found: a respring gives it a new one, and
/// the frontmost app would then not be known as SpringBoard (a tunnel can last for days). Matched to the daemon's
/// 10-minute PID cache TTL; if reading SpringBoard's elements ever fails it is re-queried immediately anyway.
const SPRINGBOARD_RECHECK: Duration = Duration::from_secs(600);

/// A process number found at `found` is still the one to go by at `now`
fn still_fresh(found: Instant, now: Instant) -> bool {
    now.saturating_duration_since(found) < SPRINGBOARD_RECHECK
}

/// Whether `app_pid` matches the known SpringBoard process number.
fn is_springboard_front(springboard: Option<i64>, app_pid: i64) -> bool {
    springboard == Some(app_pid)
}

/// The phone's process behind remoteAXService
pub fn is_ax_daemon(exe: &str) -> bool {
    exe.ends_with("/AccessibilityAudit.framework/Support/axauditd")
}

/// One read of the screen
#[derive(Debug, Clone)]
pub struct AxScreen {
    /// The frontmost application's tree, its element first
    pub app: Vec<Element>,
    /// Whether the walk reached the end rather than a node or time limit.
    pub app_complete: bool,
    /// Why [`Self::app_complete`] is false, when the walk stopped early
    pub app_cutoff: Option<ictl_ax::WalkCutoff>,
    /// What SpringBoard shows over the app (alerts, banners, its status bar); empty when SpringBoard is the app
    pub overlays: Vec<Element>,
    pub overlays_complete: bool,
    /// Why [`Self::overlays_complete`] is false, when reading overlays stopped early
    pub overlays_cutoff: Option<ictl_ax::WalkCutoff>,
    pub app_pid: i64,
    /// SpringBoard is the app in front (the home screen, the lock screen, or a question it asks over an app)
    pub springboard_front: bool,
    /// When the screen was read
    pub at: Instant,
}

impl Tunnel {
    /// Whether the phone offers remoteAXService (iOS 27 with the developer disk image)
    pub fn ax_supported(&self) -> bool {
        self.handshake.services.contains_key(ictl_ax::SERVICE)
    }

    pub fn ax_open(&self) -> bool {
        self.ax.as_ref().is_some_and(|s| !s.is_closed())
    }

    /// The session, opened (again) if needed
    pub async fn ax(&mut self) -> Result<&AxSession> {
        if !self.ax_open() {
            self.ax = None;
            self.ax_empty_pid = None;
            self.springboard_app = None;
            let port = self
                .handshake
                .services
                .get(ictl_ax::SERVICE)
                .map(|s| s.port)
                .ok_or_else(|| DeviceError::Idevice(format!("the phone offers no {}", ictl_ax::SERVICE)))?;
            // the tunnel's own connect has no time limit: one that doesn't come is the tunnel's fault (a timeout, the
            // tunnel is rebuilt), not the accessibility daemon's
            let adapter = &mut self.adapter;
            let stream: Box<dyn ReadWrite> = Box::new(
                limit(
                    ictl_l10n::text!("连接无障碍服务的端口", "connect to the accessibility service's port"),
                    CONNECT_WAIT,
                    async { Ok(adapter.connect(port).await?) },
                )
                .await?,
            );
            let s = limit(
                ictl_l10n::text!("连接无障碍服务", "connect to the accessibility service"),
                CONNECT_WAIT,
                async { Ok(AxSession::connect(stream, CONNECT_WAIT).await?) },
            )
            .await
            .map_err(|e| match e {
                DeviceError::Timeout(what) => DeviceError::AxUnanswered(what),
                e => e,
            })?;
            self.ax = Some(s);
        }
        Ok(self.ax.as_ref().expect("just opened"))
    }

    /// Closes the session (the phone turns its accessibility runtime off for us)
    pub async fn close_ax(&mut self) {
        self.ax_empty_pid = None;
        self.springboard_app = None;
        if let Some(s) = self.ax.take() {
            s.close().await;
        }
    }

    /// The screen's elements as they are now: a walk of the frontmost app's tree, and (with `overlays`)
    /// SpringBoard's elements over the app. `wait` bounds a session's opening and the first request (an app that just came up builds its
    /// accessibility tree first)
    pub async fn ax_screen(&mut self, wait: Duration, overlays: bool) -> Result<AxScreen> {
        let sb = self.springboard_pid().await;
        let reused = self.ax_open();
        let (mut app, walk_deadline, (mut elements, mut app_cutoff)) = {
            let s = self.ax().await?;
            let app = frontmost(s, wait).await?;
            let walk_deadline = Instant::now() + WALK_BUDGET;
            (app, walk_deadline, s.walk_report(app, WALK_LIMIT, WALK_BUDGET, 0).await?)
        };
        // A session that lived through the phone locking reads the app's element alone from then on (the passcode
        // keypad up, a new session read 15 elements): read again on a new one. Skip the reconnect when the first walk
        // already hit `WalkCutoff::Timeout` (keep what was read instead of burning a second full budget), on a
        // brand-new session for len == 1, or for a non-SpringBoard app (e.g. a game) recently confirmed empty on this
        // session; 0 elements (without timeout) retries once on a fresh session using only the remaining budget.
        let now = Instant::now();
        if should_reconnect_ax(elements.len(), app_cutoff, reused, self.ax_empty_pid, app.pid, now)
            && let Some(rem) = remaining_budget(walk_deadline, now)
        {
            tracing::debug!("remoteAXService: app {} reads empty, reconnecting ({rem:?} budget left)", app.pid);
            let prev = elements;
            self.close_ax().await;
            let s = self.ax().await?;
            app = frontmost(s, wait.min(rem)).await?;
            if let Some(walk_rem) = remaining_budget(walk_deadline, Instant::now()) {
                let (retry_els, retry_cutoff) = s.walk_report(app, WALK_LIMIT, walk_rem, 0).await?;
                if retry_els.is_empty() && !prev.is_empty() && retry_cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
                    elements = prev;
                    app_cutoff = retry_cutoff;
                } else {
                    elements = retry_els;
                    app_cutoff = retry_cutoff;
                }
            } else {
                elements = prev;
                app_cutoff = Some(ictl_ax::WalkCutoff::Timeout);
            }
        }
        if let Some(reason) = app_cutoff {
            tracing::debug!("remoteAXService: walk cut ({reason:?}) at {} elements", elements.len());
        }
        if elements.is_empty() {
            tracing::debug!("remoteAXService: app {} reads no elements on a new session either", app.pid);
            return Err(nothing_read());
        }
        let (overlays, overlays_cutoff) =
            if overlays { self.ax_overlays_report(app.pid).await } else { (Vec::new(), None) };
        // reading the overlays may have found SpringBoard's number anew (it had restarted)
        let sb = self.springboard.map(|(_, p)| p).or(sb);
        let springboard_front = sb == Some(app.pid);
        let now = Instant::now();
        self.ax_empty_pid =
            next_empty_pid(self.ax_empty_pid, elements.len(), app_cutoff, springboard_front, app.pid, now);
        Ok(AxScreen {
            app: elements,
            app_complete: app_cutoff.is_none(),
            app_cutoff,
            overlays,
            overlays_complete: overlays_cutoff.is_none(),
            overlays_cutoff,
            app_pid: app.pid,
            springboard_front,
            at: now,
        })
    }

    /// Lightweight system-alert read: checks the frontmost PID first.
    /// - When a regular app is in front (`app_pid != SpringBoard`), skips walking the app's tree
    ///   entirely and only reads SpringBoard overlays (`OVERLAY_LIMIT`, `STATUS_BAR` pruned).
    /// - When SpringBoard itself is in front (Home screen or a SpringBoard permission dialog),
    ///   walks SpringBoard with `WALK_LIMIT` / `WALK_BUDGET` (`STATUS_BAR` pruned) so crowded
    ///   home screens aren't silently truncated, reuses `should_reconnect_ax` for empty-tree
    ///   retries, and returns `nothing_read` on a persistent 0-element read so `restart_stuck_ax`
    ///   can recover a stuck `axauditd`. Intentionally leaves `ax_empty_pid` untouched (the next
    ///   [`Self::ax_screen`] clears it whenever SpringBoard is in front).
    pub async fn ax_system_alert(&mut self, wait: Duration) -> Result<AxScreen> {
        let mut sb = self.springboard_pid().await;
        let reused = self.ax_open();
        let mut app = {
            let s = self.ax().await?;
            frontmost(s, wait).await?
        };
        if sb != Some(app.pid) {
            let (overlays, overlays_cutoff) = self.ax_overlays_report(app.pid).await;
            sb = self.springboard.map(|(_, p)| p).or(sb);
            if sb != Some(app.pid) {
                return Ok(AxScreen {
                    app: Vec::new(),
                    app_complete: true,
                    app_cutoff: None,
                    overlays,
                    overlays_complete: overlays_cutoff.is_none(),
                    overlays_cutoff,
                    app_pid: app.pid,
                    springboard_front: false,
                    at: Instant::now(),
                });
            }
        }
        let prune = ictl_ax::tree::trait_bit::STATUS_BAR;
        let walk_deadline = Instant::now() + WALK_BUDGET;
        let (mut elements, mut app_cutoff) = {
            let s = self.ax().await?;
            s.walk_report(app, WALK_LIMIT, WALK_BUDGET, prune).await?
        };
        let now = Instant::now();
        if should_reconnect_ax(elements.len(), app_cutoff, reused, None, app.pid, now)
            && let Some(rem) = remaining_budget(walk_deadline, now)
        {
            tracing::debug!(
                "remoteAXService: SpringBoard {} reads empty on alert check, reconnecting ({rem:?} budget left)",
                app.pid
            );
            let prev = elements;
            self.close_ax().await;
            app = {
                let s = self.ax().await?;
                frontmost(s, wait.min(rem)).await?
            };
            // Another app may have come to the front during reconnect, or SpringBoard may have restarted under a new
            // PID; re-check against SpringBoard before walking or claiming `springboard_front: true`.
            if !is_springboard_front(sb, app.pid) {
                let (overlays, overlays_cutoff) = self.ax_overlays_report(app.pid).await;
                sb = self.springboard.map(|(_, p)| p).or(sb);
                if !is_springboard_front(sb, app.pid) {
                    return Ok(AxScreen {
                        app: Vec::new(),
                        app_complete: true,
                        app_cutoff: None,
                        overlays,
                        overlays_complete: overlays_cutoff.is_none(),
                        overlays_cutoff,
                        app_pid: app.pid,
                        springboard_front: false,
                        at: Instant::now(),
                    });
                }
            }
            if let Some(walk_rem) = remaining_budget(walk_deadline, Instant::now()) {
                let s = self.ax().await?;
                let (retry_els, retry_cutoff) = s.walk_report(app, WALK_LIMIT, walk_rem, prune).await?;
                if retry_els.is_empty() && !prev.is_empty() && retry_cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
                    elements = prev;
                    app_cutoff = retry_cutoff;
                } else {
                    elements = retry_els;
                    app_cutoff = retry_cutoff;
                }
            } else {
                elements = prev;
                app_cutoff = Some(ictl_ax::WalkCutoff::Timeout);
            }
        }
        if elements.is_empty() {
            return Err(nothing_read());
        }
        let springboard_front = is_springboard_front(sb, app.pid);
        Ok(AxScreen {
            app: elements,
            app_complete: app_cutoff.is_none(),
            app_cutoff,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: app.pid,
            springboard_front,
            at: Instant::now(),
        })
    }

    /// What SpringBoard shows over the app of process `app_pid` (alerts, banners, its status bar); empty when
    /// SpringBoard is that app, or can't be read
    pub async fn ax_overlays(&mut self, app_pid: i64) -> (Vec<Element>, bool) {
        let (els, cutoff) = self.ax_overlays_report(app_pid).await;
        (els, cutoff.is_none())
    }

    /// Same as [`Self::ax_overlays`], returning the specific [`ictl_ax::WalkCutoff`] when the walk stopped early
    pub async fn ax_overlays_report(&mut self, app_pid: i64) -> (Vec<Element>, Option<ictl_ax::WalkCutoff>) {
        let deadline = Instant::now() + OVERLAY_BUDGET;
        let mut tried = None;
        loop {
            let Some(sb) = self.springboard_pid().await else {
                return (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable));
            };
            if sb == app_pid {
                return (Vec::new(), None);
            }
            // found again under the same number: it didn't restart, and reading it again would only fail again
            if tried == Some(sb) {
                return (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable));
            }
            let Some(rem) = remaining_budget(deadline, Instant::now()) else {
                return (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout));
            };
            match self.springboard_elements(sb, rem).await {
                Ok(r) => return r,
                Err(e) => {
                    tracing::debug!("SpringBoard's elements: {e}");
                    self.springboard_app = None;
                    // it may have restarted under another number: found again, and read once more if so
                    self.springboard = None;
                    if tried.replace(sb).is_some() {
                        return (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable));
                    }
                }
            }
        }
    }

    /// The elements SpringBoard (process `sb`) shows: alerts, banners, the status bar
    async fn springboard_elements(
        &mut self,
        sb: i64,
        budget: Duration,
    ) -> Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)> {
        // Ensure the session is open first: reopening clears any stale `springboard_app` from a closed/abandoned one.
        let _ = self.ax().await?;
        let root = match self.springboard_app {
            Some(o) => o,
            None => {
                let o = self.ax().await?.app_object(sb).await?;
                self.springboard_app = Some(o);
                o
            }
        };
        let s = self.ax().await?;
        Ok(s.walk_children_report(root, OVERLAY_LIMIT, budget, ictl_ax::tree::trait_bit::STATUS_BAR).await?)
    }

    /// Ends axauditd, the phone's process behind remoteAXService; the next connection starts it again. It can get stuck
    /// (iPhone 15 Pro Max, iOS 27.2.1: after automatic unlocks and daemon restarts): every handshake then times out
    /// on `deviceAPIVersion`, a new session or tunnel doesn't help, and before this only replugging the phone did.
    /// Returns how many processes were ended (0: it wasn't running)
    pub async fn restart_ax_daemon(&mut self) -> Result<usize> {
        self.close_ax().await;
        let pids: Vec<u64> =
            self.processes().await?.into_iter().filter(|(_, exe)| is_ax_daemon(exe)).map(|(pid, _)| pid).collect();
        for pid in &pids {
            self.signal(*pid, 9).await?;
        }
        if !pids.is_empty() {
            tokio::time::sleep(AX_DAEMON_RESTART).await;
        }
        Ok(pids.len())
    }

    /// The frontmost app's process (one request, no walk)
    pub async fn ax_frontmost_pid(&mut self, wait: Duration) -> Result<i64> {
        let s = self.ax().await?;
        Ok(frontmost(s, wait).await?.pid)
    }

    /// SpringBoard's process, looked up again [`SPRINGBOARD_RECHECK`] after it was found
    async fn springboard_pid(&mut self) -> Option<i64> {
        let now = Instant::now();
        if let Some((found, pid)) = self.springboard
            && still_fresh(found, now)
        {
            return Some(pid);
        }
        let found = self
            .processes()
            .await
            .ok()?
            .into_iter()
            .find(|(_, exe)| exe.ends_with("/SpringBoard.app/SpringBoard"))
            .map(|(pid, _)| pid as i64);
        // another SpringBoard (it restarted): its application element is another one too
        if found != self.springboard.map(|(_, p)| p) {
            self.springboard_app = None;
        }
        self.springboard = found.map(|p| (now, p));
        found
    }
}

// SpringBoard's application element answers whichever app is in front: its children are the status bar's items
// and whatever it draws over the app; see `Tunnel::ax_overlays`

/// How long a remembered empty-app PID stays valid within one AX session (matches `ictl-daemon`'s `PidCache::FOR`)
const AX_EMPTY_PID_TTL: Duration = Duration::from_secs(10 * 60);

/// Returns the non-zero time remaining before `deadline`, or `None` once the budget is exhausted.
fn remaining_budget(deadline: Instant, now: Instant) -> Option<Duration> {
    let rem = deadline.saturating_duration_since(now);
    (!rem.is_zero()).then_some(rem)
}

/// Whether a read of `len` elements should close and reopen the accessibility session and try once more.
///
/// - A walk that already stopped due to [`ictl_ax::WalkCutoff::Timeout`] never triggers a reconnect, preserving any
///   partial elements already read instead of granting a second full walk budget.
/// - Zero elements (`len == 0`) without a timeout retries once on a fresh session (even if the current session was
///   freshly opened) before reporting `axauditd` stuck (#152), using only the remaining budget.
/// - A session kept across a phone lock can return only the app's root element (`len == 1`, `cutoff == None`) until
///   reconnected. A freshly opened session (`!reused`) cannot be stale in that way, and a non-SpringBoard app (e.g. a
///   game) recently confirmed empty on this session (`known_empty_pid`) should not trigger a reconnect on every read.
fn should_reconnect_ax(
    len: usize,
    cutoff: Option<ictl_ax::WalkCutoff>,
    reused: bool,
    known_empty_pid: Option<(Instant, i64)>,
    app_pid: i64,
    now: Instant,
) -> bool {
    if cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
        return false;
    }
    if len == 0 {
        return true;
    }
    if len > 1 || !reused {
        return false;
    }
    !known_empty_pid.is_some_and(|(at, p)| p == app_pid && now.saturating_duration_since(at) < AX_EMPTY_PID_TTL)
}

/// Updates the per-session remembered empty-app PID after a non-empty read.
///
/// Only complete reads (`cutoff.is_none()`) record an empty app PID; a timed-out or unreadable walk that happened to
/// return just the root element is never misclassified as an empty app. Relies on the phone locking switching the
/// frontmost app to SpringBoard (`springboard_front == true`), which clears the remembered PID so a post-lock stale
/// session still heals on reconnect. Bounded by [`AX_EMPTY_PID_TTL`] so a recycled PID on a long-lived session cannot
/// stay cached indefinitely.
fn next_empty_pid(
    current: Option<(Instant, i64)>,
    len: usize,
    cutoff: Option<ictl_ax::WalkCutoff>,
    springboard_front: bool,
    app_pid: i64,
    now: Instant,
) -> Option<(Instant, i64)> {
    if springboard_front || len > 1 {
        None
    } else if len == 1 && cutoff.is_none() {
        Some((now, app_pid))
    } else {
        current.filter(|(at, _)| now.saturating_duration_since(*at) < AX_EMPTY_PID_TTL)
    }
}

/// The frontmost app reads no elements at all, not even its own application element, on a new session too. axauditd
/// gets stuck this way as well (iPhone19,7, iOS 27.2.1): every app read empty, SpringBoard read as usual, with no
/// timeout, and neither a new session nor restarting the daemon helped; ending axauditd did. So it is told as the
/// service not answering ([`DeviceError::AxUnanswered`], read the same as before), which the daemon restarts it for.
/// Not to be confused with the lock screen under the HID screen stream (#126), which reads one element, the app's
fn nothing_read() -> DeviceError {
    DeviceError::AxUnanswered(ictl_l10n::text!("没有读到界面元素", "no screen elements read"))
}

/// The frontmost app's element, asked again for up to `wait` while the phone has none (between two apps)
async fn frontmost(s: &AxSession, wait: Duration) -> Result<ObjectRef> {
    let deadline = Instant::now() + wait;
    loop {
        match s.frontmost_app().await {
            Ok(app) => return Ok(app),
            Err(ictl_ax::AxError::Protocol(e)) if Instant::now() < deadline => {
                tracing::debug!("remoteAXService: no frontmost app yet: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod wedge_tests {
    use super::*;

    /// SpringBoard's number is gone by for 10 minutes, then looked up again (it gets a new one when it restarts)
    #[test]
    fn springboard_s_number_is_looked_up_again() {
        let t0 = Instant::now();
        assert_eq!(SPRINGBOARD_RECHECK, Duration::from_secs(600));
        assert!(still_fresh(t0, t0 + Duration::from_secs(300)));
        assert!(!still_fresh(t0, t0 + SPRINGBOARD_RECHECK));
        assert!(still_fresh(t0 + Duration::from_secs(5), t0), "a clock read before it: still fresh");
        assert!(is_springboard_front(Some(42), 42));
        assert!(!is_springboard_front(Some(42), 99));
        assert!(!is_springboard_front(None, 42));
    }

    /// remoteAXService not answering is an error of its own (the daemon restarts axauditd for it), worded as before
    #[test]
    fn an_unanswered_accessibility_service_is_told_apart_and_reads_as_a_timeout() {
        let e = DeviceError::from(ictl_ax::AxError::Timeout("deviceAPIVersion"));
        assert!(
            matches!(&e, DeviceError::AxUnanswered(w) if w.to_string() == "remoteAXService: deviceAPIVersion"),
            "{e:?}"
        );
        assert_eq!(e.to_string(), DeviceError::Timeout("remoteAXService: deviceAPIVersion".into()).to_string());
    }

    /// An app that reads no elements at all is axauditd stuck too (restarted for), and says what it said before
    #[test]
    fn an_app_read_with_no_elements_is_an_unanswered_accessibility_service() {
        let e = nothing_read();
        assert!(matches!(&e, DeviceError::AxUnanswered(_)), "{e:?}");
        let before = DeviceError::Timeout(ictl_l10n::text!("没有读到界面元素", "no screen elements read"));
        assert_eq!(e.to_string(), before.to_string());
    }

    /// Paths as the phone lists them (iOS 27.2.1); only axauditd itself is ended
    #[test]
    fn only_axauditd_is_the_accessibility_daemon() {
        assert!(is_ax_daemon("file:///System/Library/PrivateFrameworks/AccessibilityAudit.framework/Support/axauditd"));
        for other in [
            "file:///System/Library/PrivateFrameworks/AXAssetLoader.framework/Support/axassetsd",
            "file:///System/Library/CoreServices/AccessibilityUIServer.app/AccessibilityUIServer",
            "file:///System/Library/Frameworks/MediaAccessibility.framework/XPCServices/com.apple.accessibility.mediaaccessibilityd.xpc/com.apple.accessibility.mediaaccessibilityd",
        ] {
            assert!(!is_ax_daemon(other), "{other}");
        }
    }

    #[test]
    fn empty_non_springboard_app_does_not_reconnect_ax_every_read() {
        let t0 = Instant::now();
        // Fresh session: skips reconnect on len == 1, but len == 0 (without timeout) still retries once before blaming axauditd
        assert!(!should_reconnect_ax(1, None, false, None, 500, t0));
        assert!(should_reconnect_ax(0, None, false, None, 500, t0));
        // Reused session seeing an unknown app with len == 1 and complete walk reconnects once to rule out a post-lock stale session
        assert!(should_reconnect_ax(1, None, true, None, 500, t0));
        // After confirming the non-SpringBoard app is empty, remember its PID and skip further reconnects
        let remembered = next_empty_pid(None, 1, None, false, 500, t0);
        assert_eq!(remembered, Some((t0, 500)));
        assert!(!should_reconnect_ax(1, None, true, remembered, 500, t0 + Duration::from_secs(30)));
        // After AX_EMPTY_PID_TTL expires, PID reuse protection requires reconnecting once
        assert!(should_reconnect_ax(1, None, true, remembered, 500, t0 + AX_EMPTY_PID_TTL));
        // Switching to SpringBoard (e.g. phone locked) or another app still reconnects on len == 1
        assert!(should_reconnect_ax(1, None, true, remembered, 99, t0));
        // SpringBoard is never remembered as empty
        assert_eq!(next_empty_pid(remembered, 1, None, true, 99, t0), None);
        // Opening a native sheet inside the same app (len > 1) clears the remembered PID
        assert_eq!(next_empty_pid(remembered, 8, None, false, 500, t0), None);
        // Zero elements on a reused session (complete/unreadable) always retries even for a remembered empty app
        assert!(should_reconnect_ax(0, None, true, remembered, 500, t0));
        assert!(should_reconnect_ax(0, Some(ictl_ax::WalkCutoff::Unreadable), true, remembered, 500, t0));
    }

    /// P2 regression: a walk that timed out returning only the root element (or zero elements) must NOT trigger a
    /// reconnect with a second full walk budget — neither for a regular app nor for SpringBoard — and must not cache
    /// that app PID as genuinely empty; retries after a non-timeout empty walk only receive the remaining budget.
    #[test]
    fn timed_out_walk_never_reconnects_or_grants_second_budget() {
        let t0 = Instant::now();
        let timeout = Some(ictl_ax::WalkCutoff::Timeout);
        // Reused session, unknown app, len == 1 due to Timeout -> must keep the root element and NOT reconnect.
        assert!(!should_reconnect_ax(1, timeout, true, None, 500, t0));
        // SpringBoard alert branch (`known_empty_pid = None`), len == 1 due to Timeout -> must NOT reconnect.
        assert!(!should_reconnect_ax(1, timeout, true, None, 99, t0));
        // Zero elements due to Timeout -> budget already exhausted, must NOT reconnect for another 4s.
        assert!(!should_reconnect_ax(0, timeout, true, None, 500, t0));
        assert!(!should_reconnect_ax(0, timeout, false, None, 500, t0));
        // A timed-out walk that only read the root element must NOT mark the app as empty.
        assert_eq!(next_empty_pid(None, 1, timeout, false, 500, t0), None);
        // Remaining budget shrinks monotonically and yields `None` once the deadline is reached.
        let deadline = t0 + WALK_BUDGET;
        assert_eq!(remaining_budget(deadline, t0 + Duration::from_secs(1)), Some(Duration::from_secs(3)));
        assert_eq!(remaining_budget(deadline, deadline), None);
        assert_eq!(remaining_budget(deadline, deadline + Duration::from_millis(50)), None);
    }
}
