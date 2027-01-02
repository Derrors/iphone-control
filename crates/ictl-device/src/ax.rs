//! The screen's elements through remoteAXService ([`ictl_ax`]), without WebDriverAgent: the session lives on the
//! tunnel like the HID session, and is opened again when the phone closed it.

use std::time::{Duration, Instant};

use ictl_ax::{Element, ObjectRef};
use idevice::ReadWrite;

use crate::{DeviceError, Result, Tunnel, limit};

pub type AxSession = ictl_ax::Session<Box<dyn ReadWrite>>;

/// The handshake answers in tens of milliseconds over USB
const CONNECT_WAIT: Duration = Duration::from_secs(8);
/// Connecting to the service's port takes one round trip in the tunnel. No answer by now (the request is sent again
/// after 0.25, 0.75 and 1.75 s) and the tunnel is rebuilt, about a second; waiting the whole [`CONNECT_WAIT`] first
/// made the action take 9 s
const PORT_WAIT: Duration = Duration::from_secs(3);
/// A walk of the app reads at most this many elements, within this long
const WALK_LIMIT: usize = 400;
const WALK_BUDGET: Duration = Duration::from_secs(4);
/// At most this many of SpringBoard's elements are read over the app (the status bar and what covers the app)
const OVERLAY_LIMIT: usize = 80;
const OVERLAY_BUDGET: Duration = Duration::from_secs(2);

impl From<ictl_ax::AxError> for DeviceError {
    fn from(e: ictl_ax::AxError) -> Self {
        match e {
            ictl_ax::AxError::Timeout(detail) => Self::AxUnanswered {
                handshake: detail.op == ictl_ax::TimeoutOp::DeviceApiVersion,
                why: format!("remoteAXService: {detail}").into(),
            },
            ictl_ax::AxError::Io(ref io) if crate::is_tunnel_closed_io(io) => {
                Self::TunnelClosed(format!("remoteAXService: {io}"))
            }
            ictl_ax::AxError::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut => {
                Self::Timeout(format!("remoteAXService: {io}").into())
            }
            ictl_ax::AxError::ActionFailed { action, code } => Self::AxActionFailed { action, code },
            other => Self::Idevice(other.to_string()),
        }
    }
}

/// After axauditd is ended, how long launchd is given before the next connection starts it again
const AX_DAEMON_RESTART: Duration = Duration::from_secs(1);

/// SpringBoard's process number is looked up again this long after it was found: a respring gives it a new one, and
/// the frontmost app would then not be known as SpringBoard (a tunnel can last for days). Unlike `PidCache` (which maps
/// `pid -> bundle`, so a restarted process misses immediately), this caches `SpringBoard -> pid`, so reads without
/// overlays (`overlays = false`) cannot see a respring until either an overlay walk fails, a `processes()` call runs,
/// or this timer expires. Kept at 60 s (one `list_processes` RPC on the kept `AppServiceClient` connection at most once
/// per minute of active control); overlay reads detect a dead SpringBoard root and re-query immediately anyway.
const SPRINGBOARD_RECHECK: Duration = Duration::from_secs(60);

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

/// Cached SpringBoard identity, application element handle, and empty-app suppression PID for one tunnel.
#[derive(Debug, Default)]
pub(crate) struct SpringBoardCache {
    /// SpringBoard's PID and the instant it was observed.
    springboard: Option<(Instant, i64)>,
    /// SpringBoard's application element for the current `remoteAXService` session.
    springboard_app: Option<ObjectRef>,
    /// Non-SpringBoard app PID confirmed to have an empty AX tree in the current `remoteAXService` session.
    ax_empty_pid: Option<(Instant, i64)>,
}

impl SpringBoardCache {
    /// Currently cached SpringBoard PID regardless of TTL (no RPC).
    pub(crate) fn pid(&self) -> Option<i64> {
        self.springboard.map(|(_, p)| p)
    }

    /// Currently cached SpringBoard PID if still within [`SPRINGBOARD_RECHECK`] at `now`.
    pub(crate) fn fresh_pid(&self, now: Instant) -> Option<i64> {
        self.springboard.filter(|(found, _)| still_fresh(*found, now)).map(|(_, p)| p)
    }

    /// Updates cached SpringBoard PID from a process list at `now`, clearing `springboard_app` whenever the PID
    /// changed and clearing `ax_empty_pid` if it mistakenly remembered the new SpringBoard PID.
    pub(crate) fn observe_processes(&mut self, procs: &[(u64, String)], now: Instant) -> Option<i64> {
        let found =
            procs.iter().find(|(_, exe)| exe.ends_with("/SpringBoard.app/SpringBoard")).map(|(pid, _)| *pid as i64);
        if found != self.pid() {
            self.springboard_app = None;
        }
        if let Some(pid) = found
            && self.ax_empty_pid.is_some_and(|(_, p)| p == pid)
        {
            self.ax_empty_pid = None;
        }
        self.springboard = found.map(|p| (now, p));
        found
    }

    /// Clears cached SpringBoard PID and its application element handle (called when resolving or walking
    /// SpringBoard's root element fails).
    pub(crate) fn clear_springboard(&mut self) {
        self.springboard = None;
        self.springboard_app = None;
    }

    /// Clears per-AX-session handles (`springboard_app` and `ax_empty_pid`) when `remoteAXService` closes or reopens.
    pub(crate) fn on_ax_session_reset(&mut self) {
        self.ax_empty_pid = None;
        self.springboard_app = None;
    }
}

/// No more hit tests are made for a sheet after this long, per read. A hit test takes about 10 ms over USB and 130 ms
/// over Wi-Fi (iPhone16,2, iOS 27.3), and about 16 are needed the first time
const SHEET_BUDGET: Duration = Duration::from_secs(4);
/// How long one of them is waited for. Not cut short when [`SHEET_BUDGET`] ends: a hit test given up on makes the
/// session unusable for the next one (its late answer couldn't be told from that one's)
const SHEET_HIT_WAIT: Duration = Duration::from_millis(1500);

/// Where the sheets of other processes are, by process, as found at the last read
#[derive(Debug, Default)]
pub(crate) struct Sheets(std::collections::HashMap<i64, Sheet>);

#[derive(Debug, Clone, Copy, Default)]
struct Sheet {
    app_pid: i64,
    screen: (f64, f64),
    offset: Option<(f64, f64)>,
    /// How often in a row it couldn't be told, and when last
    failed: Option<(u32, Instant)>,
}

impl Sheets {
    /// What is known of `pid`'s sheet over `app_pid` on this screen: Some(where it was, if known), or None while it is
    /// too soon to ask again after it couldn't be told
    fn known(&self, pid: i64, app_pid: i64, screen: (f64, f64), now: Instant) -> Option<Option<(f64, f64)>> {
        let Some(s) = self.0.get(&pid).filter(|s| s.app_pid == app_pid && s.screen == screen) else {
            return Some(None);
        };
        let too_soon = s.failed.is_some_and(|(n, at)| now.saturating_duration_since(at) < sheet_retry(n));
        (!too_soon).then_some(s.offset)
    }

    /// Remembers what a read found out. Only one app is in front: the others' sheets are forgotten
    fn found(&mut self, pid: i64, app_pid: i64, screen: (f64, f64), offset: Option<(f64, f64)>, now: Instant) {
        self.0.retain(|_, s| s.app_pid == app_pid && s.screen == screen);
        let s = self.0.entry(pid).or_insert(Sheet { app_pid, screen, ..Default::default() });
        s.failed = offset.is_none().then(|| (s.failed.map_or(1, |(n, _)| n.saturating_add(1)), now));
        s.offset = offset;
    }
}

/// How long after the `n`th failure in a row a sheet is left alone. The first is retried at once: a sheet sliding in
/// can't be measured, and what waits for it to settle reads the screen again right away
fn sheet_retry(n: u32) -> Duration {
    match n {
        0 | 1 => Duration::ZERO,
        2..=4 => Duration::from_millis(250),
        5..=7 => Duration::from_secs(2),
        _ => Duration::from_secs(30),
    }
}

/// Hit tests against one sheet's elements ([`ictl_ax::offset::Hits`])
struct SheetHits<'a> {
    ax: &'a AxSession,
    display: Option<i64>,
    sheet: &'a ictl_ax::node::Unplaced,
    /// Elements the read didn't list, asked before
    unlisted: std::collections::HashMap<u64, ictl_ax::offset::Hit>,
    deadline: Instant,
    asked: u32,
}

impl SheetHits<'_> {
    fn wait(&self) -> std::result::Result<Duration, ()> {
        remaining_budget(self.deadline, Instant::now()).map(|_| SHEET_HIT_WAIT).ok_or(())
    }
}

impl ictl_ax::offset::Hits for SheetHits<'_> {
    async fn at(&mut self, x: f64, y: f64) -> std::result::Result<ictl_ax::offset::Hit, ()> {
        use ictl_ax::offset::{Hit, same_frame};
        self.asked += 1;
        let top = self.ax.element_at_within(x, y, self.display, self.wait()?).await.map_err(|_| ())?;
        let Some(o) = top.filter(|o| o.pid == self.sheet.pid) else { return Ok(Hit::Other) };
        if self.sheet.keyboard.contains(&o.id) {
            return Ok(Hit::Other);
        }
        if let Some((_, f)) = self.sheet.targets.iter().find(|(t, _)| t.id == o.id) {
            return Ok(Hit::Element(*f));
        }
        if let Some(hit) = self.unlisted.get(&o.id) {
            return Ok(*hit);
        }
        let attrs = [ictl_ax::tree::attr::FRAME as i64];
        let e = self.ax.element_attrs_within(o, &attrs, self.wait()?).await.map_err(|_| ())?;
        let hit = match e.and_then(|e| e.frame) {
            // a text view answers with a view inside it of the same frame
            Some(f) => match self.sheet.targets.iter().find(|(_, t)| same_frame(*t, f)) {
                Some((_, t)) => Hit::Element(*t),
                None => Hit::Unlisted(f),
            },
            None => Hit::Other,
        };
        self.unlisted.insert(o.id, hit);
        Ok(hit)
    }
}

/// What SpringBoard draws over an app (alerts, banners, its status bar), together with any early cutoff and
/// SpringBoard's current cached PID (which may have been refreshed or cleared while reading overlays).
#[derive(Debug, Clone, Default)]
pub struct AxOverlays {
    pub elements: Vec<Element>,
    pub cutoff: Option<ictl_ax::WalkCutoff>,
    pub springboard_pid: Option<i64>,
}

impl AxOverlays {
    /// Whether SpringBoard drew any non-status-bar element (alert, banner, etc.).
    pub fn has_overlay(&self) -> bool {
        self.elements.iter().any(|e| e.traits & ictl_ax::tree::trait_bit::STATUS_BAR == 0)
    }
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

impl AxScreen {
    /// Applies freshly read [`AxOverlays`] onto this screen snapshot, updating `overlays`, `overlays_complete`,
    /// `overlays_cutoff`, and `springboard_front` (recomputed from `overlays.springboard_pid`).
    ///
    /// Returns `true` if `springboard_front` changed (for example, a respring gave SpringBoard a new PID matching
    /// `self.app_pid`, or cleared a dead PID that had matched `self.app_pid`).
    pub fn apply_overlays(&mut self, overlays: AxOverlays) -> bool {
        let was_sb = self.springboard_front;
        self.springboard_front = is_springboard_front(overlays.springboard_pid, self.app_pid);
        self.overlays = overlays.elements;
        self.overlays_complete = overlays.cutoff.is_none();
        self.overlays_cutoff = overlays.cutoff;
        self.springboard_front != was_sb
    }
}

impl Tunnel {
    /// Whether the phone offers remoteAXService (iOS 27 with the developer disk image)
    pub fn ax_supported(&self) -> bool {
        self.handshake.services.contains_key(ictl_ax::SERVICE)
    }

    pub fn ax_open(&self) -> bool {
        self.ax.as_ref().is_some_and(|s| !s.is_closed())
    }

    /// Configured per-request reply timeout for `remoteAXService` calls on this tunnel.
    pub fn ax_request_timeout(&self) -> Duration {
        self.ax_request_timeout
    }

    /// Handshake timeout for opening a fresh `remoteAXService` session: at least [`CONNECT_WAIT`], expanding if
    /// `ax_request_timeout` is configured larger (a stalled foreground app can also block `deviceAPIVersion`).
    fn ax_connect_wait(&self) -> Duration {
        CONNECT_WAIT.max(self.ax_request_timeout)
    }

    /// Walk budget for reading the frontmost app's tree: at least [`WALK_BUDGET`], and always at least
    /// `ax_request_timeout + 2 s` so a stalled root hits the per-request reply timeout (`AxUnanswered`) instead of
    /// collapsing into an empty `WalkCutoff::Timeout` (`AxEmpty`), while still leaving room to walk children once a
    /// brief stall clears.
    fn ax_walk_budget(&self) -> Duration {
        WALK_BUDGET.max(self.ax_request_timeout + Duration::from_secs(2))
    }

    /// The session, opened (again) if needed
    pub async fn ax(&mut self) -> Result<&AxSession> {
        self.ax_within(Instant::now() + self.ax_connect_wait()).await
    }

    /// Opens (or reuses) the accessibility session, bounding both port connection and DTX handshake to `deadline`.
    async fn ax_within(&mut self, deadline: Instant) -> Result<&AxSession> {
        if !self.ax_open() {
            self.ax = None;
            self.ax_cache.on_ax_session_reset();
            let port = self
                .handshake
                .services
                .get(ictl_ax::SERVICE)
                .map(|s| s.port)
                .ok_or_else(|| DeviceError::Idevice(format!("the phone offers no {}", ictl_ax::SERVICE)))?;
            let rem1 = remaining_budget(deadline, Instant::now()).ok_or_else(|| DeviceError::AxUnanswered {
                why: ictl_l10n::text!("连接无障碍服务", "connect to the accessibility service"),
                handshake: true,
            })?;
            // the tunnel's own connect has no time limit: one that doesn't come is the tunnel's fault (a timeout, the
            // tunnel is rebuilt), not the accessibility daemon's
            let adapter = &mut self.adapter;
            let stream: Box<dyn ReadWrite> = Box::new(
                limit(
                    ictl_l10n::text!("连接无障碍服务的端口", "connect to the accessibility service's port"),
                    rem1.min(PORT_WAIT),
                    async {
                        adapter.connect(port).await.map_err(|io| {
                            if crate::is_tunnel_closed_io(&io) {
                                DeviceError::TunnelClosed(format!("remoteAXService: {io}"))
                            } else {
                                DeviceError::Io(io)
                            }
                        })
                    },
                )
                .await?,
            );
            let rem2 = remaining_budget(deadline, Instant::now()).ok_or_else(|| DeviceError::AxUnanswered {
                why: ictl_l10n::text!("连接无障碍服务", "connect to the accessibility service"),
                handshake: true,
            })?;
            let hs_wait = rem2.min(self.ax_connect_wait());
            let s = AxSession::connect(stream, hs_wait).await?.with_request_timeout(self.ax_request_timeout);
            tracing::debug!("remoteAXService: opened");
            self.ax = Some(s);
        }
        Ok(self.ax.as_ref().expect("just opened"))
    }

    /// Closes the session (the phone turns its accessibility runtime off for us)
    pub async fn close_ax(&mut self) {
        self.ax_cache.on_ax_session_reset();
        if let Some(s) = self.ax.take() {
            s.close().await;
            tracing::debug!("remoteAXService: closed");
        }
    }

    /// Like [`Self::close_ax`], clamping teardown to the remaining time before `deadline`.
    async fn close_ax_within(&mut self, deadline: Instant) {
        self.ax_cache.on_ax_session_reset();
        if let Some(s) = self.ax.take() {
            s.close_within(deadline.saturating_duration_since(Instant::now())).await;
            tracing::debug!("remoteAXService: closed");
        }
    }

    /// The screen's elements as they are now: a walk of the frontmost app's tree, and (with `overlays`)
    /// SpringBoard's elements over the app. `wait` bounds a session's opening and the first request (an app that just came up builds its
    /// accessibility tree first)
    pub async fn ax_screen(&mut self, wait: Duration, overlays: bool) -> Result<AxScreen> {
        self.ax_screen_with_connect(wait, overlays, self.ax_connect_wait()).await
    }

