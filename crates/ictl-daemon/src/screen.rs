//! The phone's own screen video for the control page ([`crate::protocol::Request::ScreenStream`]).
//!
//! The CoreDevice screen media stream (iOS 27 and later) is the phone's hardware-encoded HEVC at about 60 frames a
//! second and its native size. The HID session already owns it (HID events need it); here it is handed on:
//! `ictl_device` turns the RTP into frames ([`ictl_device::ScreenFeed`]), this sends them to the viewer, which passes
//! them to the page. The host encodes nothing, and WDA doesn't have to capture its MJPEG picture (at 60 frames a
//! second that cost WDA over 100 % of a core, and iOS kills a process above 80 % over a minute).
//!
//! While a page watches, the HID session stays open (`Inner::screen_viewers`): the phone keeps its screen on and
//! shows "viewed remotely" meanwhile, as it does during HID use.
//!
//! A page in low-bandwidth mode ([`crate::protocol::LOW_BANDWIDTH`]) gets the video capped at
//! [`ictl_device::LOW_BANDWIDTH_BITRATE`] while it watches. There is one stream per phone and its cap is set when it
//! starts, so the HID session is closed and opened again when the cap has to change: when the first such page comes,
//! and when the last one goes while others still watch (they get the full rate back). Every page's picture stops for
//! about half a second then, and a touch under way ends ([`crate::tools::video_bitrate`]). The video is always portrait; the rotation of the
//! interface is sent alongside ([`ScreenMsg::Info`]) and the page turns the picture.
//!
//! When the HID session closes under a stream (a bitrate change; unlocking natively, which reads the lock screen with
//! it closed seven or eight times, because iOS hides the keypad from accessibility while the screen is streamed),
//! the connection stays and waits for the next media stream ([`Daemon::reopen_feed`]): the page sees the picture
//! pause instead of losing it and reconnecting each time.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ictl_device::Tunnel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast::error::RecvError;

use crate::core::{Daemon, close_hid, hid_supported};
use crate::protocol::{Response, SCREEN_KEYFRAME, ScreenMsg};
use crate::tools::video_bitrate;

/// Fastest rotation sampling interval (when active or after a rotation change) and idle cap (when unchanged and quiet).
/// Once for all the pages watching ([`RotationWatcher`]), not once per page.
const ROTATION_MIN: Duration = Duration::from_secs(1);
const ROTATION_MAX: Duration = Duration::from_secs(5);

/// Single-lock coordinator for the shared interface-rotation sampler.
///
/// Replaces `Daemon::{rotation, rotation_sampling, rotation_wake}`:
/// - Subscribing and starting the sampler happen under the same mutex as the zero-receiver stop check, eliminating
///   lock-free double-check races.
/// - Task exit, abort, or panic clears only its own `generation` via [`RunningGuard`], preventing permanent wedging
///   or clearing a newly started generation.
pub(crate) struct RotationWatcher {
    tx: tokio::sync::watch::Sender<Option<u32>>,
    wake: tokio::sync::Notify,
    state: Mutex<WatcherState>,
}

impl Default for RotationWatcher {
    fn default() -> Self {
        Self { tx: tokio::sync::watch::channel(None).0, wake: tokio::sync::Notify::new(), state: Mutex::default() }
    }
}

#[derive(Default)]
struct WatcherState {
    running: bool,
    generation: u64,
    task: Option<tokio::task::JoinHandle<()>>,
}

struct RunningGuard {
    watcher: Weak<RotationWatcher>,
    generation: u64,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.upgrade() {
            let mut st = watcher.lock();
            if st.generation == self.generation {
                st.running = false;
                st.task = None;
            }
        }
    }
}

impl Drop for RotationWatcher {
    fn drop(&mut self) {
        let task = self.lock().task.take();
        if let Some(h) = task {
            h.abort();
        }
    }
}

impl RotationWatcher {
    fn lock(&self) -> std::sync::MutexGuard<'_, WatcherState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Wakes an idle-backed-off sampler immediately so the next poll runs at `min` interval.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Subscribes a viewer page to rotation updates and starts the single sampler task if it is not already running.
    pub(crate) fn watch<F, Fut, A>(
        self: &Arc<Self>,
        min: Duration,
        step: Duration,
        max: Duration,
        poll: F,
        acting: A,
    ) -> tokio::sync::watch::Receiver<Option<u32>>
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = Option<u32>> + 'static,
        A: Fn(Duration) -> bool + 'static,
    {
        let mut st = self.lock();
        let mut rx = self.tx.subscribe();
        // The rotation already known goes out first when joining an active sampler.
        rx.mark_changed();
        if !st.running {
            st.running = true;
            st.generation += 1;
            let my_gen = st.generation;
            // What an earlier sampler saw may be out of date by now.
            self.tx.send_replace(None);
            let weak = Arc::downgrade(self);
            let handle = tokio::task::spawn_local(async move {
                let _guard = RunningGuard { watcher: weak.clone(), generation: my_gen };
                let mut interval = min;
                let mut last: Option<u32> = None;
                loop {
                    let Some(watcher) = weak.upgrade() else { return };
                    if watcher.stop_if_no_receivers(my_gen) {
                        return;
                    }
                    match poll().await {
                        Some(r) => {
                            let changed = last != Some(r);
                            last = Some(r);
                            watcher.tx.send_if_modified(|v| v.replace(r) != Some(r));
                            if changed || acting(max) {
                                interval = min;
                            } else {
                                interval = (interval + step).min(max);
                            }
                        }
                        None => {
                            // Lock was busy or switching: stay responsive.
                            interval = min;
                        }
                    }
                    tokio::select! {
                        () = tokio::time::sleep(interval) => {}
                        () = watcher.wake.notified() => {
                            interval = min;
                        }
                    }
                }
            });
            st.task = Some(handle);
        }
        rx
    }