    /// Like [`Self::ax_screen`], bounding opening a fresh AX session to `connect_wait`.
    pub async fn ax_screen_with_connect(
        &mut self,
        wait: Duration,
        overlays: bool,
        connect_wait: Duration,
    ) -> Result<AxScreen> {
        let _ = self.springboard_pid().await;
        let reused = self.ax_open();
        let walk_budget = self.ax_walk_budget();
        let (mut app, walk_deadline, (mut elements, mut app_cutoff)) = {
            let s = self.ax_within(Instant::now() + connect_wait).await?;
            let app = frontmost(s, wait).await?;
            let walk_deadline = Instant::now() + walk_budget;
            (app, walk_deadline, s.walk_report(app, WALK_LIMIT, walk_budget, 0).await?)
        };
        let had_initial_elements = !elements.is_empty();
        // A session that lived through the phone locking reads the app's element alone from then on (the passcode
        // keypad up, a new session read 15 elements): read again on a new one. Skip the reconnect when the first walk
        // already hit `WalkCutoff::Timeout` (keep what was read instead of burning a second full budget), on a
        // brand-new session for len == 1, or for a non-SpringBoard app (e.g. a game) recently confirmed empty on this
        // session; 0 elements (without timeout) retries once on a fresh session using only the remaining budget.
        let now = Instant::now();
        if should_reconnect_ax(elements.len(), app_cutoff, reused, self.ax_cache.ax_empty_pid, app.pid, now)
            && let Some(rem) = remaining_budget(walk_deadline, now)
        {
            tracing::debug!("remoteAXService: app {} reads empty, reconnecting ({rem:?} budget left)", app.pid);
            let prev_app = app;
            let prev_els = elements;
            self.close_ax_within(walk_deadline).await;
            let retry_res = async {
                let s = self.ax_within(walk_deadline).await?;
                let frontmost_deadline = (Instant::now() + wait).min(walk_deadline);
                let new_app = frontmost_until(s, tokio::time::Instant::from_std(frontmost_deadline)).await?;
                let (retry_els, retry_cutoff) = match remaining_budget(walk_deadline, Instant::now()) {
                    Some(walk_rem) => s.walk_report(new_app, WALK_LIMIT, walk_rem, 0).await?,
                    None => (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)),
                };
                Ok::<_, DeviceError>((new_app, retry_els, retry_cutoff))
            }
            .await;
            match retry_res {
                Ok((new_app, retry_els, retry_cutoff)) => {
                    (app, elements, app_cutoff) =
                        resolve_retry_result(prev_app, prev_els, new_app, retry_els, retry_cutoff);
                }
                Err(e) => match resolve_retry_err(prev_els.is_empty(), walk_deadline, Instant::now(), e) {
                    RetryErrAction::KeepPrevious => {
                        // Reconnect or frontmost lookup exhausted `walk_deadline`: preserve the first read's root
                        // object and elements together so identity remains consistent within the budget.
                        app = prev_app;
                        elements = prev_els;
                        app_cutoff = Some(ictl_ax::WalkCutoff::Timeout);
                    }
                    RetryErrAction::Return(err) => return Err(err),
                },
            }
        }
        if let Some(reason) = app_cutoff {
            tracing::debug!("remoteAXService: walk cut ({reason:?}) at {} elements", elements.len());
        }
        if elements.is_empty() && !(had_initial_elements && app_cutoff == Some(ictl_ax::WalkCutoff::Timeout)) {
            tracing::debug!("remoteAXService: app {} reads no elements on a new session either", app.pid);
            return Err(nothing_read());
        }
        let ov = if overlays {
            self.ax_overlays_report(app.pid).await
        } else {
            AxOverlays { elements: Vec::new(), cutoff: None, springboard_pid: self.ax_cache.pid() }
        };
        let now = Instant::now();
        let mut screen = AxScreen {
            app: elements,
            app_complete: app_cutoff.is_none(),
            app_cutoff,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: app.pid,
            springboard_front: false,
            at: now,
        };
        screen.apply_overlays(ov);
        self.ax_cache.ax_empty_pid = next_empty_pid(
            self.ax_cache.ax_empty_pid,
            screen.app.len(),
            app_cutoff,
            screen.springboard_front,
            app.pid,
            now,
        );
        Ok(screen)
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
        self.ax_system_alert_with_connect(wait, self.ax_connect_wait()).await
    }

    /// Like [`Self::ax_system_alert`], bounding opening a fresh AX session to `connect_wait`.
    pub async fn ax_system_alert_with_connect(&mut self, wait: Duration, connect_wait: Duration) -> Result<AxScreen> {
        let mut sb = self.springboard_pid().await;
        let reused = self.ax_open();
        let mut app = {
            let s = self.ax_within(Instant::now() + connect_wait).await?;
            frontmost(s, wait).await?
        };
        if sb != Some(app.pid) {
            let ov = self.ax_overlays_report(app.pid).await;
            sb = ov.springboard_pid;
            if !is_springboard_front(sb, app.pid) {
                let mut screen = AxScreen {
                    app: Vec::new(),
                    app_complete: true,
                    app_cutoff: None,
                    overlays: Vec::new(),
                    overlays_complete: true,
                    overlays_cutoff: None,
                    app_pid: app.pid,
                    springboard_front: false,
                    at: Instant::now(),
                };
                screen.apply_overlays(ov);
                return Ok(screen);
            }
        }
        let prune = ictl_ax::tree::trait_bit::STATUS_BAR;
        let walk_budget = self.ax_walk_budget();
        let walk_deadline = Instant::now() + walk_budget;
        let (mut elements, mut app_cutoff) = {
            let s = self.ax().await?;
            s.walk_report(app, WALK_LIMIT, walk_budget, prune).await?
        };
        let had_initial_elements = !elements.is_empty();
        let now = Instant::now();
        if should_reconnect_ax(elements.len(), app_cutoff, reused, None, app.pid, now)
            && let Some(rem) = remaining_budget(walk_deadline, now)
        {
            tracing::debug!(
                "remoteAXService: SpringBoard {} reads empty on alert check, reconnecting ({rem:?} budget left)",
                app.pid
            );
            let prev_app = app;
            let prev_els = elements;
            self.close_ax_within(walk_deadline).await;
            let new_app_res = async {
                let s = self.ax_within(walk_deadline).await?;
                let frontmost_deadline = (Instant::now() + wait).min(walk_deadline);
                frontmost_until(s, tokio::time::Instant::from_std(frontmost_deadline)).await
            }
            .await;
            match new_app_res {
                Ok(new_app) => {
                    // Another app may have come to the front during reconnect, or SpringBoard may have restarted under
                    // a new PID; re-check against SpringBoard before walking or claiming `springboard_front: true`.
                    if !is_springboard_front(sb, new_app.pid) {
                        let overlay_deadline = walk_deadline.min(Instant::now() + OVERLAY_BUDGET);
                        let ov = self.ax_overlays_report_until(new_app.pid, overlay_deadline).await;
                        sb = ov.springboard_pid;
                        if !is_springboard_front(sb, new_app.pid) {
                            let mut screen = AxScreen {
                                app: Vec::new(),
                                app_complete: true,
                                app_cutoff: None,
                                overlays: Vec::new(),
                                overlays_complete: true,
                                overlays_cutoff: None,
                                app_pid: new_app.pid,
                                springboard_front: false,
                                at: Instant::now(),
                            };
                            screen.apply_overlays(ov);
                            return Ok(screen);
                        }
                    }
                    let walk_res = match self.ax_within(walk_deadline).await {
                        Ok(s) => match remaining_budget(walk_deadline, Instant::now()) {
                            Some(walk_rem) => {
                                s.walk_report(new_app, WALK_LIMIT, walk_rem, prune).await.map_err(DeviceError::from)
                            }
                            None => Ok((Vec::new(), Some(ictl_ax::WalkCutoff::Timeout))),
                        },
                        Err(e) => Err(e),
                    };
                    let (retry_els, retry_cutoff) = match walk_res {
                        Ok(ok) => ok,
                        Err(e) => match resolve_retry_err(prev_els.is_empty(), walk_deadline, Instant::now(), e) {
                            RetryErrAction::KeepPrevious => (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)),
                            RetryErrAction::Return(err) => return Err(err),
                        },
                    };
                    (app, elements, app_cutoff) =
                        resolve_retry_result(prev_app, prev_els, new_app, retry_els, retry_cutoff);
                }
                Err(e) => match resolve_retry_err(prev_els.is_empty(), walk_deadline, Instant::now(), e) {
                    RetryErrAction::KeepPrevious => {
                        app = prev_app;
                        elements = prev_els;
                        app_cutoff = Some(ictl_ax::WalkCutoff::Timeout);
                    }
                    RetryErrAction::Return(err) => return Err(err),
                },
            }
        }
        if elements.is_empty() && !(had_initial_elements && app_cutoff == Some(ictl_ax::WalkCutoff::Timeout)) {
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

    /// Single-shot bounded system-alert read sharing one `budget` deadline across SpringBoard PID lookup, AX session
    /// connect, frontmost-app lookup, and overlay / SpringBoard walk (used by blind paste prompt checks so a stalled
    /// `remoteAXService` or crowded SpringBoard cannot exceed `budget`).
    ///
    /// Unlike [`Self::ax_system_alert`], does not run a second reconnect walk when SpringBoard reads empty, and
    /// callers should pair it with `rebuild_on_timeout = false` when `budget < PORT_WAIT` so a tight probe budget
    /// never triggers a CoreDevice tunnel teardown.
    pub async fn ax_system_alert_bounded(&mut self, budget: Duration) -> Result<AxScreen> {
        let deadline = Instant::now() + budget;
        let mut sb = if let Some(pid) = self.ax_cache.fresh_pid(Instant::now()) {
            Some(pid)
        } else if let Some(rem) = remaining_budget(deadline, Instant::now()) {
            match tokio::time::timeout(rem, self.processes()).await {
                Ok(Ok(procs)) => self.ax_cache.observe_processes(&procs, Instant::now()),
                _ => None,
            }
        } else {
            None
        };
        let app = {
            let s = self.ax_within(deadline).await?;
            frontmost_until(s, tokio::time::Instant::from_std(deadline)).await?
        };
        if sb != Some(app.pid) {
            let ov = self.ax_overlays_report_until(app.pid, deadline).await;
            sb = ov.springboard_pid;
            if !is_springboard_front(sb, app.pid) {
                let mut screen = AxScreen {
                    app: Vec::new(),
                    app_complete: true,
                    app_cutoff: None,
                    overlays: Vec::new(),
                    overlays_complete: true,
                    overlays_cutoff: None,
                    app_pid: app.pid,
                    springboard_front: false,
                    at: Instant::now(),
                };
                screen.apply_overlays(ov);
                return Ok(screen);
            }
        }
        let Some(walk_rem) = remaining_budget(deadline, Instant::now()) else {
            return Err(DeviceError::AxUnanswered {
                why: ictl_l10n::text!("检查粘贴弹窗超时", "timed out checking for paste prompt"),
                handshake: false,
            });
        };
        let prune = ictl_ax::tree::trait_bit::STATUS_BAR;
        let (elements, app_cutoff) = {
            let s = self.ax_within(deadline).await?;
            s.walk_report(app, WALK_LIMIT, walk_rem, prune).await?
        };
        if elements.is_empty() {
            return Err(if app_cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
                DeviceError::AxUnanswered {
                    why: ictl_l10n::text!("检查粘贴弹窗超时", "timed out checking for paste prompt"),
                    handshake: false,
                }
            } else {
                nothing_read()
            });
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

    /// One element as it is now: its attributes asked again in a single request (about 10 ms), nothing under it.
    /// None: the element is gone
    pub async fn ax_element(&mut self, object: ObjectRef, wait: Duration) -> Result<Option<Element>> {
        let s = self.ax().await?;
        let (mut elements, _) = s.walk_report(object, 1, wait, 0).await?;
        Ok((!elements.is_empty()).then(|| elements.swap_remove(0)))
    }

    /// One text field as it is now: [`ictl_ax::tree::attr::TYPING_FIELD`] (including selection range/text) in a single
    /// request (about 10 ms), nothing under it. None: the element is gone
    pub async fn ax_typing_element(&mut self, object: ObjectRef, wait: Duration) -> Result<Option<Element>> {
        let s = self.ax().await?;
        Ok(s.element_attrs_within(object, &ictl_ax::tree::attr::TYPING_FIELD, wait).await?)
    }

    /// The on-screen keyboard's `space` and return/submit keys under `app` without walking the full screen
    pub async fn ax_keyboard_keys(&mut self, app: ObjectRef, wait: Duration) -> Result<ictl_ax::KeyboardKeys> {
        let s = self.ax().await?;
        Ok(s.keyboard_keys_within(app, wait).await?)
    }

    /// The element on top at a point of the screen, whichever process draws it: one request, about 10 ms
    /// ([`ictl_ax::Session::element_at_within`]). None: nothing there.
    ///
    /// Queries [`Self::target_display`] first so foldables pass the active display's `displayId` (avoiding hit-tests
    /// landing on the cover screen while the inner display is lit), while single-display phones pass `None`.
    pub async fn ax_element_at(&mut self, x: f64, y: f64, wait: Duration) -> Result<Option<ObjectRef>> {
        let display = self.target_display().await.map(|d| d.id);
        let s = self.ax().await?;
        Ok(s.element_at_within(x, y, display, wait).await?)
    }

    /// Hit-tests screen point `(x, y)` on the active display and fetches the hit element's attributes within a single
    /// shared `wait` budget. Returns `Ok(None)` when nothing is at `(x, y)` or the hit element disappears before its
    /// attributes can be read; returns [`DeviceError::AxUnanswered`] if the attribute fetch times out.
    pub async fn ax_hit_element(&mut self, x: f64, y: f64, wait: Duration) -> Result<Option<Element>> {
        self.ax_hit_element_with_connect(x, y, wait, self.ax_connect_wait()).await
    }

    /// Like [`Self::ax_hit_element`], bounding opening a fresh AX session to `connect_wait`.
    pub async fn ax_hit_element_with_connect(
        &mut self,
        x: f64,
        y: f64,
        wait: Duration,
        connect_wait: Duration,
    ) -> Result<Option<Element>> {
        let display = self.target_display().await.map(|d| d.id);
        let s = self.ax_within(Instant::now() + connect_wait).await?;
        let deadline = Instant::now() + wait;
        let Some(obj) = s.element_at_within(x, y, display, wait).await? else {
            return Ok(None);
        };
        let Some(rem) = remaining_budget(deadline, Instant::now()) else {
            return Err(DeviceError::AxUnanswered {
                why: ictl_l10n::text!("读取坐标元素属性超时", "timed out reading attributes of hit-tested element"),
                handshake: false,
            });
        };
        let (mut elements, cutoff) = s.walk_report(obj, 1, rem, 0).await?;
        if elements.is_empty() && cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
            return Err(DeviceError::AxUnanswered {
                why: ictl_l10n::text!("读取坐标元素属性超时", "timed out reading attributes of hit-tested element"),
                handshake: false,
            });
        }
        Ok((!elements.is_empty()).then(|| elements.swap_remove(0)))
    }

    /// Where on the `screen` (its size, as turned now) a sheet another process shows over the app is: what its elements'
    /// frames have to be moved by ([`ictl_ax::offset`]). About 16 hit tests the first time, 3 while it stays where it
    /// was. None: can't be told for sure (it is moving, or covered)
    pub async fn ax_sheet_offset(
        &mut self,
        app_pid: i64,
        sheet: &ictl_ax::node::Unplaced,
        screen: (f64, f64),
    ) -> Option<(f64, f64)> {
        self.ax_sheet_offset_within(app_pid, sheet, screen, SHEET_BUDGET).await
    }

    async fn ax_sheet_offset_within(
        &mut self,
        app_pid: i64,
        sheet: &ictl_ax::node::Unplaced,
        screen: (f64, f64),
        budget: Duration,
    ) -> Option<(f64, f64)> {
        let t0 = Instant::now();
        let known = self.sheets.known(sheet.pid, app_pid, screen, t0)?;
        if !self.ax_open() {
            return None;
        }
        let display = self.target_display().await.map(|d| d.id);
        let ax = self.ax().await.ok()?;
        let mut hits = SheetHits { ax, display, sheet, unlisted: Default::default(), deadline: t0 + budget, asked: 0 };
        let frames: Vec<_> = sheet.targets.iter().map(|(_, f)| *f).collect();
        let offset = ictl_ax::offset::measure(&frames, screen, known, &mut hits).await;
        tracing::debug!(
            "the sheet of process {}: {known:?} before, {offset:?} now, {} hit tests in {:.0} ms",
            sheet.pid,
            hits.asked,
            t0.elapsed().as_secs_f64() * 1000.0
        );
        self.sheets.found(sheet.pid, app_pid, screen, offset, Instant::now());
        offset
    }

    /// Performs an accessibility press (`AXPTranslatorRequest` type 7 / action 5) on `object`.
    ///
    /// A non-zero device error maps to [`DeviceError::AxActionFailed`] and keeps the AX session open and healthy.
    pub async fn ax_press(&mut self, object: ictl_ax::ObjectRef, wait: Duration) -> Result<()> {
        self.ax_press_with_connect(object, wait, self.ax_connect_wait()).await
    }

    /// Like [`Self::ax_press`], bounding opening a fresh AX session to `connect_wait`.
    pub async fn ax_press_with_connect(
        &mut self,
        object: ictl_ax::ObjectRef,
        wait: Duration,
        connect_wait: Duration,
    ) -> Result<()> {
        let s = self.ax_within(Instant::now() + connect_wait).await?;
        s.press_within(object, wait).await.map_err(DeviceError::from)
    }

    /// What SpringBoard shows over the app of process `app_pid` (alerts, banners, its status bar); empty when
    /// SpringBoard is that app, or can't be read. Carries the specific [`ictl_ax::WalkCutoff`] when the walk stopped
    /// early and SpringBoard's current cached PID after the read.
    pub async fn ax_overlays_report(&mut self, app_pid: i64) -> AxOverlays {
        self.ax_overlays_report_until(app_pid, Instant::now() + OVERLAY_BUDGET).await
    }

    async fn ax_overlays_report_until(&mut self, app_pid: i64, deadline: Instant) -> AxOverlays {
        run_overlays_report_until(app_pid, deadline, TunnelOverlayOps(self)).await
    }

    /// The elements SpringBoard (process `sb`) shows: alerts, banners, the status bar, with session open, root lookup,
    /// and child walk all sharing the same absolute `deadline`.
    async fn springboard_elements_until(
        &mut self,
        sb: i64,
        deadline: Instant,
    ) -> Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)> {
        let mut retried_closed = false;
        loop {
            let reused = self.ax.as_ref().is_some_and(|s| !s.is_closed());
            // Ensure the session is open first: reopening clears any stale `springboard_app` from a closed/abandoned one.
            let _ = self.ax_within(deadline).await?;
            let mut root_slot = self.ax_cache.springboard_app;
            let s = self.ax.as_ref().expect("just opened");
            let res = walk_overlay_with_session(
                s,
                &mut root_slot,
                sb,
                OVERLAY_LIMIT,
                tokio::time::Instant::from_std(deadline),
            )
            .await;
            self.ax_cache.springboard_app = root_slot;
            if reused
                && !retried_closed
                && matches!(&res, Err(ictl_ax::AxError::Closed))
                && remaining_budget(deadline, Instant::now()).is_some()
            {
                // A reused session isolated itself due to a prior timed-out request (or closed while idle): reopen once
                // cleanly within the same deadline instead of reporting Unreadable.
                retried_closed = true;
                self.ax_cache.springboard_app = None;
                continue;
            }
            return Ok(res?);
        }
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

    /// The frontmost app's element (one request, no walk)
    pub async fn ax_frontmost_app(&mut self, wait: Duration) -> Result<ObjectRef> {
        self.ax_frontmost_app_with_connect(wait, self.ax_connect_wait()).await
    }

    async fn ax_frontmost_app_with_connect(&mut self, wait: Duration, connect_wait: Duration) -> Result<ObjectRef> {
        let s = self.ax_within(Instant::now() + connect_wait).await?;
        frontmost(s, wait).await
    }

    /// The frontmost app's process (one request, no walk)
    pub async fn ax_frontmost_pid(&mut self, wait: Duration) -> Result<i64> {
        Ok(self.ax_frontmost_app(wait).await?.pid)
    }

    /// Like [`Self::ax_frontmost_pid`], bounding opening a fresh AX session to `connect_wait`.
    pub async fn ax_frontmost_pid_with_connect(&mut self, wait: Duration, connect_wait: Duration) -> Result<i64> {
        Ok(self.ax_frontmost_app_with_connect(wait, connect_wait).await?.pid)
    }

    /// SpringBoard's process, looked up again [`SPRINGBOARD_RECHECK`] after it was found
    async fn springboard_pid(&mut self) -> Option<i64> {
        let now = Instant::now();
        if let Some(pid) = self.ax_cache.fresh_pid(now) {
            return Some(pid);
        }
        let procs = self.processes().await.ok()?;
        self.ax_cache.observe_processes(&procs, Instant::now())
    }
}

trait OverlayFetchOps {
    fn cache(&self) -> &SpringBoardCache;
    fn cache_mut(&mut self) -> &mut SpringBoardCache;
    fn fetch_processes(
        &mut self,
        rem: Duration,
    ) -> impl std::future::Future<Output = std::result::Result<Option<Vec<(u64, String)>>, ()>>;
    fn walk_overlays(
        &mut self,
        sb: i64,
        deadline: Instant,
    ) -> impl std::future::Future<Output = Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)>>;
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct TunnelOverlayOps<'a>(&'a mut Tunnel);