    fn stop_if_no_receivers(&self, expected_gen: u64) -> bool {
        let mut st = self.lock();
        if self.tx.receiver_count() == 0 {
            if st.generation == expected_gen {
                st.running = false;
                st.task = None;
            }
            return true;
        }
        false
    }

    /// Explicitly stops the active sampler task (if any) and advances `generation` so the aborted task's
    /// `RunningGuard::drop` cannot clear a future generation.
    pub(crate) fn stop(&self) {
        let task = {
            let mut st = self.lock();
            st.generation += 1;
            st.running = false;
            st.task.take()
        };
        if let Some(h) = task {
            h.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.lock().running
    }
}

/// A media stream that closed under a page is waited for again after this long ([`Daemon::reopen_feed`])
const REOPEN_AFTER: Duration = Duration::from_millis(200);
/// … this many times in a row without a frame in between; then the page reconnects. Unlocking holds the device until
/// it is done, so a page waits for it once however often the session closes meanwhile
const REOPEN_TRIES: u32 = 10;

/// One watching page: counted while it lives, so the HID session isn't closed under it. The flag: in low-bandwidth
/// mode (`Inner::low_bandwidth_viewers`)
struct Viewer(Arc<Daemon>, bool);

impl Drop for Viewer {
    fn drop(&mut self) {
        let (d, low) = (self.0.clone(), self.1);
        // Managed under `bg` on the daemon's `LocalSet`: once shutdown cancels `bg`, new `Viewer::drop` tasks are
        // skipped cleanly (step ⑤ `drop_session` tears down HID directly), and any in-flight ones are aborted at
        // step ③ rather than outliving the `LocalSet`.
        self.0.bg.spawn_local_abort(async move {
            let mut g = d.inner.lock().await;
            g.session.screen_viewers = g.session.screen_viewers.saturating_sub(1);
            if low {
                g.session.low_bandwidth_viewers = g.session.low_bandwidth_viewers.saturating_sub(1);
                // the last page in low-bandwidth mode is gone: the others get the full rate (their connections wait
                // for the new stream, see the module docs)
                let full = video_bitrate(&g);
                if g.session.low_bandwidth_viewers == 0
                    && g.session.screen_viewers > 0
                    && g.session.tunnel.as_mut().and_then(Tunnel::open_hid).is_some_and(|h| h.max_bitrate() < full)
                {
                    close_hid(&mut g).await;
                    tracing::info!(
                        "{}",
                        ictl_l10n::log_tr!(
                            "控制台上没有弱网模式的页面了：屏幕媒体流按原码率重新开始",
                            "No control page is in low-bandwidth mode any more: the screen media stream starts again at the full bitrate"
                        )
                    );
                }
            }
            // the idle countdown starts now
            g.session.hid.used = Some(Instant::now());
        });
    }
}

#[cfg(test)]
pub(crate) fn drop_test_viewer(daemon: Arc<Daemon>, low_bandwidth: bool) {
    drop(Viewer(daemon, low_bandwidth));
}

/// Returns once the page's side of the connection closes. What it sends meanwhile (keyframe requests) is dropped: a
/// reopened stream asks for a keyframe anyway
async fn page_gone(reader: &mut tokio::io::BufReader<OwnedReadHalf>) {
    let mut b = [0u8; 64];
    while matches!(reader.read(&mut b).await, Ok(n) if n > 0) {}
}

impl Daemon {
    /// Serves one [`crate::protocol::Request::ScreenStream`] connection until either side closes it
    pub(crate) async fn screen_stream(
        self: &Arc<Self>,
        mut reader: tokio::io::BufReader<OwnedReadHalf>,
        mut w: OwnedWriteHalf,
        expect_udid: Option<String>,
        low_bandwidth: bool,
    ) {
        // held while the stream runs; a switch to another device ends it ([`crate::admission`])
        let opened = match self.gate.admit(None) {
            Ok(pass) => self.screen_feed(expect_udid.as_deref(), low_bandwidth, &pass).await.map(|f| (f, pass)),
            Err(e) => Err(crate::error::Error::from(e)),
        };
        let ((feed, viewer), pass) = match opened {
            Ok(f) => f,
            Err(e) => {
                let mut line = serde_json::to_string(&Response::error(e)).unwrap_or_default();
                line.push('\n');
                let _ = w.write_all(line.as_bytes()).await;
                return;
            }
        };
        let mut line = serde_json::to_string(&Response::text("streaming")).unwrap_or_default();
        line.push('\n');
        if w.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        let _viewer = viewer;
        let mut feed = feed;
        // stopped already (the HID session closed meanwhile): the viewer reconnects
        let Some(mut frames) = feed.subscribe() else { return };
        feed.request_keyframe();
        // media streams that closed one after the other without a frame in between
        let mut reopened = 0;
        // nothing decodes before a keyframe (and the config message it brings)
        let mut need_key = true;
        let mut codec: Option<String> = None;
        let mut rotation: Option<u32> = None;
        let mut rotations = self.watch_rotation();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut buf = [0u8; 64];
        let revoked = pass.revoked();
        tokio::pin!(revoked);
        loop {
            let out = tokio::select! {
                r = frames.recv() => match r {
                    Ok(f) => {
                        reopened = 0;
                        let (out, ask_keyframe) = encode_screen_frame(&f, &mut need_key, &mut codec);
                        if ask_keyframe {
                            feed.request_keyframe();
                        }
                        let Some(out) = out else {
                            continue;
                        };
                        out
                    }
                    // this connection fell more than the feed's buffer behind: go on from the next keyframe
                    Err(RecvError::Lagged(_)) => {
                        need_key = true;
                        feed.request_keyframe();
                        continue;
                    }
                    // the HID session (and its media stream) closed: wait for the next one on this connection. Not
                    // forever: a stream that closes again and again without a frame is given up (the viewer reconnects)
                    Err(RecvError::Closed) => {
                        reopened += 1;
                        if reopened > REOPEN_TRIES {
                            return;
                        }
                        let Some((f, sub)) = self
                            .reopen_feed(
                                &mut reader,
                                expect_udid.as_deref(),
                                low_bandwidth,
                                &pass,
                                revoked.as_mut(),
                            )
                            .await
                        else {
                            return;
                        };
                        (feed, frames) = (f, sub);
                        need_key = true;
                        feed.request_keyframe();
                        continue;
                    }
                },
                // switching devices: the page connects again, to the new one
                () = &mut revoked => return,
                r = reader.read(&mut buf) => match r {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if buf[..n].contains(&SCREEN_KEYFRAME) {
                            feed.request_keyframe();
                        }
                        continue;
                    }
                },
                _ = tick.tick() => {
                    // still waiting for a keyframe: ask again. One asked for right as the stream starts can be
                    // ignored by the phone, and the stream's own first keyframe may have passed before subscribing
                    if need_key {
                        feed.request_keyframe();
                    }
                    continue;
                }
                r = rotations.changed() => {
                    if r.is_err() {
                        return;
                    }
                    let Some(r) = *rotations.borrow_and_update() else { continue };
                    if rotation == Some(r) {
                        continue;
                    }
                    rotation = Some(r);
                    ScreenMsg::Info.frame(serde_json::json!({ "rotation": r }).to_string().as_bytes())
                }
            };
            // A page that stopped reading must release its device lease even with a full socket.
            tokio::select! {
                biased;
                () = &mut revoked => return,
                written = w.write_all(&out) => if written.is_err() { return },
            }
        }
    }