impl OverlayFetchOps for TunnelOverlayOps<'_> {
    fn cache(&self) -> &SpringBoardCache {
        &self.0.ax_cache
    }

    fn cache_mut(&mut self) -> &mut SpringBoardCache {
        &mut self.0.ax_cache
    }

    async fn fetch_processes(&mut self, rem: Duration) -> std::result::Result<Option<Vec<(u64, String)>>, ()> {
        tokio::time::timeout(rem, self.0.processes()).await.map(Result::ok).map_err(|_| ())
    }

    async fn walk_overlays(
        &mut self,
        sb: i64,
        deadline: Instant,
    ) -> Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)> {
        self.0.springboard_elements_until(sb, deadline).await
    }
}

/// Core retry loop for [`Tunnel::ax_overlays_report_until`]: when resolving SpringBoard's application object or reading
/// its root element fails (`Err`), clears [`SpringBoardCache`], re-queries SpringBoard's PID within the same
/// `deadline`, and retries once if (and only if) the PID changed; live roots with unreadable children return `Ok`
/// directly without re-querying.
async fn run_overlays_report_until<Ops: OverlayFetchOps>(app_pid: i64, deadline: Instant, mut ops: Ops) -> AxOverlays {
    let mut tried = None;
    let (elements, cutoff) = loop {
        let Some(rem) = remaining_budget(deadline, Instant::now()) else {
            break (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout));
        };
        let now = ops.now();
        let sb = match ops.cache().fresh_pid(now) {
            Some(pid) => pid,
            None => match ops.fetch_processes(rem).await {
                Ok(Some(procs)) => {
                    let observed_at = ops.now();
                    match ops.cache_mut().observe_processes(&procs, observed_at) {
                        Some(sb) => sb,
                        None => break (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable)),
                    }
                }
                Ok(None) => break (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable)),
                Err(()) => break (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)),
            },
        };
        if sb == app_pid {
            break (Vec::new(), None);
        }
        // found again under the same number: it didn't restart, and reading it again would only fail again
        if tried == Some(sb) {
            break (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable));
        }
        if remaining_budget(deadline, Instant::now()).is_none() {
            break (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout));
        }
        match ops.walk_overlays(sb, deadline).await {
            Ok(r) => break r,
            Err(e) => {
                if is_timeout_err(&e) && remaining_budget(deadline, Instant::now()).is_none() {
                    break (Vec::new(), Some(ictl_ax::WalkCutoff::Timeout));
                }
                tracing::debug!("SpringBoard's elements: {e}");
                ops.cache_mut().clear_springboard();
                if tried.replace(sb).is_some() {
                    break (Vec::new(), Some(ictl_ax::WalkCutoff::Unreadable));
                }
            }
        }
    };
    AxOverlays { elements, cutoff, springboard_pid: ops.cache().pid() }
}

// SpringBoard's application element answers whichever app is in front: its children are the status bar's items
// and whatever it draws over the app; see `Tunnel::ax_overlays_report`

/// How long a remembered empty-app PID stays valid within one AX session (matches `ictl-daemon`'s `PidCache::FOR`)
const AX_EMPTY_PID_TTL: Duration = Duration::from_secs(10 * 60);

/// Returns the non-zero time remaining before `deadline`, or `None` once the budget is exhausted.
fn remaining_budget(deadline: Instant, now: Instant) -> Option<Duration> {
    let rem = deadline.saturating_duration_since(now);
    (!rem.is_zero()).then_some(rem)
}

/// Same as [`remaining_budget`] for a Tokio clock deadline.
fn remaining_budget_tokio(deadline: tokio::time::Instant, now: tokio::time::Instant) -> Option<Duration> {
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
/// session still heals on reconnect. Repeated root-only reads of the same app keep the time it was first confirmed, so
/// the TTL still expires; bounded by [`AX_EMPTY_PID_TTL`] so a recycled PID on a long-lived session cannot stay cached
/// indefinitely.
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
        match current {
            Some((at, pid)) if pid == app_pid && now.saturating_duration_since(at) < AX_EMPTY_PID_TTL => {
                Some((at, app_pid))
            }
            _ => Some((now, app_pid)),
        }
    } else {
        current.filter(|(at, _)| now.saturating_duration_since(*at) < AX_EMPTY_PID_TTL)
    }
}

/// The frontmost app reads no elements at all, not even its own application element, on a new session too. axauditd
/// gets stuck this way as well (iPhone19,7, iOS 27.2.1): every app read empty, SpringBoard read as usual, with no
/// timeout, and neither a new session nor restarting the daemon helped; ending axauditd did. Returned as
/// [`DeviceError::AxEmpty`] (distinct from [`DeviceError::AxUnanswered`] by type so the daemon keeps the 60 s restart
/// cooldown even when SpringBoard/`frontmost_app` reads succeed in between, while displaying the same message as
/// before). Not to be confused with the lock screen under the HID screen stream (#126), which reads one element, the
/// app's
fn nothing_read() -> DeviceError {
    DeviceError::AxEmpty(ictl_l10n::text!("没有读到界面元素", "no screen elements read"))
}

/// Returns whether `e` represents a timeout during AX session open or request handling.
fn is_timeout_err(e: &DeviceError) -> bool {
    matches!(e, DeviceError::Timeout(_) | DeviceError::AxUnanswered { .. })
}

#[derive(Debug)]
enum RetryErrAction {
    /// Preserve the first read's non-empty elements with [`ictl_ax::WalkCutoff::Timeout`].
    KeepPrevious,
    /// Propagate the resolved error.
    Return(DeviceError),
}

/// Resolves an error from a reconnect retry in [`Tunnel::ax_screen`] / [`Tunnel::ax_system_alert`].
///
/// - When the first read already returned elements (`!prev_els_empty`) and retry timed out, keeps the first read.
/// - When the first read was empty (`prev_els_empty`) and retry hit `AxUnanswered` solely because `walk_deadline` ran
///   out, returns [`nothing_read`] so the restart trigger is unchanged while accurately blaming the empty read rather
///   than whichever sub-step ran out of leftover budget.
/// - Tunnel/write timeouts (`DeviceError::Timeout`) and full-budget `AxUnanswered` keep their original error.
fn resolve_retry_err(prev_els_empty: bool, walk_deadline: Instant, now: Instant, err: DeviceError) -> RetryErrAction {
    if !prev_els_empty && is_timeout_err(&err) {
        return RetryErrAction::KeepPrevious;
    }
    if prev_els_empty
        && matches!(err, DeviceError::AxUnanswered { .. })
        && remaining_budget(walk_deadline, now).is_none()
    {
        return RetryErrAction::Return(nothing_read());
    }
    RetryErrAction::Return(err)
}

/// Resolves a reconnect retry's outcome against the first read `(prev_app, prev_els)`.
///
/// Reuses `(prev_app, prev_els)` on a timed-out empty retry ONLY when `new_app.pid == prev_app.pid` (same app
/// identity). If another app came to the foreground before the retry timed out (`new_app.pid != prev_app.pid`), never
/// attaches `prev_els` (from the old app) onto `new_app.pid`.
fn resolve_retry_result(
    prev_app: ObjectRef,
    prev_els: Vec<Element>,
    new_app: ObjectRef,
    retry_els: Vec<Element>,
    retry_cutoff: Option<ictl_ax::WalkCutoff>,
) -> (ObjectRef, Vec<Element>, Option<ictl_ax::WalkCutoff>) {
    if retry_els.is_empty() && !prev_els.is_empty() && retry_cutoff == Some(ictl_ax::WalkCutoff::Timeout) {
        if new_app.pid == prev_app.pid {
            return (prev_app, prev_els, retry_cutoff);
        }
        return (new_app, Vec::new(), retry_cutoff);
    }
    (new_app, retry_els, retry_cutoff)
}

/// Resolves SpringBoard's root object (if not yet cached) and walks its overlay children under a single shared
/// absolute `deadline`.
async fn walk_overlay_with_session<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    s: &ictl_ax::Session<S>,
    root_slot: &mut Option<ObjectRef>,
    sb: i64,
    limit: usize,
    deadline: tokio::time::Instant,
) -> ictl_ax::Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)> {
    let root = match *root_slot {
        Some(o) if o.pid == sb => o,
        _ => {
            *root_slot = None;
            let Some(rem) = remaining_budget_tokio(deadline, tokio::time::Instant::now()) else {
                return Ok((Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)));
            };
            let o = match s.app_object_within(sb, rem).await {
                Ok(o) if o.pid == sb => o,
                Ok(o) => {
                    return Err(ictl_ax::AxError::Protocol(format!(
                        "application element pid mismatch: wanted {sb}, got {}",
                        o.pid
                    )));
                }
                Err(ictl_ax::AxError::Timeout(_)) => {
                    return Ok((Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)));
                }
                Err(e) => return Err(e),
            };
            *root_slot = Some(o);
            o
        }
    };
    let Some(walk_rem) = remaining_budget_tokio(deadline, tokio::time::Instant::now()) else {
        return Ok((Vec::new(), Some(ictl_ax::WalkCutoff::Timeout)));
    };
    s.walk_children_report(root, limit, walk_rem, ictl_ax::tree::trait_bit::STATUS_BAR).await
}

/// The frontmost app's element, asked again for up to `wait` while the phone has none (between two apps)
async fn frontmost(s: &AxSession, wait: Duration) -> Result<ObjectRef> {
    frontmost_until(s, tokio::time::Instant::now() + wait).await
}