    /// Subscribes to shared interface rotation updates and ensures the single rotation sampler is running.
    fn watch_rotation(self: &Arc<Self>) -> tokio::sync::watch::Receiver<Option<u32>> {
        let d_poll = self.clone();
        let d_act = self.clone();
        self.rotation.watch(
            ROTATION_MIN,
            Duration::from_secs(1),
            ROTATION_MAX,
            move || {
                let d = d_poll.clone();
                async move { d.current_rotation().await }
            },
            move |within| d_act.acting_now(within),
        )
    }

    /// The fresh interface rotation, if this poll could measure it.
    async fn current_rotation(&self) -> Option<u32> {
        let mut g = self.inner.try_lock().ok()?;
        self.gate.check_open().ok()?;
        if g.waiting() {
            return None;
        }
        // The native stream can observe rotation between supervisor ticks. Publish the new view
        // and release any old contact before sending that rotation with the video.
        let (rotation, changed) = self.sample_display(&mut g, false).await;
        if changed {
            self.publish(&g);
        }
        rotation.map(|r| u32::from(r.degrees()))
    }

    /// The next media stream after the last one closed under a watching page (see the module docs): taken once the
    /// device is free (unlocking holds it until done), for the same device and rate. `None` when there is none to be
    /// had: the page went meanwhile, the pass was revoked, the device changed or went, or the HID session can't be opened.
    ///
    /// Only the wait races `revoked` and the page going away (`reader` at its end): a page that closes during an unlock
    /// doesn't get the stream opened again for nobody. Once the device lock is taken nothing is cancelled: opening the
    /// HID session must not stop halfway (a media stream started and never stopped, see `Tunnel::hid`)
    async fn reopen_feed<F: Future<Output = ()>>(
        self: &Arc<Self>,
        reader: &mut tokio::io::BufReader<OwnedReadHalf>,
        expect_udid: Option<&str>,
        low_bandwidth: bool,
        pass: &crate::admission::Pass,
        mut revoked: Pin<&mut F>,
    ) -> Option<(ictl_device::ScreenFeed, tokio::sync::broadcast::Receiver<ictl_device::ScreenFrame>)> {
        // whoever closed it may go on with the device for a moment (the next digit of the passcode)
        let mut g = tokio::select! {
            biased;
            () = revoked.as_mut() => return None,
            () = page_gone(reader) => return None,
            g = async {
                tokio::time::sleep(REOPEN_AFTER).await;
                self.inner.lock().await
            } => g,
        };
        if !pass.current() || pass.is_revoked() {
            return None;
        }
        let feed = self.open_feed(&mut g, expect_udid, low_bandwidth).await.ok()?;
        g.session.hid.used = Some(Instant::now());
        let frames = feed.subscribe()?;
        Some((feed, frames))
    }