/// Like [`frontmost`], bounding every `frontmost_app` RPC and retry sleep to the absolute `deadline`.
///
/// Preserves the last timely [`ictl_ax::AxError::Protocol`] response (e.g. "no frontmost app") when the retry budget
/// expires between attempts, returning [`DeviceError::AxUnanswered`] only when the service genuinely failed to reply.
async fn frontmost_until<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    s: &ictl_ax::Session<S>,
    deadline: tokio::time::Instant,
) -> Result<ObjectRef> {
    let mut last_protocol_err: Option<String> = None;
    loop {
        let Some(rem) = remaining_budget_tokio(deadline, tokio::time::Instant::now()) else {
            return match last_protocol_err {
                Some(e) => Err(ictl_ax::AxError::Protocol(e).into()),
                None => s.frontmost_app_within(Duration::ZERO).await.map_err(DeviceError::from),
            };
        };
        match s.frontmost_app_within(rem).await {
            Ok(app) => return Ok(app),
            Err(ictl_ax::AxError::Protocol(e)) => {
                let Some(left) = remaining_budget_tokio(deadline, tokio::time::Instant::now()) else {
                    return Err(ictl_ax::AxError::Protocol(e).into());
                };
                tracing::debug!("remoteAXService: no frontmost app yet: {e}");
                let pause = Duration::from_millis(200);
                if left <= pause {
                    return Err(ictl_ax::AxError::Protocol(e).into());
                }
                last_protocol_err = Some(e);
                tokio::time::sleep(pause).await;
            }
            Err(ictl_ax::AxError::Timeout(_)) if rem < s.request_timeout() && last_protocol_err.is_some() => {
                // The service already replied timely earlier in this retry loop, and this final attempt was truncated
                // solely by the overall retry budget expiring before a full per-request timeout could elapse.
                return Err(ictl_ax::AxError::Protocol(last_protocol_err.expect("checked")).into());
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Test-only scripted element returned by an in-memory mock `remoteAXService` peer.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct TestAxNode {
    pub object: ObjectRef,
    pub label: String,
    pub identifier: String,
    pub value: String,
    pub xc_type: u64,
    pub frame: Option<(f64, f64, f64, f64)>,
    pub children: Vec<ObjectRef>,
}

/// Test-only scripted reply for `FRONTMOST_APP` on an in-memory mock `remoteAXService` peer.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub enum TestAxFrontmost {
    Ok(ObjectRef),
    /// Closes the mock DTX peer immediately so subsequent AX calls fail cleanly without waiting on protocol retries.
    Close,
}

#[cfg(any(test, feature = "test-hooks"))]
impl Tunnel {
    /// Test-only helper to connect this tunnel's `remoteAXService` session to an in-memory DTX duplex peer serving
    /// scripted `FRONTMOST_APP`, `APP_OBJECT`, and `ATTRIBUTES` responses, with optional pre-seeded SpringBoard PID.
    #[doc(hidden)]
    pub async fn attach_test_ax<F, A>(
        &mut self,
        springboard_pid: Option<i64>,
        frontmost: F,
        attrs: A,
    ) -> tokio::task::JoinHandle<()>
    where
        F: FnMut() -> TestAxFrontmost + Send + 'static,
        A: FnMut(ObjectRef) -> Option<TestAxNode> + Send + 'static,
    {
        self.attach_test_ax_hits(springboard_pid, frontmost, attrs, |_, _| None).await
    }

    /// [`Self::attach_test_ax`] that answers `HIT_TEST` too: `hits` names the element on top at a point.
    #[doc(hidden)]
    pub async fn attach_test_ax_hits<F, A, H>(
        &mut self,
        springboard_pid: Option<i64>,
        mut frontmost: F,
        mut attrs: A,
        mut hits: H,
    ) -> tokio::task::JoinHandle<()>
    where
        F: FnMut() -> TestAxFrontmost + Send + 'static,
        A: FnMut(ObjectRef) -> Option<TestAxNode> + Send + 'static,
        H: FnMut(f64, f64) -> Option<ObjectRef> + Send + 'static,
    {
        use ictl_ax::{Obj, archive, dtx, session::request, tree::attr};
        use plist::{Dictionary, Uid, Value};
        use tokio::io::AsyncWriteExt;

        struct PlWriter {
            objects: Vec<Value>,
        }
        impl PlWriter {
            fn new() -> Self {
                Self { objects: vec![Value::String("$null".into())] }
            }
            fn add(&mut self, v: Value) -> Uid {
                self.objects.push(v);
                Uid::new(self.objects.len() as u64 - 1)
            }
            fn class(&mut self, name: &str) -> Uid {
                let mut d = Dictionary::new();
                d.insert("$classname".into(), Value::String(name.into()));
                d.insert(
                    "$classes".into(),
                    Value::Array(vec![Value::String(name.into()), Value::String("NSObject".into())]),
                );
                self.add(Value::Dictionary(d))
            }
            fn obj_ref(&mut self, o: ObjectRef) -> Uid {
                let id = self.add(Value::Integer(o.id.into()));
                let cls = self.class("AXPTranslationObject");
                let mut t = Dictionary::new();
                t.insert("$class".into(), Value::Uid(cls));
                t.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
                t.insert("objectID".into(), Value::Uid(id));
                t.insert("pid".into(), Value::Integer(o.pid.into()));
                self.add(Value::Dictionary(t))
            }
            fn finish(self, root: Uid) -> Vec<u8> {
                let mut top = Dictionary::new();
                top.insert("root".into(), Value::Uid(root));
                let mut d = Dictionary::new();
                d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
                d.insert("$version".into(), Value::Integer(100_000u64.into()));
                d.insert("$top".into(), Value::Dictionary(top));
                d.insert("$objects".into(), Value::Array(self.objects));
                let mut out = Vec::new();
                Value::Dictionary(d).to_writer_binary(&mut out).unwrap();
                out
            }
        }

        fn encode_obj_reply(req_type: i64, obj: Option<ObjectRef>) -> Vec<u8> {
            let mut w = PlWriter::new();
            let root = w.add(Value::Boolean(false));
            let error = if obj.is_some() { 0i64 } else { -25204 };
            let res = obj.map_or(Uid::new(0), |o| w.obj_ref(o));
            let cls = w.class("AXPTranslatorResponse");
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(cls));
            resp.insert("associatedRequestType".into(), Value::Integer(req_type.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(error.into()));
            resp.insert("resultData".into(), Value::Uid(res));
            w.objects[root.get() as usize] = Value::Dictionary(resp);
            w.finish(root)
        }

        fn encode_attrs_reply(requested: ObjectRef, node: Option<TestAxNode>) -> Vec<u8> {
            let mut w = PlWriter::new();
            let root = w.add(Value::Boolean(false));
            let (assoc, result_uid, err_code) = match node {
                None => (w.obj_ref(requested), Uid::new(0), 1i64),
                Some(n) => {
                    let assoc = w.obj_ref(n.object);
                    let mut keys = Vec::new();
                    let mut vals = Vec::new();
                    let mut push = |w: &mut PlWriter, k: i128, v: Uid| {
                        keys.push(Value::Uid(w.add(Value::Integer((k as i64).into()))));
                        vals.push(Value::Uid(v));
                    };
                    if !n.label.is_empty() {
                        let v = w.add(Value::String(n.label));
                        push(&mut w, attr::LABEL, v);
                    }
                    if !n.identifier.is_empty() {
                        let v = w.add(Value::String(n.identifier));
                        push(&mut w, attr::IDENTIFIER, v);
                    }
                    if !n.value.is_empty() {
                        let v = w.add(Value::String(n.value));
                        push(&mut w, attr::VALUE, v);
                    }
                    let xc = w.add(Value::Integer(n.xc_type.into()));
                    push(&mut w, attr::AUTOMATION_TYPE, xc);
                    let yes_en = w.add(Value::Boolean(true));
                    push(&mut w, attr::ENABLED, yes_en);
                    let yes_vis = w.add(Value::Boolean(true));
                    push(&mut w, attr::VISIBLE, yes_vis);
                    if let Some((x, y, ww, h)) = n.frame {
                        let rect_str = w.add(Value::String(format!("{{{{{x}, {y}}}, {{{ww}, {h}}}}}")));
                        let nv_cls = w.class("NSValue");
                        let mut nv = Dictionary::new();
                        nv.insert("$class".into(), Value::Uid(nv_cls));
                        nv.insert("NS.rectval".into(), Value::Uid(rect_str));
                        let nv_uid = w.add(Value::Dictionary(nv));
                        push(&mut w, attr::FRAME, nv_uid);
                    }
                    if !n.children.is_empty() {
                        let kids: Vec<Value> = n.children.iter().map(|c| Value::Uid(w.obj_ref(*c))).collect();
                        let arr_cls = w.class("NSArray");
                        let mut arr = Dictionary::new();
                        arr.insert("$class".into(), Value::Uid(arr_cls));
                        arr.insert("NS.objects".into(), Value::Array(kids));
                        let arr_uid = w.add(Value::Dictionary(arr));
                        push(&mut w, attr::CHILDREN, arr_uid);
                    }
                    let dict_cls = w.class("NSDictionary");
                    let mut dict = Dictionary::new();
                    dict.insert("$class".into(), Value::Uid(dict_cls));
                    dict.insert("NS.keys".into(), Value::Array(keys));
                    dict.insert("NS.objects".into(), Value::Array(vals));
                    let dict_uid = w.add(Value::Dictionary(dict));
                    (assoc, dict_uid, 0i64)
                }
            };
            let cls = w.class("AXPTranslatorResponse");
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(cls));
            resp.insert("associatedRequestType".into(), Value::Integer(request::ATTRIBUTES.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(err_code.into()));
            resp.insert("associatedTranslationObject".into(), Value::Uid(assoc));
            resp.insert("resultData".into(), Value::Uid(result_uid));
            w.objects[root.get() as usize] = Value::Dictionary(resp);
            w.finish(root)
        }

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = dtx::reply(&f, Some(Value::Integer(7u64.into())));
                        if w.write_all(&rep).await.is_err() {
                            return;
                        }
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        let req_type = req.field("requestType").and_then(Obj::as_int).unwrap_or(0) as i64;
                        let body = match req_type {
                            request::FRONTMOST_APP => match frontmost() {
                                TestAxFrontmost::Ok(obj) => encode_obj_reply(request::FRONTMOST_APP, Some(obj)),
                                TestAxFrontmost::Close => return,
                            },
                            request::APP_OBJECT => {
                                let pid = req
                                    .field("parameters")
                                    .and_then(|p| p.field("pid"))
                                    .and_then(Obj::as_int)
                                    .unwrap_or(0) as i64;
                                encode_obj_reply(request::APP_OBJECT, Some(ObjectRef { pid, id: 1, is_app: true }))
                            }
                            request::ATTRIBUTES => {
                                let Some(tr) = req.field("translation") else { continue };
                                let obj = ObjectRef {
                                    pid: tr.field("pid").and_then(Obj::as_int).unwrap_or(0) as i64,
                                    id: tr.field("objectID").and_then(Obj::as_int).unwrap_or(0) as u64,
                                    is_app: tr.field("isApplicationElement").and_then(Obj::as_bool).unwrap_or(false),
                                };
                                encode_attrs_reply(obj, attrs(obj))
                            }
                            request::HIT_TEST => {
                                let Some(Obj::Point(x, y)) = req.field("parameters").and_then(|p| p.field("point"))
                                else {
                                    continue;
                                };
                                encode_obj_reply(request::HIT_TEST, hits(*x, *y))
                            }
                            _ => continue,
                        };
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if w.write_all(&msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(Box::new(ours) as Box<dyn idevice::ReadWrite>, Duration::from_secs(2))
            .await
            .expect("test AX duplex handshake");
        self.ax = Some(session);
        if let Some(pid) = springboard_pid {
            self.ax_cache.observe_processes(
                &[(pid as u64, "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into())],
                Instant::now(),
            );
        }
        server
    }
}

#[cfg(test)]
mod wedge_tests {
    use super::*;

    /// SpringBoard's number is gone by for 1 minute, then looked up again (it gets a new one when it restarts)
    #[test]
    fn springboard_s_number_is_looked_up_again() {
        let t0 = Instant::now();
        assert_eq!(SPRINGBOARD_RECHECK, Duration::from_secs(60));
        assert!(still_fresh(t0, t0 + Duration::from_secs(30)));
        assert!(!still_fresh(t0, t0 + SPRINGBOARD_RECHECK));
        assert!(still_fresh(t0 + Duration::from_secs(5), t0), "a clock read before it: still fresh");
        assert!(is_springboard_front(Some(42), 42));
        assert!(!is_springboard_front(Some(42), 99));
        assert!(!is_springboard_front(None, 42));
    }

    /// remoteAXService not answering is an error of its own (the daemon restarts axauditd for it), carrying structured
    /// diagnostics, while a write-stalled I/O timeout maps to `DeviceError::Timeout` (tunnel rebuild, never axauditd restart).
    #[test]
    fn an_unanswered_accessibility_service_is_told_apart_and_reads_as_a_timeout() {
        let detail = ictl_ax::TimeoutDetail {
            op: ictl_ax::TimeoutOp::DeviceApiVersion,
            phase: ictl_ax::TimeoutPhase::Reply,
            waited: Duration::from_secs(2),
            budget: Duration::from_secs(2),
            skipped_replies: 0,
            session_age: Duration::from_secs(2),
            since_last_frame: None,
        };
        let expected = format!("remoteAXService: {detail}");
        let e = DeviceError::from(ictl_ax::AxError::Timeout(detail));
        assert!(
            matches!(&e, DeviceError::AxUnanswered { why: w, handshake: true } if w.to_string() == expected),
            "{e:?}"
        );
        assert_eq!(e.ax_stuck().map(|(k, _)| k), Some(crate::AxStuckKind::HandshakeUnanswered));
        assert_eq!(e.to_string(), DeviceError::Timeout(expected.into()).to_string());

        let stalled = ictl_ax::AxError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "writing frontmost_app [phase=write, waited=80ms/80ms, session=100ms, last_frame=10ms]",
        ));
        let mapped = DeviceError::from(stalled);
        assert!(
            matches!(&mapped, DeviceError::Timeout(w) if w.to_string().contains("remoteAXService: writing frontmost_app [phase=write,")),
            "stalled write must map to DeviceError::Timeout (tunnel rebuild), got {mapped:?}"
        );

        let broken =
            DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")));
        assert!(matches!(broken, DeviceError::Idevice(_)), "{broken:?}");
        assert!(!broken.is_tunnel_closed(), "single-stream peer RST must not be classified as dead tunnel");

        let adapter_dead = DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            crate::AdapterClosedError::new("adapter closed"),
        )));
        assert!(matches!(adapter_dead, DeviceError::TunnelClosed(_)), "{adapter_dead:?}");
        assert!(adapter_dead.is_tunnel_closed());

        let chan_closed = DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            crate::AdapterClosedError::new("transport closed"),
        )));
        assert!(matches!(chan_closed, DeviceError::TunnelClosed(_)), "{chan_closed:?}");
        assert!(chan_closed.is_tunnel_closed());

        let transport_timed_out = DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            crate::AdapterClosedError::new("transport write timed out"),
        )));
        assert!(matches!(transport_timed_out, DeviceError::TunnelClosed(_)), "{transport_timed_out:?}");
        assert!(transport_timed_out.is_tunnel_closed());

        // Untyped bare-string BrokenPipe/NetworkUnreachable without AdapterClosedError must NOT map to TunnelClosed.
        for (kind, msg) in [
            (std::io::ErrorKind::BrokenPipe, "adapter closed"),
            (std::io::ErrorKind::BrokenPipe, "channel closed"),
            (std::io::ErrorKind::NetworkUnreachable, "adapter closed"),
        ] {
            let untyped = DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(kind, msg)));
            assert!(
                !untyped.is_tunnel_closed(),
                "untyped {kind:?}({msg:?}) must not classify as dead tunnel: {untyped:?}"
            );
        }
    }

    /// An app that reads no elements at all is axauditd stuck too (restarted for, as `AxEmpty`), and says what it
    /// said before
    #[test]
    fn an_app_read_with_no_elements_is_classified_as_ax_empty() {
        let e = nothing_read();
        assert!(matches!(&e, DeviceError::AxEmpty(_)), "{e:?}");
        assert_eq!(e.ax_stuck().map(|(k, _)| k), Some(crate::AxStuckKind::EmptyTree));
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

    /// Root-only reads arriving every 30 s must not postpone the empty-app reconnect forever: the confirmation time is
    /// kept until the TTL expires, so one fresh session is still tried about every ten minutes.
    #[test]
    fn repeated_root_only_reads_still_reach_the_empty_app_reconnect() {
        let t0 = Instant::now();
        let mut remembered = next_empty_pid(None, 1, None, false, 500, t0);
        assert_eq!(remembered, Some((t0, 500)));
        let mut reconnects = Vec::new();
        for step in 1..=25u32 {
            let now = t0 + Duration::from_secs(30) * step;
            if should_reconnect_ax(1, None, true, remembered, 500, now) {
                reconnects.push(step * 30);
                // the reconnect opens a fresh session, which forgets the remembered PID
                remembered = None;
            }
            remembered = next_empty_pid(remembered, 1, None, false, 500, now);
        }
        assert_eq!(reconnects, [600], "exactly one fresh-session check after the TTL");
        assert_eq!(remembered, Some((t0 + Duration::from_secs(600), 500)));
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

    /// P2 regression: when a reconnect retry times out with no elements after another app (pid 22) came to the
    /// foreground, `resolve_retry_result` must NEVER attach app A's (pid 11) cached root element onto app B's PID;
    /// reusing the first read's root element is only allowed when both reads refer to the same app PID.
    #[test]
    fn retry_fallback_verifies_app_identity_before_reusing_previous_elements() {
        let app_a = ObjectRef { pid: 11, id: 1, is_app: true };
        let app_b = ObjectRef { pid: 22, id: 1, is_app: true };
        let root_a = Element { object: Some(app_a), label: "AppA".into(), ..Default::default() };
        let root_b = Element { object: Some(app_b), label: "AppB".into(), ..Default::default() };
        let timeout = Some(ictl_ax::WalkCutoff::Timeout);

        // App switched A (11) -> B (22) and retry timed out empty: must NOT attach pid 11's root onto pid 22.
        let (out_app, out_els, out_cutoff) =
            resolve_retry_result(app_a, vec![root_a.clone()], app_b, Vec::new(), timeout);
        assert_eq!(out_app.pid, 22);
        assert!(out_els.is_empty(), "must not attach App A element onto App B: {out_els:?}");
        assert_eq!(out_cutoff, timeout);

        // Same app A (11) -> A (11) and retry timed out empty: preserves App A's root with matching PID 11.
        let (out_app, out_els, out_cutoff) =
            resolve_retry_result(app_a, vec![root_a.clone()], app_a, Vec::new(), timeout);
        assert_eq!(out_app.pid, 11);
        assert_eq!(out_els.len(), 1);
        assert_eq!(out_els[0].pid(), 11);
        assert_eq!(out_cutoff, timeout);

        // App switched A (11) -> B (22) and retry returned App B elements: returns App B consistently.
        let (out_app, out_els, out_cutoff) =
            resolve_retry_result(app_a, vec![root_a.clone()], app_b, vec![root_b], None);
        assert_eq!(out_app.pid, 22);
        assert_eq!(out_els.len(), 1);
        assert_eq!(out_els[0].pid(), 22);
        assert_eq!(out_cutoff, None);

        // Non-timeout empty retry on same app still returns empty so stuck `axauditd` detection triggers.
        let (out_app, out_els, out_cutoff) = resolve_retry_result(app_a, vec![root_a], app_a, Vec::new(), None);
        assert_eq!(out_app.pid, 11);
        assert!(out_els.is_empty());
        assert_eq!(out_cutoff, None);
    }

    /// Encodes a minimal NSKeyedArchiver `AXPTranslatorResponse` returning `obj` for `req_type` (`APP_OBJECT` or
    /// `FRONTMOST_APP`).
    fn encode_object_response(req_type: i64, obj: ObjectRef) -> Vec<u8> {
        use plist::{Dictionary, Uid, Value};
        // Objects table:
        // 0: "$null"
        // 1: root AXPTranslatorResponse dict
        // 2: AXPTranslationObject dict
        // 3: objectID integer
        // 4: $class AXPTranslationObject
        // 5: $class AXPTranslatorResponse
        let mut cls_obj = Dictionary::new();
        cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
        cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
        let mut cls_resp = Dictionary::new();
        cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
        cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

        let mut trans = Dictionary::new();
        trans.insert("$class".into(), Value::Uid(Uid::new(4)));
        trans.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));
        trans.insert("objectID".into(), Value::Uid(Uid::new(3)));
        trans.insert("pid".into(), Value::Integer(obj.pid.into()));

        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(5)));
        resp.insert("associatedRequestType".into(), Value::Integer(req_type.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));

        let mut archive = Dictionary::new();
        archive.insert("$version".into(), Value::Integer(100_000u64.into()));
        archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        archive.insert("$top".into(), Value::Dictionary(top));
        archive.insert(
            "$objects".into(),
            Value::Array(vec![
                Value::String("$null".into()),
                Value::Dictionary(resp),
                Value::Dictionary(trans),
                Value::Integer(obj.id.into()),
                Value::Dictionary(cls_obj),
                Value::Dictionary(cls_resp),
            ]),
        );
        let mut out = Vec::new();
        Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
        out
    }

    /// P2 regression: overlay root-object lookup (`app_object`) and child walk must share one absolute deadline so a
    /// slow `app_object` lookup does not leave a full fresh `OVERLAY_BUDGET` for the walk afterward.
    #[tokio::test(start_paused = true)]
    async fn overlay_root_lookup_and_walk_share_single_absolute_deadline() {
        use tokio::io::AsyncWriteExt;

        let sb_obj = ObjectRef { pid: 55, id: 1, is_app: true };
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            == Some(ictl_ax::session::request::APP_OBJECT as i128)
                        {
                            // Delay root-object lookup by 250 ms out of the 500 ms total budget.
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            let body = encode_object_response(ictl_ax::session::request::APP_OBJECT, sb_obj);
                            let msg = ictl_ax::dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![ictl_ax::archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if w.write_all(&msg).await.is_err() {
                                return;
                            }
                        }
                        // Leave ATTRIBUTES unanswered so the walk runs until its remaining budget expires.
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let mut root_slot = None;
        let t0 = tokio::time::Instant::now();
        let budget = Duration::from_millis(500);
        let (els, cutoff) =
            walk_overlay_with_session(&session, &mut root_slot, sb_obj.pid, OVERLAY_LIMIT, t0 + budget).await.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(root_slot, Some(sb_obj), "root object resolved and cached");
        assert!(els.is_empty());
        assert_eq!(cutoff, Some(ictl_ax::WalkCutoff::Timeout));
        // Must stay bounded to exact shared 500 ms budget (NOT 250 ms + 500 ms = 750 ms).
        assert_eq!(elapsed, budget, "overlay root lookup + walk overran shared 500ms budget: {elapsed:?}");

        server.abort();
    }

    /// P2 regression: a slow reconnect handshake or `frontmost_app` lookup during retry must be cut off at the shared
    /// `walk_deadline` instead of waiting full `CONNECT_WAIT` / `REQUEST_TIMEOUT`.
    #[tokio::test(start_paused = true)]
    async fn slow_frontmost_during_retry_cuts_off_at_shared_deadline() {
        use tokio::io::AsyncWriteExt;

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                if f.selector().as_deref() == Some("deviceAPIVersion") {
                    let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                    let _ = w.write_all(&rep).await;
                }
                // Intentionally never reply to FRONTMOST_APP.
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let t0 = tokio::time::Instant::now();
        let budget = Duration::from_millis(200);
        let err = frontmost_until(&session, t0 + budget).await.unwrap_err();
        let elapsed = t0.elapsed();
        assert!(is_timeout_err(&err), "{err:?}");
        assert_eq!(elapsed, budget, "frontmost_until overran 200ms deadline: {elapsed:?}");

        server.abort();
    }

    /// Encodes a synthetic `AXPTranslatorResponse` with `resultData = $null` (e.g. "no frontmost app").
    fn encode_null_response(req_type: i64) -> Vec<u8> {
        use plist::{Dictionary, Uid, Value};
        let mut cls_resp = Dictionary::new();
        cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
        cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        resp.insert("associatedRequestType".into(), Value::Integer(req_type.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(0)));

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));

        let mut archive = Dictionary::new();
        archive.insert("$version".into(), Value::Integer(100_000u64.into()));
        archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        archive.insert("$top".into(), Value::Dictionary(top));
        archive.insert(
            "$objects".into(),
            Value::Array(vec![Value::String("$null".into()), Value::Dictionary(resp), Value::Dictionary(cls_resp)]),
        );
        let mut out = Vec::new();
        Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
        out
    }

    /// P2 regression: when PID 11's overlay root lookup times out and the session is reused for PID 22 while replies
    /// arrive in original request order ([PID 11, PID 22]), `walk_overlay_with_session` must never cache PID 11's root
    /// object in `root_slot`.
    #[tokio::test]
    async fn overlay_root_lookup_never_caches_late_reply_from_previous_pid() {
        use tokio::io::AsyncWriteExt;

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            let mut pending = Vec::new();
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            != Some(ictl_ax::session::request::APP_OBJECT as i128)
                        {
                            continue;
                        }
                        let pid = req
                            .field("parameters")
                            .and_then(|p| p.field("pid"))
                            .and_then(ictl_ax::Obj::as_int)
                            .unwrap_or(0) as i64;
                        pending.push(pid);
                        if pending.len() == 2 {
                            for p in pending.drain(..) {
                                let body = encode_object_response(
                                    ictl_ax::session::request::APP_OBJECT,
                                    ObjectRef { pid: p, id: p as u64, is_app: true },
                                );
                                let msg = ictl_ax::dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![ictl_ax::archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if w.write_all(&msg).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let mut root_slot = None;
        let (els, cutoff) = walk_overlay_with_session(
            &session,
            &mut root_slot,
            11,
            OVERLAY_LIMIT,
            tokio::time::Instant::now() + Duration::from_millis(60),
        )
        .await
        .unwrap();
        assert!(els.is_empty());
        assert_eq!(cutoff, Some(ictl_ax::WalkCutoff::Timeout));
        assert!(root_slot.is_none());

        let err = walk_overlay_with_session(
            &session,
            &mut root_slot,
            22,
            OVERLAY_LIMIT,
            tokio::time::Instant::now() + Duration::from_millis(500),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ictl_ax::AxError::Closed), "{err:?}");
        assert!(root_slot.is_none(), "stale PID 11 root must never be cached for PID 22: {root_slot:?}");
        assert!(session.is_closed());

        server.abort();
    }

    /// P2 regression: when `remoteAXService` timely answers every `FRONTMOST_APP` query with an empty/null result until
    /// the retry budget (550 ms) runs out, `frontmost_until` must return the protocol error (`no frontmost app`) and
    /// NOT `DeviceError::AxUnanswered` (which would cause the daemon to kill and restart `axauditd`).
    #[tokio::test(start_paused = true)]
    async fn frontmost_protocol_empty_replies_do_not_escalate_to_ax_unanswered() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            == Some(ictl_ax::session::request::FRONTMOST_APP as i128)
                        {
                            calls_srv.fetch_add(1, Ordering::SeqCst);
                            let body = encode_null_response(ictl_ax::session::request::FRONTMOST_APP);
                            let msg = ictl_ax::dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![ictl_ax::archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if w.write_all(&msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        // With paused clock: attempts at t=0, 200ms, 400ms; at t=400ms left=150ms <= 200ms pause, stopping cleanly.
        let t0 = tokio::time::Instant::now();
        let err = frontmost_until(&session, t0 + Duration::from_millis(550)).await.unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(calls.load(Ordering::SeqCst), 3, "expected exactly 3 timely replies within 550ms");
        assert_eq!(
            elapsed,
            Duration::from_millis(400),
            "expected two 200ms pauses before stopping at 150ms remaining: {elapsed:?}"
        );
        assert!(
            matches!(&err, DeviceError::Idevice(msg) if msg.contains("no frontmost app")),
            "timely empty frontmost replies must preserve Protocol error, never AxUnanswered: {err:?}"
        );
        assert!(!matches!(err, DeviceError::AxUnanswered { .. }));

        server.abort();
    }

    /// P2 regression: when `remoteAXService` immediately replies with an empty/null `APP_OBJECT` (error 0) for a stale
    /// SpringBoard PID (e.g. PID 99 after a respring), `walk_overlay_with_session` must return `Err(AxError::Protocol)`
    /// immediately (not wait the full 2 s `OVERLAY_BUDGET` and return `Ok(Timeout)`) so `ax_overlays_report_until`
    /// invalidates the cached SpringBoard PID and refreshes it.
    #[tokio::test]
    async fn overlay_empty_app_object_reply_fails_fast_without_waiting_full_budget() {
        use tokio::io::AsyncWriteExt;

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            == Some(ictl_ax::session::request::APP_OBJECT as i128)
                        {
                            let body = encode_null_response(ictl_ax::session::request::APP_OBJECT);
                            let msg = ictl_ax::dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![ictl_ax::archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if w.write_all(&msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let mut root_slot = None;
        let t0 = tokio::time::Instant::now();
        let err = walk_overlay_with_session(&session, &mut root_slot, 99, OVERLAY_LIMIT, t0 + OVERLAY_BUDGET)
            .await
            .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(matches!(err, ictl_ax::AxError::Protocol(_)), "expected Protocol error, got {err:?}");
        assert!(elapsed < Duration::from_millis(300), "empty APP_OBJECT reply stalled overlay lookup for {elapsed:?}");
        assert!(root_slot.is_none());

        server.abort();
    }

    /// P2 regression: (1) when earlier `FRONTMOST_APP` retries received timely empty replies and the final attempt
    /// times out solely because the remaining total budget is shorter than one round-trip (`rem < REQUEST_TIMEOUT`),
    /// `frontmost_until` must preserve the last `Protocol` error rather than escalating to `AxUnanswered` (which would
    /// restart `axauditd`); (2) when the service genuinely stops answering for a full `REQUEST_TIMEOUT` while budget
    /// remains, it still reports `AxUnanswered`.
    #[tokio::test(start_paused = true)]
    async fn frontmost_final_attempt_truncated_by_total_budget_preserves_last_protocol_reply() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        // 1. Total budget (700 ms) is strictly below `REQUEST_TIMEOUT` (2 s): attempt 1 replies empty immediately
        //    (leaving ~500 ms of jitter margin above the 200 ms retry pause), and attempt 2 is left unanswered so it
        //    deterministically times out on the truncated total deadline rather than racing runner scheduling.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            == Some(ictl_ax::session::request::FRONTMOST_APP as i128)
                        {
                            let n = calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 1 {
                                let body = encode_null_response(ictl_ax::session::request::FRONTMOST_APP);
                                let msg = ictl_ax::dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![ictl_ax::archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if w.write_all(&msg).await.is_err() {
                                    return;
                                }
                            }
                            // Attempt 2 intentionally left unanswered so it times out on the < REQUEST_TIMEOUT budget.
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let t0 = tokio::time::Instant::now();
        let err = frontmost_until(&session, t0 + Duration::from_millis(700)).await.unwrap_err();
        assert_eq!(
            t0.elapsed(),
            Duration::from_millis(700),
            "truncated final attempt must end at exact 700ms deadline"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "expected attempt 1 to reply empty and attempt 2 to be truncated by budget"
        );
        assert!(
            matches!(&err, DeviceError::Idevice(msg) if msg.contains("no frontmost app")),
            "budget-truncated final retry must preserve last Protocol error, never AxUnanswered: {err:?}"
        );
        assert!(!matches!(err, DeviceError::AxUnanswered { .. }));
        server.abort();

        // 2. Real mid-retry hang: attempt 1 replies empty promptly, then attempt 2 has >= REQUEST_TIMEOUT remaining
        //    (budget = REQUEST_TIMEOUT + 1 s, giving ~800 ms jitter margin above the 200 ms pause without lengthening
        //    the 2 s request timeout) and hangs for the full REQUEST_TIMEOUT -> MUST still report AxUnanswered.
        let calls2 = Arc::new(AtomicUsize::new(0));
        let calls2_srv = calls2.clone();
        let (ours2, theirs2) = tokio::io::duplex(1 << 20);
        let server2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs2);
            let mut next_id = 100u32;
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                        let _ = w.write_all(&rep).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(ictl_ax::Obj::as_int)
                            == Some(ictl_ax::session::request::FRONTMOST_APP as i128)
                        {
                            let n = calls2_srv.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 1 {
                                let body = encode_null_response(ictl_ax::session::request::FRONTMOST_APP);
                                let msg = ictl_ax::dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![ictl_ax::archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if w.write_all(&msg).await.is_err() {
                                    return;
                                }
                            }
                            // Attempt 2 intentionally left unanswered.
                        }
                    }
                    _ => {}
                }
            }
        });

        let session2 = ictl_ax::Session::connect(ours2, Duration::from_secs(2)).await.unwrap();
        let t1 = tokio::time::Instant::now();
        let err2 = frontmost_until(&session2, t1 + ictl_ax::session::REQUEST_TIMEOUT + Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(
            t1.elapsed(),
            Duration::from_millis(200) + ictl_ax::session::REQUEST_TIMEOUT,
            "genuine hang must time out after 200ms pause + full REQUEST_TIMEOUT"
        );
        assert_eq!(calls2.load(Ordering::SeqCst), 2, "expected attempt 1 to reply empty and attempt 2 to hang");
        assert!(
            matches!(err2, DeviceError::AxUnanswered { handshake: false, .. }),
            "genuine full-timeout hang must report request AxUnanswered: {err2:?}"
        );
        server2.abort();
    }

    /// Encodes a synthetic `AXPTranslatorResponse` for `request::ATTRIBUTES` (`error != 0` or label + children).
    pub(super) fn encode_attr_response(
        object: ObjectRef,
        error: i64,
        label: Option<&str>,
        children: &[ObjectRef],
    ) -> Vec<u8> {
        use plist::{Dictionary, Uid, Value};

        let mut objects: Vec<Value> = vec![Value::String("$null".into())];
        fn add(objects: &mut Vec<Value>, v: Value) -> Uid {
            let uid = Uid::new(objects.len() as u64);
            objects.push(v);
            uid
        }
        fn class(objects: &mut Vec<Value>, name: &str) -> Uid {
            let mut d = Dictionary::new();
            d.insert("$classname".into(), Value::String(name.into()));
            d.insert("$classes".into(), Value::Array(vec![Value::String(name.into())]));
            add(objects, Value::Dictionary(d))
        }
        let obj_cls = class(&mut objects, "AXPTranslationObject");
        let arr_cls = class(&mut objects, "NSArray");
        let dict_cls = class(&mut objects, "NSDictionary");
        let resp_cls = class(&mut objects, "AXPTranslatorResponse");

        let encode_obj = |objects: &mut Vec<Value>, o: ObjectRef| -> Uid {
            let id_uid = add(objects, Value::Integer(o.id.into()));
            let mut d = Dictionary::new();
            d.insert("$class".into(), Value::Uid(obj_cls));
            d.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
            d.insert("objectID".into(), Value::Uid(id_uid));
            d.insert("pid".into(), Value::Integer(o.pid.into()));
            add(objects, Value::Dictionary(d))
        };

        let assoc = encode_obj(&mut objects, object);
        let result_uid = if error != 0 {
            Uid::new(0)
        } else {
            let mut keys = Vec::new();
            let mut vals = Vec::new();
            if let Some(l) = label {
                keys.push(Value::Uid(add(&mut objects, Value::Integer((ictl_ax::tree::attr::LABEL as i64).into()))));
                vals.push(Value::Uid(add(&mut objects, Value::String(l.into()))));
            }
            if !children.is_empty() {
                let kids: Vec<Value> = children.iter().map(|c| Value::Uid(encode_obj(&mut objects, *c))).collect();
                let mut arr = Dictionary::new();
                arr.insert("NS.objects".into(), Value::Array(kids));
                arr.insert("$class".into(), Value::Uid(arr_cls));
                let arr_uid = add(&mut objects, Value::Dictionary(arr));
                keys.push(Value::Uid(add(&mut objects, Value::Integer((ictl_ax::tree::attr::CHILDREN as i64).into()))));
                vals.push(Value::Uid(arr_uid));
            }
            let mut dict = Dictionary::new();
            dict.insert("NS.keys".into(), Value::Array(keys));
            dict.insert("NS.objects".into(), Value::Array(vals));
            dict.insert("$class".into(), Value::Uid(dict_cls));
            add(&mut objects, Value::Dictionary(dict))
        };

        let mut resp = Dictionary::new();
        resp.insert("associatedRequestType".into(), Value::Integer(ictl_ax::session::request::ATTRIBUTES.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(error.into()));
        resp.insert("associatedTranslationObject".into(), Value::Uid(assoc));
        resp.insert("resultData".into(), Value::Uid(result_uid));
        resp.insert("$class".into(), Value::Uid(resp_cls));
        let root_uid = add(&mut objects, Value::Dictionary(resp));

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(root_uid));
        let mut archive = Dictionary::new();
        archive.insert("$version".into(), Value::Integer(100_000u64.into()));
        archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        archive.insert("$top".into(), Value::Dictionary(top));
        archive.insert("$objects".into(), Value::Array(objects));
        let mut out = Vec::new();
        Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
        out
    }

    /// Case #329 regression: when SpringBoard restarts under a new PID, `run_overlays_report_until` must clear the
    /// stale SpringBoard PID/root and re-query whether `APP_OBJECT` returns a synthetic handle (with root `ATTRIBUTES`
    /// returning an error, as observed on iOS 27) OR returns `$null`/protocol error; must NOT re-walk when the PID did
    /// not change (case #232); must NOT clear/re-query when a live root has unreadable child(ren); and must bound both
    /// attempts to a single shared `deadline`.
    #[tokio::test]
    async fn overlays_refresh_springboard_pid_on_unreadable_root_but_not_on_unreadable_children() {
        use std::collections::VecDeque;
        use tokio::io::AsyncWriteExt;

        #[derive(Clone, Copy)]
        enum DeadAppObjMode {
            /// iOS 27 real behavior: `APP_OBJECT` synthesizes an `ObjectRef` for a dead PID; `ATTRIBUTES` fails on root.
            SyntheticThenUnreadableRoot,
            /// Alternative behavior: `APP_OBJECT` itself replies `$null` for a dead PID.
            NullAppObject,
        }

        #[derive(Clone, Copy)]
        enum LiveWalkMode {
            Healthy,
            PartialUnreadableChild,
            OnlyChildUnreadable,
            SlowSecondWalk,
        }

        async fn spawn_phone(
            dead_pid: i64,
            live_pid: i64,
            dead_mode: DeadAppObjMode,
            live_mode: LiveWalkMode,
        ) -> (ictl_ax::Session<tokio::io::DuplexStream>, tokio::task::JoinHandle<()>) {
            let (ours, theirs) = tokio::io::duplex(1 << 20);
            let server = tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(theirs);
                let mut next_id = 100u32;
                while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                    match f.selector().as_deref() {
                        Some("deviceAPIVersion") => {
                            let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                            let _ = w.write_all(&rep).await;
                        }
                        Some("processDataFromHost:") => {
                            let Some(ictl_ax::Obj::Data(inner)) = f.first_arg() else { continue };
                            let Ok(req) = ictl_ax::archive::decode(&inner) else { continue };
                            let req_type = req.field("requestType").and_then(ictl_ax::Obj::as_int);
                            let body = if req_type == Some(ictl_ax::session::request::APP_OBJECT as i128) {
                                let pid = req
                                    .field("parameters")
                                    .and_then(|p| p.field("pid"))
                                    .and_then(ictl_ax::Obj::as_int)
                                    .unwrap_or(0) as i64;
                                if pid == dead_pid && matches!(dead_mode, DeadAppObjMode::NullAppObject) {
                                    encode_null_response(ictl_ax::session::request::APP_OBJECT)
                                } else {
                                    encode_object_response(
                                        ictl_ax::session::request::APP_OBJECT,
                                        ObjectRef { pid, id: 1, is_app: true },
                                    )
                                }
                            } else if req_type == Some(ictl_ax::session::request::ATTRIBUTES as i128) {
                                let Some(obj) = req.field("translation").and_then(|t| {
                                    Some(ObjectRef {
                                        pid: t.field("pid")?.as_int()? as i64,
                                        id: t.field("objectID")?.as_int()? as u64,
                                        is_app: t
                                            .field("isApplicationElement")
                                            .and_then(ictl_ax::Obj::as_bool)
                                            .unwrap_or(false),
                                    })
                                }) else {
                                    continue;
                                };
                                if obj.pid == dead_pid {
                                    encode_attr_response(obj, -25202, None, &[])
                                } else if obj.pid == live_pid {
                                    match live_mode {
                                        LiveWalkMode::Healthy => match obj.id {
                                            1 => encode_attr_response(
                                                obj,
                                                0,
                                                Some(" "),
                                                &[ObjectRef { pid: live_pid, id: 2, is_app: false }],
                                            ),
                                            2 => encode_attr_response(obj, 0, Some("Allow Paste"), &[]),
                                            _ => encode_attr_response(obj, -25212, None, &[]),
                                        },
                                        LiveWalkMode::PartialUnreadableChild => match obj.id {
                                            1 => encode_attr_response(
                                                obj,
                                                0,
                                                Some(" "),
                                                &[
                                                    ObjectRef { pid: live_pid, id: 2, is_app: false },
                                                    ObjectRef { pid: live_pid, id: 3, is_app: false },
                                                ],
                                            ),
                                            2 => encode_attr_response(obj, 0, Some("Status"), &[]),
                                            _ => encode_attr_response(obj, -25212, None, &[]),
                                        },
                                        LiveWalkMode::OnlyChildUnreadable => match obj.id {
                                            1 => encode_attr_response(
                                                obj,
                                                0,
                                                Some(" "),
                                                &[ObjectRef { pid: live_pid, id: 3, is_app: false }],
                                            ),
                                            _ => encode_attr_response(obj, -25212, None, &[]),
                                        },
                                        LiveWalkMode::SlowSecondWalk => {
                                            tokio::time::sleep(Duration::from_millis(400)).await;
                                            encode_attr_response(obj, 0, Some(" "), &[])
                                        }
                                    }
                                } else {
                                    encode_attr_response(obj, -25202, None, &[])
                                }
                            } else {
                                continue;
                            };
                            let msg = ictl_ax::dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![ictl_ax::archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if w.write_all(&msg).await.is_err() {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
            });
            let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
            (session, server)
        }

        let sb_procs = |pid: i64| vec![(pid as u64, "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into())];
        let seed_cache = |pid: i64, now: Instant, root: Option<ObjectRef>| SpringBoardCache {
            springboard: Some((now, pid)),
            springboard_app: root,
            ax_empty_pid: None,
        };

        struct FakeOverlayOps<'a> {
            session: &'a ictl_ax::Session<tokio::io::DuplexStream>,
            cache: SpringBoardCache,
            now: Instant,
            proc_replies: VecDeque<(Duration, Vec<(u64, String)>)>,
            pid_lookups: usize,
            walk_calls: usize,
        }

        impl OverlayFetchOps for &mut FakeOverlayOps<'_> {
            fn cache(&self) -> &SpringBoardCache {
                &self.cache
            }

            fn cache_mut(&mut self) -> &mut SpringBoardCache {
                &mut self.cache
            }

            fn now(&self) -> Instant {
                self.now
            }

            async fn fetch_processes(&mut self, rem: Duration) -> std::result::Result<Option<Vec<(u64, String)>>, ()> {
                self.pid_lookups += 1;
                let (delay, procs) = self.proc_replies.pop_front().expect("unexpected extra process lookup");
                if !delay.is_zero() {
                    if delay >= rem {
                        tokio::time::sleep(rem).await;
                        return Err(());
                    }
                    tokio::time::sleep(delay).await;
                }
                Ok(Some(procs))
            }

            async fn walk_overlays(
                &mut self,
                sb: i64,
                deadline: Instant,
            ) -> Result<(Vec<Element>, Option<ictl_ax::WalkCutoff>)> {
                self.walk_calls += 1;
                walk_overlay_with_session(
                    self.session,
                    &mut self.cache.springboard_app,
                    sb,
                    OVERLAY_LIMIT,
                    tokio::time::Instant::from_std(deadline),
                )
                .await
                .map_err(DeviceError::from)
            }
        }

        let t_now = Instant::now();

        // 1a & 1b. Both dead-PID modes (synthetic APP_OBJECT + unreadable root, AND null APP_OBJECT), tested both
        //          with uncached root_slot and pre-cached stale root_slot: production `SpringBoardCache::clear_springboard`
        //          clears stale 10, `observe_processes` refreshes to 20, and overlays read cleanly.
        for dead_mode in [DeadAppObjMode::SyntheticThenUnreadableRoot, DeadAppObjMode::NullAppObject] {
            for pre_cached_root in [None, Some(ObjectRef { pid: 10, id: 1, is_app: true })] {
                let (session, srv) = spawn_phone(10, 20, dead_mode, LiveWalkMode::Healthy).await;
                let mut ops = FakeOverlayOps {
                    session: &session,
                    cache: seed_cache(10, t_now, pre_cached_root),
                    now: t_now,
                    proc_replies: VecDeque::from([(Duration::ZERO, sb_procs(20))]),
                    pid_lookups: 0,
                    walk_calls: 0,
                };
                let ov = run_overlays_report_until(999, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
                assert_eq!(ov.cutoff, None);
                assert_eq!(ov.elements.len(), 1);
                assert_eq!(ov.elements[0].label, "Allow Paste");
                assert_eq!(ov.springboard_pid, Some(20));
                assert!(ov.has_overlay());
                assert_eq!(ops.cache.pid(), Some(20));
                assert_eq!(ops.cache.springboard_app, Some(ObjectRef { pid: 20, id: 1, is_app: true }));
                assert_eq!(ops.pid_lookups, 1);
                assert_eq!(ops.walk_calls, 2);
                srv.abort();
            }
        }

        // 2. Restarted SpringBoard (pid 20) IS the frontmost app (`app_pid == 20`): clears stale 10, refreshes to 20,
        //    returns `(vec![], None)` without walking pid 20 as an overlay; `apply_overlays` flips `springboard_front`.
        {
            let (session, srv) =
                spawn_phone(10, 20, DeadAppObjMode::SyntheticThenUnreadableRoot, LiveWalkMode::Healthy).await;
            let mut ops = FakeOverlayOps {
                session: &session,
                cache: seed_cache(10, t_now, None),
                now: t_now,
                proc_replies: VecDeque::from([(Duration::ZERO, sb_procs(20))]),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let ov = run_overlays_report_until(20, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
            assert_eq!(ov.cutoff, None);
            assert!(ov.elements.is_empty());
            assert_eq!(ov.springboard_pid, Some(20));
            assert!(!ov.has_overlay());
            let mut screen = AxScreen {
                app: Vec::new(),
                app_complete: true,
                app_cutoff: None,
                overlays: Vec::new(),
                overlays_complete: true,
                overlays_cutoff: None,
                app_pid: 20,
                springboard_front: false,
                at: Instant::now(),
            };
            assert!(screen.apply_overlays(ov), "refreshing SpringBoard PID to app_pid must flip springboard_front");
            assert!(screen.springboard_front);
            assert!(screen.overlays_complete);
            assert_eq!(ops.cache.pid(), Some(20));
            assert_eq!(ops.pid_lookups, 1);
            assert_eq!(ops.walk_calls, 1, "once new SpringBoard == app_pid, must not walk overlays again");
            srv.abort();
        }

        // 3. Unchanged PID (case #232): root unreadable on pid 10, re-query still says pid 10 -> returns Unreadable
        //    without walking pid 10 a second time (tested for both dead modes).
        for dead_mode in [DeadAppObjMode::SyntheticThenUnreadableRoot, DeadAppObjMode::NullAppObject] {
            let (session, srv) = spawn_phone(10, 20, dead_mode, LiveWalkMode::Healthy).await;
            let mut ops = FakeOverlayOps {
                session: &session,
                cache: seed_cache(10, t_now, None),
                now: t_now,
                proc_replies: VecDeque::from([(Duration::ZERO, sb_procs(10))]),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let ov = run_overlays_report_until(999, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
            assert!(ov.elements.is_empty());
            assert_eq!(ov.cutoff, Some(ictl_ax::WalkCutoff::Unreadable));
            assert_eq!(ov.springboard_pid, Some(10));
            assert_eq!(ops.pid_lookups, 1);
            assert_eq!(ops.walk_calls, 1, "same PID must not be walked twice (case #232)");
            srv.abort();
        }

        // 4. Live SpringBoard root with partial unreadable child -> returns partial result directly, NO clear/re-query.
        {
            let (session, srv) =
                spawn_phone(10, 20, DeadAppObjMode::SyntheticThenUnreadableRoot, LiveWalkMode::PartialUnreadableChild)
                    .await;
            let mut ops = FakeOverlayOps {
                session: &session,
                cache: seed_cache(20, t_now, None),
                now: t_now,
                proc_replies: VecDeque::new(),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let ov = run_overlays_report_until(999, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
            assert_eq!(ov.cutoff, Some(ictl_ax::WalkCutoff::Unreadable));
            assert_eq!(ov.elements.len(), 1);
            assert_eq!(ov.elements[0].label, "Status");
            assert_eq!(ov.springboard_pid, Some(20));
            assert_eq!(ops.pid_lookups, 0, "partial child failure must not invalidate SpringBoard cache");
            assert_eq!(ops.walk_calls, 1);
            srv.abort();
        }

        // 5. Live SpringBoard root whose ONLY child is unreadable -> returns ([], Unreadable) directly, NO clear/re-query.
        {
            let (session, srv) =
                spawn_phone(10, 20, DeadAppObjMode::SyntheticThenUnreadableRoot, LiveWalkMode::OnlyChildUnreadable)
                    .await;
            let mut ops = FakeOverlayOps {
                session: &session,
                cache: seed_cache(20, t_now, None),
                now: t_now,
                proc_replies: VecDeque::new(),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let ov = run_overlays_report_until(999, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
            assert!(ov.elements.is_empty());
            assert_eq!(ov.cutoff, Some(ictl_ax::WalkCutoff::Unreadable));
            assert_eq!(ov.springboard_pid, Some(20));
            assert_eq!(ops.pid_lookups, 0, "live root with unreadable child must not invalidate SpringBoard cache");
            assert_eq!(ops.walk_calls, 1);
            srv.abort();
        }

        // 6. Retry shares the same absolute deadline: slow refresh + slow second walk cut off at the single deadline.
        {
            let (session, srv) =
                spawn_phone(10, 20, DeadAppObjMode::SyntheticThenUnreadableRoot, LiveWalkMode::SlowSecondWalk).await;
            let mut ops = FakeOverlayOps {
                session: &session,
                cache: seed_cache(10, t_now, None),
                now: t_now,
                proc_replies: VecDeque::from([(Duration::from_millis(120), sb_procs(20))]),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let t0 = Instant::now();
            let ov = run_overlays_report_until(999, t0 + Duration::from_millis(250), &mut ops).await;
            let elapsed = t0.elapsed();
            assert!(ov.elements.is_empty());
            assert_eq!(ov.cutoff, Some(ictl_ax::WalkCutoff::Timeout));
            assert!(elapsed < Duration::from_millis(420), "retry overran shared 250ms deadline: {elapsed:?}");
            assert_eq!(ops.pid_lookups, 1);
            assert_eq!(ops.walk_calls, 2);
            srv.abort();
        }

        // 7. TTL expiry (`SPRINGBOARD_RECHECK` elapsed): re-queries processes proactively, clears stale `springboard_app`
        //    and any `ax_empty_pid` matching the new SpringBoard PID, and walks PID 20 directly without touching PID 10.
        {
            let (session, srv) =
                spawn_phone(10, 20, DeadAppObjMode::SyntheticThenUnreadableRoot, LiveWalkMode::Healthy).await;
            let mut cache = seed_cache(10, t_now, Some(ObjectRef { pid: 10, id: 1, is_app: true }));
            cache.ax_empty_pid = Some((t_now, 20));
            let mut ops = FakeOverlayOps {
                session: &session,
                cache,
                now: t_now + SPRINGBOARD_RECHECK,
                proc_replies: VecDeque::from([(Duration::ZERO, sb_procs(20))]),
                pid_lookups: 0,
                walk_calls: 0,
            };
            let ov = run_overlays_report_until(999, Instant::now() + OVERLAY_BUDGET, &mut ops).await;
            assert_eq!(ov.cutoff, None);
            assert_eq!(ov.elements.len(), 1);
            assert_eq!(ov.elements[0].label, "Allow Paste");
            assert_eq!(ov.springboard_pid, Some(20));
            assert_eq!(ops.cache.ax_empty_pid, None, "must clear ax_empty_pid matching new SpringBoard PID");
            assert_eq!(ops.cache.springboard_app, Some(ObjectRef { pid: 20, id: 1, is_app: true }));
            assert_eq!(ops.pid_lookups, 1);
            assert_eq!(ops.walk_calls, 1, "expired cache refreshes PID before walking");
            srv.abort();
        }
    }

    #[test]
    fn springboard_cache_tracks_ttl_app_handle_and_empty_pid() {
        let t0 = Instant::now();
        let sb_procs = |pid: i64| vec![(pid as u64, "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into())];
        let app10 = ObjectRef { pid: 10, id: 1, is_app: true };

        let mut cache = SpringBoardCache::default();
        assert_eq!(cache.pid(), None);
        assert_eq!(cache.fresh_pid(t0), None);

        // Observing PID 10 stores it; stays fresh until SPRINGBOARD_RECHECK, expires at SPRINGBOARD_RECHECK.
        assert_eq!(cache.observe_processes(&sb_procs(10), t0), Some(10));
        assert_eq!(cache.pid(), Some(10));
        assert_eq!(cache.fresh_pid(t0 + SPRINGBOARD_RECHECK - Duration::from_secs(1)), Some(10));
        assert_eq!(cache.fresh_pid(t0 + SPRINGBOARD_RECHECK), None);

        // Same PID keeps cached `springboard_app` and preserves unrelated `ax_empty_pid`.
        cache.springboard_app = Some(app10);
        cache.ax_empty_pid = Some((t0, 99));
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(cache.observe_processes(&sb_procs(10), t1), Some(10));
        assert_eq!(cache.springboard_app, Some(app10), "unchanged PID must keep springboard_app");
        assert_eq!(cache.ax_empty_pid, Some((t0, 99)), "unrelated ax_empty_pid must stay");
        assert_eq!(cache.fresh_pid(t1 + SPRINGBOARD_RECHECK - Duration::from_secs(1)), Some(10));

        // PID change (10 -> 20) clears stale `springboard_app` AND clears `ax_empty_pid` if it matches 20.
        cache.ax_empty_pid = Some((t1, 20));
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(cache.observe_processes(&sb_procs(20), t2), Some(20));
        assert_eq!(cache.pid(), Some(20));
        assert_eq!(cache.springboard_app, None, "changed SpringBoard PID must clear springboard_app");
        assert_eq!(cache.ax_empty_pid, None, "new SpringBoard PID must clear matching ax_empty_pid");

        // `on_ax_session_reset` clears session-scoped handles (`springboard_app`, `ax_empty_pid`) but keeps PID.
        cache.springboard_app = Some(ObjectRef { pid: 20, id: 2, is_app: true });
        cache.ax_empty_pid = Some((t2, 99));
        cache.on_ax_session_reset();
        assert_eq!(cache.pid(), Some(20));
        assert_eq!(cache.springboard_app, None);
        assert_eq!(cache.ax_empty_pid, None);

        // `clear_springboard` clears both `springboard` PID and `springboard_app`, leaving `ax_empty_pid` untouched.
        cache.springboard_app = Some(ObjectRef { pid: 20, id: 3, is_app: true });
        cache.ax_empty_pid = Some((t2, 99));
        cache.clear_springboard();
        assert_eq!(cache.pid(), None);
        assert_eq!(cache.fresh_pid(t2), None);
        assert_eq!(cache.springboard_app, None);
        assert_eq!(cache.ax_empty_pid, Some((t2, 99)));

        // Observing a process list without SpringBoard clears both PID and `springboard_app`.
        assert_eq!(cache.observe_processes(&sb_procs(30), t2), Some(30));
        cache.springboard_app = Some(ObjectRef { pid: 30, id: 4, is_app: true });
        assert_eq!(cache.observe_processes(&[], t2), None);
        assert_eq!(cache.pid(), None);
        assert_eq!(cache.springboard_app, None);
    }

    #[test]
    fn resolve_retry_err_classifies_empty_and_nonempty_retries() {
        let now = Instant::now();
        let expired = now;
        let remaining = now + Duration::from_secs(2);
        let ax_detail = || DeviceError::AxUnanswered {
            why:
                "remoteAXService: frontmost_app [phase=reply, waited=2000ms/2000ms, session=3000ms, last_frame=2000ms]"
                    .into(),
            handshake: false,
        };
        let write_stall = || {
            DeviceError::Timeout(
                "remoteAXService: writing frontmost_app [phase=write, waited=80ms/80ms, session=200ms, last_frame=50ms]"
                    .into(),
            )
        };

        // Non-empty first read: both AxUnanswered and Timeout preserve the first read; non-timeout propagates.
        assert!(matches!(resolve_retry_err(false, expired, now, ax_detail()), RetryErrAction::KeepPrevious));
        assert!(matches!(resolve_retry_err(false, expired, now, write_stall()), RetryErrAction::KeepPrevious));
        assert!(matches!(
            resolve_retry_err(false, expired, now, DeviceError::Idevice("boom".into())),
            RetryErrAction::Return(DeviceError::Idevice(ref m)) if m == "boom"
        ));

        // Empty first read + AxUnanswered + exhausted walk budget: returns nothing_read (`AxEmpty`, keeps restart
        // semantics under the empty-tree cooldown without misattributing leftover-budget expiry to the sub-step).
        match resolve_retry_err(true, expired, now, ax_detail()) {
            RetryErrAction::Return(err) => {
                assert!(matches!(err, DeviceError::AxEmpty(_)), "{err:?}");
                assert_eq!(err.ax_stuck().map(|(k, _)| k), Some(crate::AxStuckKind::EmptyTree));
                assert_eq!(err.to_string(), nothing_read().to_string());
            }
            RetryErrAction::KeepPrevious => panic!("empty first read must not KeepPrevious"),
        }

        // Empty first read + AxUnanswered + budget still remaining: preserves the rich diagnostic detail.
        match resolve_retry_err(true, remaining, now, ax_detail()) {
            RetryErrAction::Return(DeviceError::AxUnanswered { why: w, handshake: false }) => {
                assert!(w.to_string().contains("frontmost_app [phase=reply,"), "{w}");
            }
            other => panic!("expected original AxUnanswered detail, got {other:?}"),
        }

        // Empty first read + DeviceError::Timeout (tunnel/write stall) even when budget expired: MUST remain Timeout
        // so the daemon rebuilds the tunnel instead of misclassifying as nothing_read / restarting axauditd.
        match resolve_retry_err(true, expired, now, write_stall()) {
            RetryErrAction::Return(DeviceError::Timeout(w)) => {
                assert!(w.to_string().contains("writing frontmost_app [phase=write,"), "{w}");
            }
            other => panic!("expected Timeout to be preserved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn frontmost_until_expired_budget_delegates_to_session_budget_detail() {
        use tokio::io::AsyncWriteExt;

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = ictl_ax::dtx::read_frame(&mut r).await {
                if f.selector().as_deref() == Some("deviceAPIVersion") {
                    let rep = ictl_ax::dtx::reply(&f, Some(plist::Value::Integer(7u64.into())));
                    let _ = w.write_all(&rep).await;
                }
            }
        });
        let session = ictl_ax::Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = frontmost_until(&session, tokio::time::Instant::now()).await.unwrap_err();
        match err {
            DeviceError::AxUnanswered { why: w, handshake: false } => {
                let s = w.to_string();
                assert!(s.contains("remoteAXService: frontmost_app [phase=budget,"), "{s}");
                assert!(s.contains("session="), "{s}");
                assert!(!s.contains("last_frame=none"), "must carry real session last_frame: {s}");
            }
            other => panic!("expected AxUnanswered with session budget detail, got {other:?}"),
        }
        server.abort();
    }

    /// #336: a tunnel that doesn't answer the connect to the service's port is given up (a timeout, so it is rebuilt)
    /// after [`PORT_WAIT`], not after the handshake's whole [`CONNECT_WAIT`]
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_port_gives_the_tunnel_up_early() {
        let (ours, mut theirs) = tokio::io::duplex(1 << 20);
        // takes every packet, answers none
        let silent = tokio::spawn(async move { tokio::io::copy(&mut theirs, &mut tokio::io::sink()).await });
        let ip = |n: u16| std::net::IpAddr::V6(std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, n));
        let service = idevice::rsd::RsdService {
            entitlement: String::new(),
            port: 50000,
            uses_remote_xpc: false,
            features: None,
            service_version: None,
        };
        let mut tunnel = Tunnel {
            adapter: idevice::tcp::adapter::Adapter::new(Box::new(ours), ip(1), ip(2)).to_async_handle(),
            handshake: idevice::rsd::RsdHandshake {
                services: [(ictl_ax::SERVICE.to_owned(), service)].into(),
                protocol_version: 0,
                properties: Default::default(),
                uuid: String::new(),
            },
            hid: None,
            ax: None,
            ax_cache: SpringBoardCache::default(),
            sheets: Sheets::default(),
            screenshots: None,
            app_service: None,
            pasteboard: Default::default(),
            display_info: None,
            display: Default::default(),
            display_wish: Default::default(),
            ax_request_timeout: ictl_ax::session::REQUEST_TIMEOUT,
        };
        let t0 = tokio::time::Instant::now();
        let e = tunnel.ax().await.err().expect("nothing answered");
        assert!(matches!(e, DeviceError::Timeout(_)), "{e:?}");
        let took = t0.elapsed();
        assert!(took >= PORT_WAIT && took < PORT_WAIT + Duration::from_secs(1), "{took:?}");
        silent.abort();
    }

    #[test]
    fn ax_timeout_error_distinguishes_handshake_from_request_timeout() {
        let make = |op| {
            DeviceError::from(ictl_ax::AxError::Timeout(ictl_ax::TimeoutDetail {
                op,
                phase: ictl_ax::TimeoutPhase::Reply,
                waited: Duration::from_secs(4),
                budget: Duration::from_secs(4),
                skipped_replies: 0,
                session_age: Duration::from_secs(5),
                since_last_frame: Some(Duration::from_secs(4)),
            }))
        };
        let hs = make(ictl_ax::TimeoutOp::DeviceApiVersion);
        let (hs_kind, _) = hs.ax_stuck().expect("handshake timeout is ax_stuck");
        assert_eq!(hs_kind, crate::AxStuckKind::HandshakeUnanswered);
        assert!(!hs_kind.confirm_before_restart());

        for op in [ictl_ax::TimeoutOp::FrontmostApp, ictl_ax::TimeoutOp::Attributes, ictl_ax::TimeoutOp::AppObject] {
            let req = make(op);
            let (kind, _) = req.ax_stuck().expect("request timeout is ax_stuck");
            assert_eq!(kind, crate::AxStuckKind::Unanswered, "{op:?}");
            assert!(kind.confirm_before_restart(), "{op:?}");
        }
        assert!(!crate::AxStuckKind::EmptyTree.confirm_before_restart());
    }

    #[tokio::test]
    async fn ax_budgets_scale_with_configured_request_timeout() {
        let (mut tunnel, _peer) = Tunnel::for_test_duplex();
        // Default 4 s request timeout -> 6 s walk budget (> 4 s + root batch overhead), 8 s connect wait.
        assert_eq!(tunnel.ax_request_timeout(), Duration::from_secs(4));
        assert_eq!(tunnel.ax_walk_budget(), Duration::from_secs(6));
        assert_eq!(tunnel.ax_connect_wait(), Duration::from_secs(8));

        // Lower timeout (1 s) still preserves baseline WALK_BUDGET (4 s) and CONNECT_WAIT (8 s).
        tunnel.ax_request_timeout = Duration::from_secs(1);
        assert_eq!(tunnel.ax_walk_budget(), WALK_BUDGET);
        assert_eq!(tunnel.ax_connect_wait(), CONNECT_WAIT);

        // Higher timeout (10 s) scales walk budget to 12 s and connect wait to 10 s.
        tunnel.ax_request_timeout = Duration::from_secs(10);
        assert_eq!(tunnel.ax_walk_budget(), Duration::from_secs(12));
        assert_eq!(tunnel.ax_connect_wait(), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn ax_system_alert_bounded_caps_connect_and_walk_to_single_budget() {
        use ictl_ax::{Obj, archive, dtx, session::request};
        use plist::{Dictionary, Uid, Value};
        use tokio::io::AsyncWriteExt;

        fn encode_frontmost_reply(obj: ObjectRef) -> Vec<u8> {
            let mut cls_obj = Dictionary::new();
            cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
            cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

            let mut trans = Dictionary::new();
            trans.insert("$class".into(), Value::Uid(Uid::new(4)));
            trans.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));
            trans.insert("objectID".into(), Value::Uid(Uid::new(3)));
            trans.insert("pid".into(), Value::Integer(obj.pid.into()));

            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(5)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::FRONTMOST_APP.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(0i64.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut arch = Dictionary::new();
            arch.insert("$version".into(), Value::Integer(100_000u64.into()));
            arch.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            arch.insert("$top".into(), Value::Dictionary(top));
            arch.insert(
                "$objects".into(),
                Value::Array(vec![
                    Value::String("$null".into()),
                    Value::Dictionary(resp),
                    Value::Dictionary(trans),
                    Value::Integer(obj.id.into()),
                    Value::Dictionary(cls_obj),
                    Value::Dictionary(cls_resp),
                ]),
            );
            let mut out = Vec::new();
            Value::Dictionary(arch).to_writer_binary(&mut out).unwrap();
            out
        }

        // Helper: AX server that answers handshake + FRONTMOST_APP(pid), then stalls on subsequent requests.
        async fn tunnel_with_frontmost_then_stall(
            front_pid: i64,
            sb_pid: u64,
        ) -> (Tunnel, tokio::task::JoinHandle<()>) {
            let (ours, theirs) = tokio::io::duplex(1 << 20);
            let server = tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(theirs);
                let mut next_id = 100u32;
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    match f.selector().as_deref() {
                        Some("deviceAPIVersion") => {
                            let rep = dtx::reply(&f, Some(Value::Integer(7u64.into())));
                            if w.write_all(&rep).await.is_err() {
                                return;
                            }
                        }
                        Some("processDataFromHost:") => {
                            let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                            let Ok(req) = archive::decode(&inner) else { continue };
                            if req.field("requestType").and_then(Obj::as_int) == Some(request::FRONTMOST_APP as i128) {
                                let body = encode_frontmost_reply(ObjectRef { pid: front_pid, id: 1, is_app: true });
                                let msg = dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if w.write_all(&msg).await.is_err() {
                                    return;
                                }
                            }
                            // Deliberately stall all ATTRIBUTES / APP_OBJECT requests.
                        }
                        _ => {}
                    }
                }
            });
            let session =
                ictl_ax::Session::connect(Box::new(ours) as Box<dyn idevice::ReadWrite>, Duration::from_secs(2))
                    .await
                    .unwrap();
            let (mut tunnel, _peer) = Tunnel::for_test_duplex();
            tunnel.ax = Some(session);
            let sb = tunnel.ax_cache.observe_processes(
                &[(sb_pid, "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into())],
                Instant::now(),
            );
            assert_eq!(sb, Some(sb_pid as i64));
            (tunnel, server)
        }

        let budget = Duration::from_millis(180);

        // 1. Stalled SpringBoard walk must exit within `budget` (not 4-6 s `WALK_BUDGET`) with `AxUnanswered`.
        let (mut tunnel, server) = tunnel_with_frontmost_then_stall(99, 99).await;
        let t0 = Instant::now();
        let err = tunnel.ax_system_alert_bounded(budget).await.unwrap_err();
        let took = t0.elapsed();
        assert!(matches!(err, DeviceError::AxUnanswered { handshake: false, .. }), "{err:?}");
        assert!(took < Duration::from_millis(900), "bounded SpringBoard walk overran budget: {took:?}");
        server.abort();

        // 2. Stalled overlay walk (regular app frontmost) must exit within `budget` (not 2 s `OVERLAY_BUDGET`)
        //    with `overlays_complete == false`.
        let (mut tunnel, server) = tunnel_with_frontmost_then_stall(42, 99).await;
        let t0 = Instant::now();
        let screen = tunnel.ax_system_alert_bounded(budget).await.unwrap();
        let took = t0.elapsed();
        assert!(!screen.springboard_front);
        assert!(!screen.overlays_complete, "timed-out bounded overlay walk must mark overlays incomplete");
        assert!(took < Duration::from_millis(900), "bounded overlay walk overran budget: {took:?}");
        server.abort();
    }

    /// B1: `Tunnel::ax_element_at` forwards `target_display().await.map(|d| d.id)` to `remoteAXService` `HIT_TEST`
    /// (`displayId` = active display on foldables, omitted/`None` on single-display phones, respected on explicit wish).
    #[tokio::test]
    async fn ax_element_at_forwards_target_display_id_to_hit_test() {
        use ictl_ax::{Obj, archive, dtx, session::request};
        use plist::{Dictionary, Uid, Value};
        use tokio::io::AsyncWriteExt;

        fn encode_hit_test_reply(obj: ObjectRef) -> Vec<u8> {
            let mut cls_obj = Dictionary::new();
            cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
            cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

            let mut trans = Dictionary::new();
            trans.insert("$class".into(), Value::Uid(Uid::new(4)));
            trans.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));
            trans.insert("objectID".into(), Value::Uid(Uid::new(3)));
            trans.insert("pid".into(), Value::Integer(obj.pid.into()));

            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(5)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::HIT_TEST.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(0i64.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));

            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert(
                "$objects".into(),
                Value::Array(vec![
                    Value::String("$null".into()),
                    Value::Dictionary(resp),
                    Value::Dictionary(trans),
                    Value::Integer(obj.id.into()),
                    Value::Dictionary(cls_obj),
                    Value::Dictionary(cls_resp),
                ]),
            );
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        }

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let seen_displays = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<i64>>::new()));
        let seen_server = seen_displays.clone();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = dtx::reply(&f, Some(Value::Integer(7u64.into())));
                        if w.write_all(&rep).await.is_err() {
                            return;
                        }
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::HIT_TEST as i128) {
                            continue;
                        }
                        let disp = req
                            .field("parameters")
                            .and_then(|p| p.field("displayId"))
                            .and_then(Obj::as_int)
                            .map(|d| d as i64);
                        seen_server.lock().unwrap().push(disp);
                        let pid = 100 + disp.unwrap_or(0);
                        let body = encode_hit_test_reply(ObjectRef { pid, id: 7, is_app: false });
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if w.write_all(&msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(Box::new(ours) as Box<dyn idevice::ReadWrite>, Duration::from_secs(2))
            .await
            .unwrap();
        let (mut tunnel, _peer) = Tunnel::for_test_duplex();
        tunnel.ax = Some(session);

        let disp = |id: i64, unique: &str, primary: bool, active: bool| crate::display::DeviceDisplay {
            id,
            unique_id: unique.to_owned(),
            active,
            primary,
            name: None,
            integrated: Some(true),
            points: None,
        };

        // 1. Unfolded foldable: cover (id=1, inactive) + inner (id=2, active) -> HIT_TEST carries displayId=2.
        tunnel.display.listed(
            Instant::now(),
            &[disp(1, "cover", true, false), disp(2, "inner", false, true)],
            &crate::display::DisplayWish::Auto,
        );
        let obj = tunnel.ax_element_at(120.0, 240.0, Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(obj.pid, 102);

        // 2. Folded foldable: cover (id=1, active) + inner (id=2, inactive) -> HIT_TEST carries displayId=1.
        tunnel.display.listed(
            Instant::now(),
            &[disp(1, "cover", true, true), disp(2, "inner", false, false)],
            &crate::display::DisplayWish::Auto,
        );
        let obj = tunnel.ax_element_at(60.0, 80.0, Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(obj.pid, 101);

        // 3. Explicit display override (DisplayWish::Id(2)) wins even when cover is active -> displayId=2.
        tunnel.display_wish = crate::display::DisplayWish::Id(2);
        tunnel.display.listed(
            Instant::now(),
            &[disp(1, "cover", true, true), disp(2, "inner", false, false)],
            &tunnel.display_wish,
        );
        let obj = tunnel.ax_element_at(90.0, 90.0, Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(obj.pid, 102);

        // 4. Single-display phone -> displayId omitted (None).
        tunnel.display = crate::display::DisplayState::default();
        tunnel.display_wish = crate::display::DisplayWish::Auto;
        tunnel.display.listed(Instant::now(), &[disp(1, "main", true, true)], &crate::display::DisplayWish::Auto);
        let obj = tunnel.ax_element_at(10.0, 20.0, Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(obj.pid, 100);

        assert_eq!(*seen_displays.lock().unwrap(), [Some(2), Some(1), Some(2), None]);
        server.abort();
    }

    #[tokio::test]
    async fn ax_hit_element_handles_hit_miss_vanished_and_timeout() {
        use ictl_ax::{Obj, archive, dtx, session::request};
        use plist::{Dictionary, Uid, Value};
        use tokio::io::AsyncWriteExt;

        fn encode_hit_reply(obj: Option<ObjectRef>, err_code: i64) -> Vec<u8> {
            let mut objects: Vec<Value> = vec![Value::String("$null".into())];
            let mut push = |v: Value| -> Uid {
                objects.push(v);
                Uid::new((objects.len() - 1) as u64)
            };
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));
            let resp_cls = push(Value::Dictionary(cls_resp));

            let result_uid = match obj {
                Some(o) => {
                    let mut cls_obj = Dictionary::new();
                    cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
                    cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
                    let obj_cls = push(Value::Dictionary(cls_obj));
                    let id_uid = push(Value::Integer(o.id.into()));
                    let mut trans = Dictionary::new();
                    trans.insert("$class".into(), Value::Uid(obj_cls));
                    trans.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
                    trans.insert("objectID".into(), Value::Uid(id_uid));
                    trans.insert("pid".into(), Value::Integer(o.pid.into()));
                    push(Value::Dictionary(trans))
                }
                None => Uid::new(0),
            };

            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(resp_cls));
            resp.insert("associatedRequestType".into(), Value::Integer(request::HIT_TEST.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(err_code.into()));
            resp.insert("resultData".into(), Value::Uid(result_uid));
            let root_uid = push(Value::Dictionary(resp));

            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(root_uid));
            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert("$objects".into(), Value::Array(objects));
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        }

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let rep = dtx::reply(&f, Some(Value::Integer(7u64.into())));
                        if w.write_all(&rep).await.is_err() {
                            return;
                        }
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        let req_type = req.field("requestType").and_then(Obj::as_int);
                        let body = match req_type {
                            Some(t) if t == request::HIT_TEST as i128 => {
                                let x = match req.field("parameters").and_then(|p| p.field("point")) {
                                    Some(Obj::Point(x, _)) => *x as i64,
                                    _ => 0,
                                };
                                match x {
                                    10 => encode_hit_reply(Some(ObjectRef { pid: 50, id: 1, is_app: false }), 0),
                                    20 => encode_hit_reply(None, -25204),
                                    30 => encode_hit_reply(Some(ObjectRef { pid: 50, id: 2, is_app: false }), 0),
                                    40 => encode_hit_reply(Some(ObjectRef { pid: 50, id: 3, is_app: false }), 0),
                                    _ => encode_hit_reply(None, -25204),
                                }
                            }
                            Some(t) if t == request::ATTRIBUTES as i128 => {
                                let Some(o) = req.field("translation").and_then(|v| {
                                    Some(ObjectRef {
                                        pid: v.field("pid").and_then(Obj::as_int)? as i64,
                                        id: v.field("objectID").and_then(Obj::as_int)? as u64,
                                        is_app: v.field("isApplicationElement").and_then(Obj::as_bool).unwrap_or(false),
                                    })
                                }) else {
                                    continue;
                                };
                                match o.id {
                                    1 => super::wedge_tests::encode_attr_response(o, 0, Some("Wi-Fi"), &[]),
                                    2 => super::wedge_tests::encode_attr_response(o, -25212, None, &[]),
                                    3 => {
                                        // Stall longer than the test's shared budget so walk_report hits Timeout.
                                        tokio::time::sleep(Duration::from_millis(250)).await;
                                        super::wedge_tests::encode_attr_response(o, 0, Some("Late"), &[])
                                    }
                                    _ => super::wedge_tests::encode_attr_response(o, -25212, None, &[]),
                                }
                            }
                            _ => continue,
                        };
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if w.write_all(&msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = ictl_ax::Session::connect(Box::new(ours) as Box<dyn idevice::ReadWrite>, Duration::from_secs(2))
            .await
            .unwrap();
        let (mut tunnel, _peer) = Tunnel::for_test_duplex();
        tunnel.ax = Some(session);

        // 1. Hit + attributes succeed.
        let el = tunnel.ax_hit_element(10.0, 10.0, Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(el.label, "Wi-Fi");
        assert_eq!(el.object, Some(ObjectRef { pid: 50, id: 1, is_app: false }));

        // 2. HIT_TEST error (nothing at coordinate) -> Ok(None).
        assert!(tunnel.ax_hit_element(20.0, 10.0, Duration::from_secs(1)).await.unwrap().is_none());

        // 3. Element disappears between HIT_TEST and ATTRIBUTES -> Ok(None), never a fabricated default element.
        assert!(tunnel.ax_hit_element(30.0, 10.0, Duration::from_secs(1)).await.unwrap().is_none());

        // 4. ATTRIBUTES stalls past the shared wait budget -> Err(DeviceError::AxUnanswered), not Ok(None).
        let err = tunnel
            .ax_hit_element_with_connect(40.0, 10.0, Duration::from_millis(80), Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::AxUnanswered { handshake: false, .. }), "expected AxUnanswered: {err:?}");
        server.abort();
    }
}

#[cfg(test)]
mod sheet_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const SCREEN: (f64, f64) = (430.0, 932.0);
    /// Object 4 is a text view: hit tests answer with object 40 in it, which the read doesn't list
    const SHEET: [(u64, (f64, f64, f64, f64)); 3] =
        [(2, (16.0, 16.0, 44.0, 44.0)), (3, (38.0, 74.0, 107.0, 34.0)), (4, (54.0, 333.0, 318.0, 23.0))];

    fn obj(id: u64) -> ObjectRef {
        ObjectRef { pid: 20, id, is_app: false }
    }

    fn sheet() -> ictl_ax::node::Unplaced {
        let targets = SHEET.iter().map(|(id, f)| (obj(*id), *f)).collect();
        ictl_ax::node::Unplaced { pid: 20, targets, ..Default::default() }
    }

    /// Where the sheet is (None: something else covers it), how many hit tests were made, and how long each takes
    type Shown = Arc<Mutex<(Option<(f64, f64)>, u32, Duration)>>;

    async fn phone(at: Option<(f64, f64)>) -> (Tunnel, Shown, tokio::task::JoinHandle<()>, impl Sized) {
        let shown: Shown = Arc::new(Mutex::new((at, 0, Duration::ZERO)));
        let s = shown.clone();
        let (mut tunnel, peer) = Tunnel::for_test_duplex();
        let srv = tunnel
            .attach_test_ax_hits(
                Some(39),
                || TestAxFrontmost::Close,
                |o| {
                    let id = if o.id == 40 { 4 } else { o.id };
                    let frame = SHEET.iter().find(|(i, _)| *i == id).map(|(_, f)| *f);
                    Some(TestAxNode {
                        object: o,
                        label: String::new(),
                        identifier: String::new(),
                        value: String::new(),
                        xc_type: 1,
                        frame,
                        children: Vec::new(),
                    })
                },
                move |x, y| {
                    let mut s = s.lock().unwrap();
                    s.1 += 1;
                    std::thread::sleep(s.2);
                    let Some((dx, dy)) = s.0 else { return Some(ObjectRef { pid: 39, id: 7, is_app: false }) };
                    let (x, y) = (x - dx, y - dy);
                    let on = SHEET.iter().find(|(_, f)| f.0 <= x && x < f.0 + f.2 && f.1 <= y && y < f.1 + f.3);
                    // its background, not listed either
                    Some(obj(on.map_or(99, |(id, _)| if *id == 4 { 40 } else { *id })))
                },
            )
            .await;
        (tunnel, shown, srv, peer)
    }

    #[tokio::test]
    async fn a_sheet_s_place_is_measured_kept_and_measured_again() {
        let (mut t, shown, srv, _peer) = phone(Some((0.0, 59.0))).await;
        let asked = || std::mem::take(&mut shown.lock().unwrap().1);
        assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, Some((0.0, 59.0)));
        assert!(asked() > 3);
        assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, Some((0.0, 59.0)));
        assert_eq!(asked(), 3);
        shown.lock().unwrap().0 = Some((0.0, 300.0));
        assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, Some((0.0, 300.0)));
        // another app's: nothing is known of it
        asked();
        assert_eq!(t.ax_sheet_offset(11, &sheet(), SCREEN).await, Some((0.0, 300.0)));
        assert!(asked() > 3);
        srv.abort();
    }

    #[tokio::test]
    async fn one_that_can_t_be_measured_is_soon_left_alone() {
        let (mut t, shown, srv, _peer) = phone(None).await;
        for _ in 0..2 {
            assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, None);
            assert!(std::mem::take(&mut shown.lock().unwrap().1) > 0);
        }
        // too soon after the second failure
        shown.lock().unwrap().0 = Some((0.0, 59.0));
        assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, None);
        assert_eq!(shown.lock().unwrap().1, 0);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(t.ax_sheet_offset(10, &sheet(), SCREEN).await, Some((0.0, 59.0)));
        srv.abort();
    }

    /// Over Wi-Fi: there is time for slower hit tests, and running out of it doesn't cost the connection
    // the phone on a thread of its own: on this one, time couldn't run out while it takes its time
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_hit_tests_are_waited_for() {
        // 130 ms each there, and a first measurement takes 16 to 26
        assert!(SHEET_BUDGET > Duration::from_millis(130) * 30);
        let (mut t, shown, srv, _peer) = phone(Some((0.0, 59.0))).await;
        shown.lock().unwrap().2 = Duration::from_millis(40);
        let short = Duration::from_millis(60);
        assert_eq!(t.ax_sheet_offset_within(10, &sheet(), SCREEN, short).await, None);
        assert!(shown.lock().unwrap().1 > 0);
        // the same session answers: this phone has no other to open
        shown.lock().unwrap().2 = Duration::ZERO;
        assert_eq!(t.ax_sheet_offset_within(10, &sheet(), SCREEN, Duration::from_secs(60)).await, Some((0.0, 59.0)));
        srv.abort();
    }

    #[test]
    fn what_is_known_of_a_sheet_goes_with_its_app_and_screen() {
        let (t0, o) = (Instant::now(), Some((0.0, 59.0)));
        let mut s = Sheets::default();
        assert_eq!(s.known(20, 10, SCREEN, t0), Some(None));
        s.found(20, 10, SCREEN, o, t0);
        assert_eq!(s.known(20, 10, SCREEN, t0), Some(o));
        assert_eq!(s.known(20, 10, (932.0, 430.0), t0), Some(None));
        assert_eq!(s.known(20, 11, SCREEN, t0), Some(None));
        for _ in 0..10 {
            s.found(20, 10, SCREEN, None, t0);
        }
        assert_eq!(s.known(20, 10, SCREEN, t0 + Duration::from_secs(29)), None);
        assert_eq!(s.known(20, 10, SCREEN, t0 + Duration::from_secs(30)), Some(None));
        // one success and it is as before
        s.found(20, 10, SCREEN, o, t0);
        s.found(20, 10, SCREEN, None, t0);
        assert_eq!(s.known(20, 10, SCREEN, t0), Some(None));
        // another app's sheet: this one is forgotten
        s.found(21, 11, SCREEN, o, t0);
        assert_eq!(s.0.len(), 1);
    }
}