    /// The screen feed of the controlled device, opening the HID session for it if needed (again, at the lower rate,
    /// for a page in low-bandwidth mode: see the module docs)
    async fn screen_feed(
        self: &Arc<Self>,
        expect_udid: Option<&str>,
        low_bandwidth: bool,
        pass: &crate::admission::Pass,
    ) -> crate::error::Result<(ictl_device::ScreenFeed, Viewer)> {
        let mut g = self.inner.lock().await;
        if !pass.current() {
            return Err(crate::admission::switching().into());
        }
        let g = &mut *g;
        let feed = self.open_feed(g, expect_udid, low_bandwidth).await?;
        g.session.screen_viewers += 1;
        if low_bandwidth {
            g.session.low_bandwidth_viewers += 1;
        }
        g.session.hid.used = Some(Instant::now());
        Ok((feed, Viewer(self.clone(), low_bandwidth)))
    }

    /// [`Self::screen_feed`] without counting the page
    async fn open_feed(
        &self,
        g: &mut crate::core::Inner,
        expect_udid: Option<&str>,
        low_bandwidth: bool,
    ) -> crate::error::Result<ictl_device::ScreenFeed> {
        self.gate.check_open()?;
        self.route_valid(g)?;
        if g.waiting() {
            return Err(ictl_l10n::tr!("正在切换连接", "Switching connections").into());
        }
        let udid = g
            .conn
            .device
            .as_ref()
            .map(|d| d.udid.clone())
            .ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        if expect_udid.is_some_and(|u| !u.eq_ignore_ascii_case(&udid)) {
            return Err(ictl_l10n::tr!("正在控制的设备变了", "The controlled device changed").into());
        }
        if !hid_supported(g.conn.info.as_ref()) {
            return Err(
                ictl_l10n::tr!("屏幕媒体流要 iOS 27 及以上", "The screen media stream needs iOS 27 or later").into()
            );
        }
        let rate = if low_bandwidth { ictl_device::LOW_BANDWIDTH_BITRATE } else { video_bitrate(g) };
        if g.session.tunnel.as_mut().and_then(Tunnel::open_hid).is_some_and(|h| h.max_bitrate() != rate) {
            close_hid(g).await;
            tracing::info!(
                "{}",
                if low_bandwidth {
                    ictl_l10n::log_tr!(
                        "控制台有页面开了弱网模式：屏幕媒体流降低码率重新开始",
                        "A control page is in low-bandwidth mode: the screen media stream starts again at a lower bitrate"
                    )
                } else {
                    ictl_l10n::log_tr!(
                        "控制台上没有弱网模式的页面了：屏幕媒体流按原码率重新开始",
                        "No control page is in low-bandwidth mode any more: the screen media stream starts again at the full bitrate"
                    )
                }
            );
        }
        Ok(self
            .hid_at(g, rate)
            .await?
            .screen_feed()
            .ok_or(ictl_l10n::tr!("屏幕媒体流已停止", "The screen media stream stopped"))?)
    }
}

/// Encodes one [`ictl_device::ScreenFrame`] for a streaming client, emitting a `Config` message whenever the codec
/// changes. Requires keyframes to carry full HEVC parameter sets (VPS, SPS, and PPS) and a valid SPS codec string;
/// otherwise keeps `need_key == true`, skips emitting the incomplete keyframe and subsequent deltas, and requests a
/// fresh keyframe (`returns (_, true)`) so new or resyncing decoders never fail on missing parameter sets.
fn encode_screen_frame(
    f: &ictl_device::ScreenFrame,
    need_key: &mut bool,
    codec: &mut Option<String>,
) -> (Option<Vec<u8>>, bool) {
    if *need_key && !f.key {
        return (None, false);
    }
    let mut out = Vec::new();
    if f.key {
        if ictl_device::hevc_has_parameter_sets(&f.data)
            && let Some(c) = ictl_device::hevc_codec(&f.data)
        {
            *need_key = false;
            if codec.as_deref() != Some(c.as_str()) {
                out.extend(ScreenMsg::Config.frame(serde_json::json!({ "codec": c }).to_string().as_bytes()));
                *codec = Some(c);
            }
        } else {
            // Keyframe lacked full VPS/SPS/PPS or valid SPS codec config: never emit an undecodable keyframe or pass
            // subsequent deltas through; keep waiting and request a fresh keyframe.
            *need_key = true;
            return (None, true);
        }
    }
    if codec.is_none() {
        return (None, false);
    }
    out.extend(if f.key { ScreenMsg::Key } else { ScreenMsg::Delta }.frame(&f.data));
    (Some(out), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::test_daemon;
    use ictl_device::{Rotation, ScreenSize};

    /// One sampler however many pages watch; it stops once none does, and the next page starts it again
    #[tokio::test]
    async fn one_rotation_sampler_while_pages_watch() {
        let (d, dir) = test_daemon("stream-rotation-sampler");
        tokio::task::LocalSet::new()
            .run_until(async {
                let pages: Vec<_> = (0..3).map(|_| d.watch_rotation()).collect();
                assert!(d.rotation.is_running());
                drop(pages);
                tokio::time::timeout(ROTATION_MIN * 3, async {
                    while d.rotation.is_running() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("stops with the last page");
                let _page = d.watch_rotation();
                assert!(d.rotation.is_running());
            })
            .await;
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    /// A panic in `poll` or an explicit `stop()` resets the watcher cleanly via RAII without wedging future viewers,
    /// and an aborted earlier generation's `RunningGuard` never wipes out a newly started generation.
    #[tokio::test]
    async fn rotation_watcher_recovers_after_sampler_panic_or_stop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                // (a) Panic inside `poll` resets `running = false` so the next subscriber restarts sampling.
                let watcher = Arc::new(RotationWatcher::default());
                let panicked = Arc::new(tokio::sync::Notify::new());
                let rx1 = {
                    let p = panicked.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(5),
                        Duration::from_millis(50),
                        move || {
                            let p = p.clone();
                            async move {
                                p.notify_one();
                                panic!("simulated rotation poll panic");
                            }
                        },
                        |_| false,
                    )
                };
                tokio::time::timeout(Duration::from_secs(1), panicked.notified()).await.expect("panic poll ran");
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                assert!(!watcher.is_running(), "RAII RunningGuard must clear running after poll panic");
                drop(rx1);

                let mut rx2 = watcher.watch(
                    Duration::from_millis(5),
                    Duration::from_millis(5),
                    Duration::from_millis(50),
                    || async { Some(90) },
                    |_| false,
                );
                let seen = tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        rx2.changed().await.unwrap();
                        if let Some(r) = *rx2.borrow() {
                            return r;
                        }
                    }
                })
                .await
                .expect("restarted sampler after panic must deliver rotation");
                assert_eq!(seen, 90);
                drop(rx2);
                watcher.stop();

                // (b) `stop()` + new `watch()` while the earlier generation is mid-poll (so `abort()` cannot drop the
                //     earlier generation synchronously before the new generation starts): when the earlier generation
                //     unwinds on its next poll, its `RunningGuard::drop` must not clear the new generation's `running`.
                let watcher = Arc::new(RotationWatcher::default());
                let old_dropped = Arc::new(tokio::sync::Notify::new());
                let rx_new_slot = Arc::new(Mutex::new(None));
                let new_polls = Arc::new(AtomicUsize::new(0));
                struct NotifyOnDrop(Arc<tokio::sync::Notify>);
                impl Drop for NotifyOnDrop {
                    fn drop(&mut self) {
                        self.0.notify_one();
                    }
                }
                let _rx_old = {
                    let w = watcher.clone();
                    let dropped = old_dropped.clone();
                    let slot = rx_new_slot.clone();
                    let c = new_polls.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(5),
                        Duration::from_millis(50),
                        move || {
                            let w = w.clone();
                            let dropped = dropped.clone();
                            let slot = slot.clone();
                            let c = c.clone();
                            async move {
                                let _on_drop = NotifyOnDrop(dropped);
                                w.stop();
                                let rx_new = w.watch(
                                    Duration::from_secs(5),
                                    Duration::from_secs(5),
                                    Duration::from_secs(5),
                                    move || {
                                        let c = c.clone();
                                        async move {
                                            c.fetch_add(1, Ordering::SeqCst);
                                            Some(180)
                                        }
                                    },
                                    |_| false,
                                );
                                *slot.lock().unwrap() = Some(rx_new);
                                // Reschedule this aborted task immediately so Tokio drops it (and its `RunningGuard`)
                                // deterministically while the new generation is active.
                                tokio::task::yield_now().await;
                                unreachable!("aborted old generation must unwind before resuming")
                            }
                        },
                        |_| false,
                    )
                };
                tokio::time::timeout(Duration::from_secs(1), old_dropped.notified())
                    .await
                    .expect("aborted old sampler must unwind");
                // One extra yield ensures `RunningGuard::drop` (outer frame of the aborted task) has completed.
                tokio::task::yield_now().await;
                assert!(
                    watcher.is_running(),
                    "aborted earlier generation's RunningGuard must not clear a newer generation"
                );
                // Joining as another subscriber must reuse the running generation instead of spawning a duplicate.
                let dup_polls = Arc::new(AtomicUsize::new(0));
                let _rx_join = {
                    let c = dup_polls.clone();
                    watcher.watch(
                        Duration::from_secs(5),
                        Duration::from_secs(5),
                        Duration::from_secs(5),
                        move || {
                            let c = c.clone();
                            async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                Some(270)
                            }
                        },
                        |_| false,
                    )
                };
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(dup_polls.load(Ordering::SeqCst), 0, "must not spawn duplicate sampler");
                drop(rx_new_slot);
            })
            .await;
    }

    /// Multiple concurrent subscribers share one sampler, `wake()` breaks idle backoff immediately, and dropping all
    /// subscribers stops the sampler cleanly so a subsequent subscriber can restart it.
    #[tokio::test]
    async fn rotation_watcher_deduplicates_subscribers_and_wakes_backed_off_sampler() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let watcher = Arc::new(RotationWatcher::default());
                let polls = Arc::new(AtomicUsize::new(0));
                let poll_done = Arc::new(tokio::sync::Notify::new());

                // Three subscribers join concurrently: only the first spawns a sampler (deduplicated under the mutex).
                let mut rx1 = {
                    let polls = polls.clone();
                    let done = poll_done.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_secs(2),
                        Duration::from_secs(5),
                        move || {
                            let polls = polls.clone();
                            let done = done.clone();
                            async move {
                                let n = polls.fetch_add(1, Ordering::SeqCst) + 1;
                                done.notify_one();
                                // Polls 1-2 return 0 (triggering idle backoff to >2s); poll 3 returns 90 so the
                                // post-wake change resets the interval to `min` (5ms) for fast shutdown below.
                                Some(if n >= 3 { 90 } else { 0 })
                            }
                        },
                        |_| false,
                    )
                };
                let dup_polls = Arc::new(AtomicUsize::new(0));
                let mut rx2 = {
                    let c = dup_polls.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_secs(2),
                        Duration::from_secs(5),
                        move || {
                            let c = c.clone();
                            async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                Some(0)
                            }
                        },
                        |_| false,
                    )
                };
                let mut rx3 = {
                    let c = dup_polls.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_secs(2),
                        Duration::from_secs(5),
                        move || {
                            let c = c.clone();
                            async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                Some(0)
                            }
                        },
                        |_| false,
                    )
                };

                // Wait for poll #1 (changed: None -> Some(0), interval=5ms) and poll #2 (unchanged -> backs off to 2.005s).
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #1");
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #2");
                assert_eq!(dup_polls.load(Ordering::SeqCst), 0, "subscribers 2 and 3 must share the single sampler");
                for rx in [&mut rx1, &mut rx2, &mut rx3] {
                    assert_eq!(*rx.borrow_and_update(), Some(0));
                }

                // Yield so the sampler enters `select!` sleeping for >2s, then wake() must trigger poll #3 promptly.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                let before_wake = polls.load(Ordering::SeqCst);
                let next_poll = poll_done.notified();
                tokio::pin!(next_poll);
                next_poll.as_mut().enable();
                watcher.wake();
                tokio::time::timeout(Duration::from_millis(300), next_poll)
                    .await
                    .expect("wake() must break idle backoff well before the 2s interval");
                assert!(polls.load(Ordering::SeqCst) > before_wake);
                for rx in [&mut rx1, &mut rx2, &mut rx3] {
                    tokio::time::timeout(Duration::from_millis(300), rx.changed()).await.unwrap().unwrap();
                    assert_eq!(*rx.borrow(), Some(90));
                }

                // Drop all subscribers: sampler stops cleanly after its 5ms post-change interval, and a new subscriber
                // restarts it.
                drop((rx1, rx2, rx3));
                tokio::time::timeout(Duration::from_secs(1), async {
                    while watcher.is_running() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("sampler stops once all subscribers drop");

                let rx_again = watcher.watch(
                    Duration::from_millis(5),
                    Duration::from_millis(5),
                    Duration::from_millis(50),
                    || async { Some(90) },
                    |_| false,
                );
                assert_eq!(
                    *rx_again.borrow(),
                    None,
                    "restarting a stopped sampler must clear any stale cached rotation"
                );
                assert!(watcher.is_running(), "subsequent subscriber restarts the sampler");
            })
            .await;
    }

    /// A subscriber joining an already-running sampler immediately observes `has_changed() == true` with the known
    /// rotation; `acting(max)` holds the interval at `min`; and `wake()` resets a backed-off interval back to `min`.
    #[tokio::test]
    async fn rotation_watcher_delivers_known_rotation_to_late_subscriber_and_tracks_backoff() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let watcher = Arc::new(RotationWatcher::default());
                let poll_done = Arc::new(tokio::sync::Notify::new());
                let acting = Arc::new(AtomicBool::new(true));

                let mut rx1 = {
                    let done = poll_done.clone();
                    let act = acting.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(120),
                        Duration::from_millis(500),
                        move || {
                            let done = done.clone();
                            async move {
                                done.notify_one();
                                Some(90)
                            }
                        },
                        move |_| act.load(Ordering::SeqCst),
                    )
                };

                // Poll #1 publishes Some(90).
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #1");
                assert_eq!(*rx1.borrow_and_update(), Some(90));

                // M3: a late-joining subscriber immediately sees the already-known rotation as changed.
                let dup_polls = Arc::new(AtomicUsize::new(0));
                let mut rx_late = {
                    let c = dup_polls.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(120),
                        Duration::from_millis(500),
                        move || {
                            let c = c.clone();
                            async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                Some(270)
                            }
                        },
                        |_| false,
                    )
                };
                assert!(
                    rx_late.has_changed().unwrap(),
                    "late subscriber must see already-known rotation as changed via mark_changed()"
                );
                assert_eq!(*rx_late.borrow_and_update(), Some(90));
                assert_eq!(dup_polls.load(Ordering::SeqCst), 0);

                // M4: while `acting` is true, unchanged poll #2 keeps interval at `min` (5ms), so poll #3 arrives
                // well within 60ms (vs 125ms if `acting` were ignored).
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #2");
                let p3 = poll_done.notified();
                tokio::pin!(p3);
                p3.as_mut().enable();
                tokio::time::timeout(Duration::from_millis(60), p3)
                    .await
                    .expect("acting(max) must keep unchanged polling at min interval");

                // M5: stop acting and let unchanged polls back off to 485ms (5 -> 125 -> 245 -> 365 -> 485).
                acting.store(false, Ordering::SeqCst);
                for step in 0..4 {
                    tokio::time::timeout(Duration::from_secs(1), poll_done.notified())
                        .await
                        .unwrap_or_else(|_| panic!("backoff poll #{step}"));
                }
                // Yield so the sampler enters `select!` sleeping for 485ms, then wake() triggers an immediate poll
                // AND resets `interval` to `min` (5ms), so the NEXT unchanged poll runs in 125ms (well under 300ms)
                // instead of staying capped at 500ms.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                let post_wake = poll_done.notified();
                tokio::pin!(post_wake);
                post_wake.as_mut().enable();
                watcher.wake();
                tokio::time::timeout(Duration::from_millis(150), post_wake)
                    .await
                    .expect("wake() must trigger immediate poll");

                let after_reset = poll_done.notified();
                tokio::pin!(after_reset);
                after_reset.as_mut().enable();
                tokio::time::timeout(Duration::from_millis(300), after_reset)
                    .await
                    .expect("wake() must reset backed-off interval back to min");

                drop((rx1, rx_late));
            })
            .await;
    }

    /// While the device is held (an unlock), a page that goes away ends the wait for the next media stream at once,
    /// without taking the lock: nothing is opened for it, and the holder isn't waited for
    #[tokio::test]
    async fn a_page_that_goes_away_stops_waiting_for_the_next_stream() {
        let (d, dir) = test_daemon("stream-reopen-gone");
        let pass = d.gate.admit(None).unwrap();
        let revoked = pass.revoked();
        tokio::pin!(revoked);
        let held = d.inner.lock().await;
        let (ours, page) = tokio::net::UnixStream::pair().unwrap();
        let (r, _w) = ours.into_split();
        let mut reader = tokio::io::BufReader::new(r);
        drop(page);
        let reopened = tokio::time::timeout(
            Duration::from_secs(2),
            d.reopen_feed(&mut reader, None, false, &pass, revoked.as_mut()),
        )
        .await;
        assert!(matches!(reopened, Ok(None)), "ended without the lock");
        drop(held);
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    /// Revoking the stream pass ends `reopen_feed` before taking `inner`, and also stops it after locking if the pass
    /// became revoked right as the lock was acquired.
    #[tokio::test]
    async fn revoking_the_pass_stops_reopen_feed_without_taking_the_lock() {
        let (d, dir) = test_daemon("stream-reopen-revoked");
        let pass = d.gate.admit(None).unwrap();
        let revoked = pass.revoked();
        tokio::pin!(revoked);
        let held = d.inner.lock().await;
        let (ours, _page) = tokio::net::UnixStream::pair().unwrap();
        let (r, _w) = ours.into_split();
        let mut reader = tokio::io::BufReader::new(r);
        d.gate.revoke_streams();
        let reopened = tokio::time::timeout(
            Duration::from_secs(2),
            d.reopen_feed(&mut reader, None, false, &pass, revoked.as_mut()),
        )
        .await;
        assert!(matches!(reopened, Ok(None)), "revoked stream exited before taking inner");
        assert!(pass.is_revoked());
        drop(held);
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    #[tokio::test]
    async fn native_video_does_not_announce_a_cached_rotation_after_wda_is_gone() {
        let (d, dir) = test_daemon("stream-stale-rotation");
        let mut g = d.inner.lock().await;
        let rotation = Rotation::UpsideDown;
        d.record_display_sample(
            &mut g,
            Some(ScreenSize { width: 393., height: 852. }),
            Some(rotation),
            false,
            crate::core::RotationSource::Wda,
        )
        .await;
        g.session.hid.touch_rotation = Some(rotation);
        drop(g);

        assert_eq!(d.current_rotation().await, None);
        let g = d.inner.lock().await;
        assert!(g.dev.display.is_none());
        assert!(g.session.hid.touch_rotation.is_none());
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    /// P2 regression: a keyframe that lacks full HEVC parameter sets (VPS, SPS, and PPS) must NOT clear `need_key`,
    /// emit `Config`/`Key`, or pass subsequent deltas through; it must keep requesting a fresh keyframe until a
    /// self-contained keyframe carrying VPS + SPS + PPS arrives.
    #[test]
    fn keyframe_without_codec_config_keeps_requesting_until_decodable_keyframe_arrives() {
        use std::sync::Arc;
        let mut need_key = true;
        let mut codec = None;
        let vps = [0u8, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, 0xFF];
        let sps = [
            0u8, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00,
            0x03, 0x00, 0x96, 0xA0, 0x02,
        ];
        let pps = [0u8, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72, 0xB4];
        let idr = [0u8, 0, 0, 1, 0x28, 0x01, 0xAF];

        // 1. Bare IDR without any parameter sets: skipped, need_key stays true, asks for a fresh keyframe.
        let bare_key = ictl_device::ScreenFrame { key: true, data: Arc::new(idr.to_vec()) };
        let (out, ask) = encode_screen_frame(&bare_key, &mut need_key, &mut codec);
        assert!(out.is_none(), "bare keyframe must not be emitted");
        assert!(ask, "must request a fresh keyframe when codec config is still unknown");
        assert!(need_key);
        assert!(codec.is_none());

        // 2. SPS + PPS + IDR missing VPS (even though `hevc_codec` can parse SPS): MUST still be rejected!
        let missing_vps = ictl_device::ScreenFrame { key: true, data: Arc::new([sps.as_slice(), &pps, &idr].concat()) };
        assert!(ictl_device::hevc_codec(&missing_vps.data).is_some(), "SPS alone still yields codec string");
        let (out, ask) = encode_screen_frame(&missing_vps, &mut need_key, &mut codec);
        assert!(out.is_none(), "keyframe missing VPS must not be emitted to new subscribers");
        assert!(ask, "missing VPS must keep requesting a fresh keyframe");
        assert!(need_key, "need_key must stay true until VPS + SPS + PPS are all present");
        assert!(codec.is_none(), "codec must not latch from a VPS-less keyframe");

        // 3. VPS + SPS + IDR missing PPS: MUST also be rejected.
        let missing_pps = ictl_device::ScreenFrame { key: true, data: Arc::new([vps.as_slice(), &sps, &idr].concat()) };
        let (out, ask) = encode_screen_frame(&missing_pps, &mut need_key, &mut codec);
        assert!(out.is_none(), "keyframe missing PPS must not be emitted");
        assert!(ask);
        assert!(need_key);
        assert!(codec.is_none());

        // 4. Subsequent delta while still waiting for a decodable keyframe: skipped.
        let delta = ictl_device::ScreenFrame { key: false, data: Arc::new(vec![0, 0, 0, 1, 0x02, 0x01, 0x90]) };
        let (out, ask) = encode_screen_frame(&delta, &mut need_key, &mut codec);
        assert!(out.is_none());
        assert!(!ask);
        assert!(need_key);

        // 5. Complete keyframe carrying VPS + SPS + PPS + IDR: emits Config + Key and clears need_key.
        let good_key =
            ictl_device::ScreenFrame { key: true, data: Arc::new([vps.as_slice(), &sps, &pps, &idr].concat()) };
        let (out, ask) = encode_screen_frame(&good_key, &mut need_key, &mut codec);
        assert!(out.is_some(), "decodable keyframe with VPS+SPS+PPS must emit Config + Key");
        assert!(!ask);
        assert!(!need_key, "need_key clears once full VPS+SPS+PPS keyframe arrives");
        assert_eq!(codec.as_deref(), Some("hvc1.1.6.L150.B0"));

        // 6. Delta after full keyframe is emitted normally.
        let (out, ask) = encode_screen_frame(&delta, &mut need_key, &mut codec);
        assert!(out.is_some());
        assert!(!ask);
    }
}
