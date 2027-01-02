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
//! about half a second then, and a touch under way ends ([`crate::tools::video_bitrate`]). The video
//! is the framebuffer, which doesn't turn with the interface (portrait; landscape on some iPads); the rotation of the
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
use ictl_protocol::ipc::{OwnedReadHalf, OwnedWriteHalf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
    /// The attachment [`RotationWatcher::tx`] holds the rotation of
    attachment: u64,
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

    /// Forgets a rotation sampled for another attachment, so a page watching the phone now selected is never told
    /// the previous phone's rotation; the sampler is woken to take one for the new attachment at once
    pub(crate) fn scope_to(&self, attachment: u64) {
        let mut st = self.lock();
        if st.attachment == attachment {
            return;
        }
        st.attachment = attachment;
        self.tx.send_replace(None);
        self.wake.notify_one();
    }
    /// Publishes a sample only if it still belongs to the attachment that started its poll.
    fn publish_for(&self, attachment: u64, rotation: u32) -> bool {
        let st = self.lock();
        if st.attachment != attachment {
            return false;
        }
        self.tx.send_if_modified(|value| value.replace(rotation) != Some(rotation));
        true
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
                    let sampled_attachment = watcher.lock().attachment;
                    match poll().await {
                        Some(r) => {
                            if !watcher.publish_for(sampled_attachment, r) {
                                last = None;
                                interval = min;
                            } else {
                                let changed = last != Some(r);
                                last = Some(r);
                                if changed || acting(max) {
                                    interval = min;
                                } else {
                                    interval = (interval + step).min(max);
                                }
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
/// Maximum time a blocked write on [`Daemon::screen_stream`] may make zero forward progress (peer reads 0 bytes with a
/// full socket buffer) before closing the stream and releasing its viewer count and admission pass. Slow links that
/// keep draining bytes reset the timer on every write step, and still screens with no outgoing frames never start it.
const SCREEN_STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Debounce before closing and renegotiating the HID media stream back to full bitrate after the last low-bandwidth
/// viewer exits while normal viewers remain (`A6-b`). Prevents a wasted bitrate churn when a low-bandwidth tab and a
/// normal tab are closed together within milliseconds.
const LOW_BANDWIDTH_UPGRADE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Returns whether the currently open HID media stream is a video stream capped below the current target [`video_bitrate`].
fn needs_full_bitrate_upgrade(d: &Daemon, g: &mut crate::core::Inner) -> bool {
    let full = video_bitrate(g);
    #[cfg(test)]
    if d.test_hid_bitrate_below_full.load(std::sync::atomic::Ordering::Acquire) {
        return true;
    }
    let _ = d;
    g.session.tunnel.as_mut().and_then(Tunnel::open_hid).is_some_and(|h| !h.is_audio_only() && h.max_bitrate() < full)
}

/// Closes the lower-bitrate HID session so remaining normal viewers reopen the screen media stream at full bitrate.
async fn upgrade_hid_to_full_bitrate(d: &Daemon, g: &mut crate::core::Inner) {
    close_hid(g).await;
    #[cfg(test)]
    {
        d.test_hid_bitrate_below_full.store(false, std::sync::atomic::Ordering::Release);
        d.test_low_bw_upgrade_closes.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    let _ = d;
    g.session.hid.used = Some(Instant::now());
    tracing::info!(
        "{}",
        ictl_l10n::log_tr!(
            "控制台上没有弱网模式的页面了：屏幕媒体流按原码率重新开始",
            "No control page is in low-bandwidth mode any more: the screen media stream starts again at the full bitrate"
        )
    );
}

/// Returns whether the currently open HID session carries a full video stream with no finger held down,
/// so it should be closed after the last viewer/recording exits under `IPHONE_CONTROL_MEDIA_MODE=audio_only`.
fn needs_audio_only_downgrade(d: &Daemon, g: &mut crate::core::Inner) -> bool {
    #[cfg(test)]
    if d.test_hid_contact_down.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    #[cfg(test)]
    if d.test_hid_full_media_open.load(std::sync::atomic::Ordering::Acquire) {
        return true;
    }
    let _ = d;
    if g.session.tunnel.as_ref().is_some_and(|t| !t.hid_contacts().is_empty()) {
        return false;
    }
    g.session.tunnel.as_mut().and_then(Tunnel::open_hid).is_some_and(|h| !h.is_audio_only())
}

/// Closes the full-video HID session after the last viewer/recording exits under `audio_only` mode so
/// iOS immediately stops its hardware HEVC encoder; the next touch action lazily reopens in `audio_only`.
async fn downgrade_hid_for_audio_only(d: &Daemon, g: &mut crate::core::Inner) {
    close_hid(g).await;
    #[cfg(test)]
    {
        d.test_hid_full_media_open.store(false, std::sync::atomic::Ordering::Release);
        d.test_media_downgrade_closes.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    let _ = d;
    tracing::info!(
        "{}",
        ictl_l10n::log_tr!(
            "观看/录屏已全部结束（audio_only 模式）：关闭视频媒体流以停止手机端编码，下次触摸再以仅音频保活按需开启",
            "All viewers/recordings closed (audio_only mode): closed the video media stream to stop encoding; the next touch will lazily reopen in audio-only mode"
        )
    );
}

/// One watching page: counted while it lives, so the HID session isn't closed under it. The flag: in low-bandwidth
/// mode (`Inner::low_bandwidth_viewers`)
struct Viewer(Arc<Daemon>, bool);

impl Drop for Viewer {
    fn drop(&mut self) {
        enum DropDebounce {
            None,
            UpgradeFullBitrate(u64),
            DowngradeAudioOnly(u64),
        }

        let (d, low) = (self.0.clone(), self.1);
        // Managed under `bg` on the daemon's `LocalSet`: once shutdown cancels `bg`, new `Viewer::drop` tasks are
        // skipped cleanly (step ⑤ `drop_session` tears down HID directly), and any in-flight ones (including pending
        // debounce sleeps) are aborted at step ③ rather than outliving the `LocalSet`.
        self.0.bg.spawn_local_abort(async move {
            let action = {
                let mut g = d.inner.lock().await;
                g.session.screen_viewers = g.session.screen_viewers.saturating_sub(1);
                if low {
                    g.session.low_bandwidth_viewers = g.session.low_bandwidth_viewers.saturating_sub(1);
                }
                // the idle countdown starts now
                g.session.hid.used = Some(Instant::now());
                if low && g.session.low_bandwidth_viewers == 0 && g.session.screen_viewers > 0 {
                    DropDebounce::UpgradeFullBitrate(
                        d.low_bw_upgrade_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1,
                    )
                } else if g.session.screen_viewers == 0 && d.cfg.media_mode == crate::config::MediaMode::AudioOnly {
                    DropDebounce::DowngradeAudioOnly(
                        d.media_downgrade_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1,
                    )
                } else {
                    DropDebounce::None
                }
            };
            match action {
                DropDebounce::None => {}
                DropDebounce::UpgradeFullBitrate(expected_gen) => {
                    // Debounce off-lock so sibling tabs closing together release `screen_viewers` before we renegotiate HID.
                    tokio::time::sleep(LOW_BANDWIDTH_UPGRADE_DEBOUNCE).await;
                    if d.low_bw_upgrade_gen.load(std::sync::atomic::Ordering::Acquire) != expected_gen {
                        return;
                    }
                    let mut g = d.inner.lock().await;
                    if g.session.low_bandwidth_viewers == 0
                        && g.session.screen_viewers > 0
                        && needs_full_bitrate_upgrade(&d, &mut g)
                    {
                        // the last page in low-bandwidth mode stayed gone: remaining normal viewers get the full rate back
                        upgrade_hid_to_full_bitrate(&d, &mut g).await;
                    }
                }
                DropDebounce::DowngradeAudioOnly(expected_gen) => {
                    // Debounce off-lock so a refreshing tab or quick reconnect doesn't churn HID unnecessarily.
                    tokio::time::sleep(LOW_BANDWIDTH_UPGRADE_DEBOUNCE).await;
                    if d.media_downgrade_gen.load(std::sync::atomic::Ordering::Acquire) != expected_gen {
                        return;
                    }
                    let mut g = d.inner.lock().await;
                    if d.media_downgrade_gen.load(std::sync::atomic::Ordering::Acquire) == expected_gen
                        && g.session.screen_viewers == 0
                        && d.cfg.media_mode == crate::config::MediaMode::AudioOnly
                        && needs_audio_only_downgrade(&d, &mut g)
                    {
                        downgrade_hid_for_audio_only(&d, &mut g).await;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) fn drop_test_viewer(daemon: Arc<Daemon>, low_bandwidth: bool) {
    drop(Viewer(daemon, low_bandwidth));
}

/// Returns once the page's side of the connection closes. What it sends meanwhile (keyframe requests) is dropped: a
/// reopened stream asks for a keyframe anyway
async fn page_gone<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut b = [0u8; 64];
    while matches!(reader.read(&mut b).await, Ok(n) if n > 0) {}
}

/// Writes all of `data` to `w`, requiring at least one byte of forward progress within `idle` per write step (and
/// flush) while racing `revoked` so device switches and daemon shutdown cancel blocked writes immediately.
async fn write_with_progress<W, F>(w: &mut W, mut data: &[u8], idle: Duration, mut revoked: Pin<&mut F>) -> bool
where
    W: AsyncWrite + Unpin,
    F: Future<Output = ()>,
{
    while !data.is_empty() {
        let step = tokio::select! {
            biased;
            () = revoked.as_mut() => return false,
            r = tokio::time::timeout(idle, w.write(data)) => r,
        };
        match step {
            Ok(Ok(n)) if n > 0 => data = &data[n..],
            Ok(Ok(_)) | Ok(Err(_)) => return false,
            Err(_) => {
                tracing::debug!("screen stream write timed out after {idle:?} with no progress");
                return false;
            }
        }
    }
    let flushed = tokio::select! {
        biased;
        () = revoked.as_mut() => return false,
        r = tokio::time::timeout(idle, w.flush()) => r,
    };
    match flushed {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            tracing::debug!("screen stream flush timed out after {idle:?} with no progress");
            false
        }
    }
}

trait FeedHandle<R: AsyncRead + Unpin> {
    fn request_keyframe(&self);
    async fn reopen<F: Future<Output = ()>>(
        &mut self,
        reader: &mut R,
        pass: &crate::admission::Pass,
        revoked: Pin<&mut F>,
    ) -> Option<tokio::sync::broadcast::Receiver<ictl_device::ScreenFrame>>;
}

struct DaemonFeed {
    daemon: Arc<Daemon>,
    feed: ictl_device::ScreenFeed,
    expect_udid: Option<String>,
    low_bandwidth: bool,
}

impl<R: AsyncRead + Unpin> FeedHandle<R> for DaemonFeed {
    fn request_keyframe(&self) {
        self.feed.request_keyframe();
    }

    async fn reopen<F: Future<Output = ()>>(
        &mut self,
        reader: &mut R,
        pass: &crate::admission::Pass,
        revoked: Pin<&mut F>,
    ) -> Option<tokio::sync::broadcast::Receiver<ictl_device::ScreenFrame>> {
        let (f, sub) =
            self.daemon.reopen_feed(reader, self.expect_udid.as_deref(), self.low_bandwidth, pass, revoked).await?;
        self.feed = f;
        Some(sub)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_screen_stream<R, W, S, Rot>(
    mut reader: R,
    mut w: W,
    mut source: S,
    frames: Option<tokio::sync::broadcast::Receiver<ictl_device::ScreenFrame>>,
    viewer: Viewer,
    pass: crate::admission::Pass,
    watch_rotation: Rot,
    write_timeout: Duration,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: FeedHandle<R>,
    Rot: FnOnce() -> tokio::sync::watch::Receiver<Option<u32>>,
{
    let _viewer = viewer;
    let revoked = pass.revoked();
    tokio::pin!(revoked);
    let mut line = serde_json::to_string(&Response::text("streaming")).unwrap_or_default();
    line.push('\n');
    if !write_with_progress(&mut w, line.as_bytes(), write_timeout, revoked.as_mut()).await {
        return;
    }
    // stopped already (the HID session closed meanwhile): close with clean EOF after the "streaming" handshake line
    // so `ictl_protocol::read_stream_reply` succeeds and the viewer treats it as an ended stream and reconnects.
    let Some(mut frames) = frames else {
        return;
    };
    source.request_keyframe();
    let mut rotations = watch_rotation();
    // media streams that closed one after the other without a frame in between
    let mut reopened = 0;
    // nothing decodes before a keyframe (and the config message it brings)
    let mut need_key = true;
    let mut codec: Option<String> = None;
    let mut rotation: Option<u32> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut buf = [0u8; 64];
    loop {
        let out = tokio::select! {
            r = frames.recv() => match r {
                Ok(f) => {
                    reopened = 0;
                    let (out, ask_keyframe) = encode_screen_frame(&f, &mut need_key, &mut codec);
                    if ask_keyframe {
                        source.request_keyframe();
                    }
                    let Some(out) = out else {
                        continue;
                    };
                    out
                }
                // this connection fell more than the feed's buffer behind: go on from the next keyframe
                Err(RecvError::Lagged(_)) => {
                    need_key = true;
                    source.request_keyframe();
                    continue;
                }
                // the HID session (and its media stream) closed: wait for the next one on this connection. Not
                // forever: a stream that closes again and again without a frame is given up (the viewer reconnects)
                Err(RecvError::Closed) => {
                    reopened += 1;
                    if reopened > REOPEN_TRIES {
                        return;
                    }
                    let Some(sub) = source.reopen(&mut reader, &pass, revoked.as_mut()).await else {
                        return;
                    };
                    frames = sub;
                    need_key = true;
                    source.request_keyframe();
                    continue;
                }
            },
            // switching devices: the page connects again, to the new one
            () = &mut revoked => return,
            r = reader.read(&mut buf) => match r {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if buf[..n].contains(&SCREEN_KEYFRAME) {
                        source.request_keyframe();
                    }
                    continue;
                }
            },
            _ = tick.tick() => {
                // still waiting for a keyframe: ask again. One asked for right as the stream starts can be
                // ignored by the phone, and the stream's own first keyframe may have passed before subscribing
                if need_key {
                    source.request_keyframe();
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
        // A page that stopped reading must release its device lease/viewer count even when the socket buffer stays full.
        if !write_with_progress(&mut w, &out, write_timeout, revoked.as_mut()).await {
            return;
        }
    }
}

impl Daemon {
    /// Serves one [`crate::protocol::Request::ScreenStream`] connection until either side closes it
    pub(crate) async fn screen_stream(
        self: &Arc<Self>,
        reader: tokio::io::BufReader<OwnedReadHalf>,
        w: OwnedWriteHalf,
        expect_udid: Option<String>,
        low_bandwidth: bool,
    ) {
        self.screen_stream_with_timeout(reader, w, expect_udid, low_bandwidth, SCREEN_STREAM_WRITE_TIMEOUT).await;
    }

    async fn screen_stream_with_timeout(
        self: &Arc<Self>,
        reader: tokio::io::BufReader<OwnedReadHalf>,
        mut w: OwnedWriteHalf,
        expect_udid: Option<String>,
        low_bandwidth: bool,
        write_timeout: Duration,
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
                let _ = tokio::time::timeout(write_timeout, w.write_all(line.as_bytes())).await;
                return;
            }
        };
        // Always pass `feed.subscribe()` into `run_screen_stream` so the `"streaming"` handshake line is written before
        // returning EOF when the feed already closed; closing with zero bytes would fail `read_stream_reply` JSON parsing.
        let frames = feed.subscribe();
        let source = DaemonFeed { daemon: self.clone(), feed, expect_udid, low_bandwidth };
        run_screen_stream(reader, w, source, frames, viewer, pass, || self.watch_rotation(), write_timeout).await;
    }

    /// Subscribes to shared interface rotation updates and ensures the single rotation sampler is running.
    fn watch_rotation(self: &Arc<Self>) -> tokio::sync::watch::Receiver<Option<u32>> {
        // a rotation sampled for the phone controlled before must not be handed to this one's page
        self.rotation.scope_to(self.gate.generation());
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
        let (_, rotation, changed) = self.sample_display_with(&mut g, false, true, true).await;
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
    async fn reopen_feed<R: AsyncRead + Unpin, F: Future<Output = ()>>(
        self: &Arc<Self>,
        reader: &mut R,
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
        // Cancel any in-flight `audio_only` downgrade debounce (prevents ABA if a viewer leaves and rejoins inside 250ms).
        self.media_downgrade_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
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
        let udid =
            g.conn.device().map(|d| d.udid.clone()).ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        if expect_udid.is_some_and(|u| !u.eq_ignore_ascii_case(&udid)) {
            return Err(ictl_l10n::tr!("正在控制的设备变了", "The controlled device changed").into());
        }
        if !hid_supported(g.conn.info.as_ref()) {
            return Err(
                ictl_l10n::tr!("屏幕媒体流要 iOS 27 及以上", "The screen media stream needs iOS 27 or later").into()
            );
        }
        let rate = if low_bandwidth { ictl_device::LOW_BANDWIDTH_BITRATE } else { video_bitrate(g) };
        let reopen_reason =
            g.session.tunnel.as_mut().and_then(Tunnel::open_hid).map(|h| (h.is_audio_only(), h.max_bitrate() != rate));
        if let Some((was_audio_only, rate_mismatch)) = reopen_reason
            && (was_audio_only || rate_mismatch)
        {
            close_hid(g).await;
            tracing::info!(
                "{}",
                if was_audio_only {
                    ictl_l10n::log_tr!(
                        "有观看/录屏接入：屏幕媒体流从仅音频保活（audio_only）升级为完整视频流",
                        "A viewer or recording attached: upgrading the screen media stream from audio_only keepalive to full video"
                    )
                } else if low_bandwidth {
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
        let d = test_daemon("stream-rotation-sampler");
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

    /// A page joining on the phone selected now, while the sampler was still backing off for the phone controlled
    /// before, must not be handed that phone's rotation: a new attachment has none until one is sampled for it
    #[tokio::test]
    async fn a_page_on_another_phone_does_not_inherit_the_old_rotation() {
        use std::sync::atomic::{AtomicU32, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let watcher = Arc::new(RotationWatcher::default());
                let poll_done = Arc::new(tokio::sync::Notify::new());
                let rotation = Arc::new(AtomicU32::new(90));
                let mut rx_a = {
                    let done = poll_done.clone();
                    let rot = rotation.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(500),
                        Duration::from_millis(500),
                        move || {
                            let done = done.clone();
                            let rot = rot.clone();
                            async move {
                                done.notify_one();
                                Some(rot.load(Ordering::SeqCst))
                            }
                        },
                        |_| false,
                    )
                };
                // Poll 1 publishes the landscape phone's 90; poll 2 backs the sampler off to 500 ms.
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #1");
                assert_eq!(*rx_a.borrow_and_update(), Some(90));
                tokio::time::timeout(Duration::from_secs(1), poll_done.notified()).await.expect("poll #2");
                // That phone's page goes; the other phone is now controlled, upright, and its page joins while the
                // sampler is still asleep on the old phone's backoff.
                drop(rx_a);
                rotation.store(0, Ordering::SeqCst);
                watcher.scope_to(1);
                let mut rx_b = {
                    let done = poll_done.clone();
                    let rot = rotation.clone();
                    watcher.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(500),
                        Duration::from_millis(500),
                        move || {
                            let done = done.clone();
                            let rot = rot.clone();
                            async move {
                                done.notify_one();
                                Some(rot.load(Ordering::SeqCst))
                            }
                        },
                        |_| false,
                    )
                };
                assert_eq!(
                    *rx_b.borrow_and_update(),
                    None,
                    "the new phone's page must not start from the previous phone's rotation"
                );
                tokio::time::timeout(Duration::from_millis(200), rx_b.changed())
                    .await
                    .expect("the new attachment must be sampled without waiting out the old backoff")
                    .unwrap();
                assert_eq!(*rx_b.borrow(), Some(0));
                drop(rx_b);
            })
            .await;
    }

    /// While the device is held (an unlock), a page that goes away ends the wait for the next media stream at once,
    /// without taking the lock: nothing is opened for it, and the holder isn't waited for
    #[tokio::test]
    async fn a_page_that_goes_away_stops_waiting_for_the_next_stream() {
        let d = test_daemon("stream-reopen-gone");
        let pass = d.gate.admit(None).unwrap();
        let revoked = pass.revoked();
        tokio::pin!(revoked);
        let held = d.inner.lock().await;
        let (ours, page) = ictl_protocol::ipc::Stream::pair().unwrap();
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
    }

    /// Revoking the stream pass ends `reopen_feed` before taking `inner`, and also stops it after locking if the pass
    /// became revoked right as the lock was acquired.
    #[tokio::test]
    async fn revoking_the_pass_stops_reopen_feed_without_taking_the_lock() {
        let d = test_daemon("stream-reopen-revoked");
        let pass = d.gate.admit(None).unwrap();
        let revoked = pass.revoked();
        tokio::pin!(revoked);
        let held = d.inner.lock().await;
        let (ours, _page) = ictl_protocol::ipc::Stream::pair().unwrap();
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
    }

    #[tokio::test]
    async fn native_video_does_not_announce_a_cached_rotation_after_wda_is_gone() {
        let d = test_daemon("stream-stale-rotation");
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

    struct DummyFeed;

    impl<R: AsyncRead + Unpin> FeedHandle<R> for DummyFeed {
        fn request_keyframe(&self) {}

        async fn reopen<F: Future<Output = ()>>(
            &mut self,
            _reader: &mut R,
            _pass: &crate::admission::Pass,
            _revoked: Pin<&mut F>,
        ) -> Option<tokio::sync::broadcast::Receiver<ictl_device::ScreenFrame>> {
            None
        }
    }

    fn decodable_keyframe(extra_bytes: usize) -> ictl_device::ScreenFrame {
        let vps = [0u8, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, 0xFF];
        let sps = [
            0u8, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00,
            0x03, 0x00, 0x96, 0xA0, 0x02,
        ];
        let pps = [0u8, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72, 0xB4];
        let idr = [0u8, 0, 0, 1, 0x28, 0x01, 0xAF];
        let mut data = Vec::with_capacity(vps.len() + sps.len() + pps.len() + idr.len() + extra_bytes);
        data.extend_from_slice(&vps);
        data.extend_from_slice(&sps);
        data.extend_from_slice(&pps);
        data.extend_from_slice(&idr);
        data.resize(data.len() + extra_bytes, 0xAA);
        ictl_device::ScreenFrame { key: true, data: Arc::new(data) }
    }

    #[tokio::test]
    async fn screen_stream_write_timeout_disconnects_stalled_peer_and_releases_viewer_and_pass() {
        assert_eq!(SCREEN_STREAM_WRITE_TIMEOUT, Duration::from_secs(30));

        tokio::task::LocalSet::new()
            .run_until(async {
                let d = test_daemon("screen-write-timeout");
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                    g.session.low_bandwidth_viewers = 1;
                }
                let pass = d.gate.admit(None).unwrap();
                let viewer = Viewer(d.clone(), true);
                let (frame_tx, frame_rx) = tokio::sync::broadcast::channel(8);
                let (_rot_tx, rot_rx) = tokio::sync::watch::channel(None);
                let (server_io, mut peer_io) = tokio::io::duplex(64);
                let (server_r, server_w) = tokio::io::split(server_io);

                let task = tokio::task::spawn_local(run_screen_stream(
                    server_r,
                    server_w,
                    DummyFeed,
                    Some(frame_rx),
                    viewer,
                    pass,
                    move || rot_rx,
                    Duration::from_millis(40),
                ));

                // Push a keyframe larger than the 64-byte duplex buffer while the peer never reads (socket kept open).
                frame_tx.send(decodable_keyframe(256)).unwrap();

                tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .expect("stalled screen_stream peer must be disconnected after write_timeout")
                    .unwrap();

                // Wait for the Viewer::drop task to run on the LocalSet and decrement both viewer counters.
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let (sv, lw) = {
                            let g = d.inner.lock().await;
                            (g.session.screen_viewers, g.session.low_bandwidth_viewers)
                        };
                        if sv == 0 && lw == 0 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("Viewer::drop must release screen_viewers and low_bandwidth_viewers");

                // Admission pass was released, so in_progress is 0 and drain returns immediately.
                assert_eq!(d.gate.in_progress(), 0, "admission pass must be released on write timeout");
                d.gate.drain(Duration::from_secs(1)).await.expect("pass released");

                // Peer drains buffered bytes and observes clean EOF from server closing its write half.
                let mut rest = Vec::new();
                tokio::time::timeout(Duration::from_secs(1), peer_io.read_to_end(&mut rest))
                    .await
                    .expect("peer must observe EOF after timeout disconnect")
                    .unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn screen_stream_slow_reader_making_progress_and_still_screen_are_not_disconnected() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d = test_daemon("screen-slow-progress");
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                let pass = d.gate.admit(None).unwrap();
                let viewer = Viewer(d.clone(), false);
                let (frame_tx, frame_rx) = tokio::sync::broadcast::channel(8);
                let (rot_tx, rot_rx) = tokio::sync::watch::channel(None);
                // 16-byte buffer forces dozens of partial writes across a ~400-byte keyframe.
                let (server_io, mut peer_io) = tokio::io::duplex(16);
                let (server_r, server_w) = tokio::io::split(server_io);

                let write_timeout = Duration::from_millis(80);
                let task = tokio::task::spawn_local(run_screen_stream(
                    server_r,
                    server_w,
                    DummyFeed,
                    Some(frame_rx),
                    viewer,
                    pass,
                    move || rot_rx,
                    write_timeout,
                ));

                // 1. Send a ~400-byte keyframe while the peer reads only 16 bytes every 15 ms (~400 ms total,
                //    well over write_timeout = 80 ms). Forward progress resets the idle timer on every write step.
                let kf = decodable_keyframe(360);
                let expected_key_len = kf.data.len();
                frame_tx.send(kf).unwrap();

                let mut buf = Vec::new();
                let mut chunk = [0u8; 16];
                // Read until newline ("streaming\n") + Config frame + Key frame are all received.
                let mut got_streaming = false;
                let mut got_config = false;
                let mut got_key_len = None;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                while got_key_len.is_none() {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let n = tokio::time::timeout_at(deadline, peer_io.read(&mut chunk))
                        .await
                        .expect("slow progress read timed out")
                        .unwrap();
                    assert!(n > 0, "stream disconnected prematurely during steady slow reads");
                    buf.extend_from_slice(&chunk[..n]);
                    if !got_streaming && let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        let line = std::str::from_utf8(&buf[..pos]).unwrap();
                        assert!(line.contains("streaming"), "unexpected header line: {line}");
                        buf.drain(..=pos);
                        got_streaming = true;
                    }
                    while got_streaming && buf.len() >= 5 {
                        let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                        if buf.len() < 5 + len {
                            break;
                        }
                        let kind = buf[0];
                        buf.drain(..5 + len);
                        if kind == ScreenMsg::Config as u8 {
                            got_config = true;
                        } else if kind == ScreenMsg::Key as u8 {
                            got_key_len = Some(len);
                        }
                    }
                }
                assert!(got_config, "expected Config before Key");
                assert_eq!(got_key_len, Some(expected_key_len));

                // 2. Still screen: wait > 2.5 * write_timeout with zero frames; stream must remain alive and deliver
                //    a subsequent rotation update and delta frame.
                tokio::time::sleep(Duration::from_millis(220)).await;
                assert!(!task.is_finished(), "still screen must not trigger write timeout");

                rot_tx.send(Some(90)).unwrap();
                let delta_bytes = vec![0u8, 0, 0, 1, 0x02, 0x01, 0x90];
                frame_tx.send(ictl_device::ScreenFrame { key: false, data: Arc::new(delta_bytes.clone()) }).unwrap();

                let mut got_info = false;
                let mut got_delta = false;
                let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
                while !(got_info && got_delta) {
                    let n = tokio::time::timeout_at(deadline2, peer_io.read(&mut chunk))
                        .await
                        .expect("post-idle read timed out")
                        .unwrap();
                    assert!(n > 0, "stream closed during still screen");
                    buf.extend_from_slice(&chunk[..n]);
                    while buf.len() >= 5 {
                        let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                        if buf.len() < 5 + len {
                            break;
                        }
                        let kind = buf[0];
                        let body: Vec<u8> = buf.drain(..5 + len).skip(5).collect();
                        if kind == ScreenMsg::Info as u8 {
                            assert!(std::str::from_utf8(&body).unwrap().contains("90"));
                            got_info = true;
                        } else if kind == ScreenMsg::Delta as u8 {
                            assert_eq!(body, delta_bytes);
                            got_delta = true;
                        }
                    }
                }

                drop(peer_io);
                tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn screen_stream_revoked_exits_blocked_write_immediately() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let d = test_daemon("screen-revoke-blocked");
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                let pass = d.gate.admit(None).unwrap();
                let viewer = Viewer(d.clone(), false);
                let (frame_tx, frame_rx) = tokio::sync::broadcast::channel(8);
                let (_rot_tx, rot_rx) = tokio::sync::watch::channel(None);
                let (server_io, _stalled_peer) = tokio::io::duplex(32);
                let (server_r, server_w) = tokio::io::split(server_io);

                let task = tokio::task::spawn_local(run_screen_stream(
                    server_r,
                    server_w,
                    DummyFeed,
                    Some(frame_rx),
                    viewer,
                    pass,
                    move || rot_rx,
                    Duration::from_secs(10),
                ));

                frame_tx.send(decodable_keyframe(256)).unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(!task.is_finished(), "stream should be blocked on write, not exited yet");

                d.gate.revoke_streams();
                tokio::time::timeout(Duration::from_millis(500), task)
                    .await
                    .expect("revoking streams must interrupt blocked write immediately without waiting for timeout")
                    .unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn screen_stream_closed_feed_writes_streaming_line_then_eof() {
        use tokio::io::AsyncBufReadExt;

        tokio::task::LocalSet::new()
            .run_until(async {
                let d = test_daemon("screen-closed-feed");
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                let pass = d.gate.admit(None).unwrap();
                let viewer = Viewer(d.clone(), false);
                let (server_io, peer_io) = tokio::io::duplex(256);
                let (server_r, server_w) = tokio::io::split(server_io);

                let task = tokio::task::spawn_local(run_screen_stream(
                    server_r,
                    server_w,
                    DummyFeed,
                    None,
                    viewer,
                    pass,
                    || -> tokio::sync::watch::Receiver<Option<u32>> {
                        panic!("must not start rotation watcher when feed is already closed")
                    },
                    Duration::from_secs(1),
                ));

                let mut peer = tokio::io::BufReader::new(peer_io);
                let mut first = String::new();
                let n = tokio::time::timeout(Duration::from_secs(1), peer.read_line(&mut first))
                    .await
                    .expect("handshake line timed out")
                    .unwrap();
                assert!(n > 0, "closed feed must still write the streaming handshake line before EOF");
                let reply: Response =
                    serde_json::from_str(&first).expect("handshake line must parse as a protocol Response");
                assert!(
                    matches!(reply, Response::Text { ref text, .. } if text == "streaming"),
                    "expected streaming text reply, got {reply:?}"
                );

                let mut rest = Vec::new();
                tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut rest))
                    .await
                    .expect("clean EOF timed out")
                    .unwrap();
                assert!(rest.is_empty(), "expected immediate EOF after streaming line, got {} bytes", rest.len());

                tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        if d.inner.lock().await.session.screen_viewers == 0 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("Viewer::drop must release screen_viewers");
                assert_eq!(d.gate.in_progress(), 0, "admission pass must be released");
            })
            .await;
    }

    /// A6-b: closing a low-bandwidth tab together with a normal tab within the debounce window must NOT trigger a
    /// spurious full-bitrate `close_hid` churn; a genuine low-bandwidth exit with normal viewers staying must upgrade
    /// once the debounce elapses; rejoining low-bandwidth viewers, superseding drops, non-low-bandwidth drops, and
    /// already-full-bitrate sessions must behave accurately.
    #[tokio::test(start_paused = true)]
    async fn simultaneous_low_bandwidth_and_normal_viewer_drop_does_not_close_hid() {
        use std::sync::atomic::Ordering;

        async fn pump() {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }

        tokio::task::LocalSet::new()
            .run_until(async {
                let d = test_daemon("screen-low-bw-debounce");

                // 1. Dual close (low-bandwidth + normal viewer drop within debounce window): zero close_hid calls.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 1;
                }
                d.test_hid_bitrate_below_full.store(true, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), true));
                pump().await;
                {
                    let g = d.inner.lock().await;
                    assert_eq!(g.session.screen_viewers, 1);
                    assert_eq!(g.session.low_bandwidth_viewers, 0);
                }
                assert_eq!(d.test_low_bw_upgrade_closes.load(Ordering::Acquire), 0, "must wait for debounce");

                tokio::time::advance(Duration::from_millis(50)).await;
                drop(Viewer(d.clone(), false));
                pump().await;
                assert_eq!(d.inner.lock().await.session.screen_viewers, 0);

                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    0,
                    "simultaneous low-bw + normal drop must not trigger close_hid"
                );
                assert!(d.test_hid_bitrate_below_full.load(Ordering::Acquire));

                // 2. Genuine low-bandwidth exit while a normal viewer stays: 0 before debounce, 1 after debounce.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 1;
                }
                d.test_hid_bitrate_below_full.store(true, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), true));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE - Duration::from_millis(20)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    0,
                    "upgrade must not fire before LOW_BANDWIDTH_UPGRADE_DEBOUNCE elapses"
                );
                tokio::time::advance(Duration::from_millis(40)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    1,
                    "remaining normal viewer must trigger full-bitrate upgrade after debounce"
                );
                assert!(!d.test_hid_bitrate_below_full.load(Ordering::Acquire));

                // 3. New low-bandwidth viewer joins before debounce expires: suppresses upgrade.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 1;
                }
                d.test_hid_bitrate_below_full.store(true, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), true));
                pump().await;
                tokio::time::advance(Duration::from_millis(100)).await;
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers += 1;
                    g.session.low_bandwidth_viewers += 1;
                }
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    0,
                    "a newly joined low-bandwidth viewer must cancel the pending upgrade"
                );

                // 4. Superseding low-bandwidth drop resets the debounce window via low_bw_upgrade_gen.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 1;
                }
                d.test_hid_bitrate_below_full.store(true, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), true)); // arms deadline at t+250ms
                pump().await;
                tokio::time::advance(Duration::from_millis(150)).await;
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers += 1;
                    g.session.low_bandwidth_viewers += 1;
                }
                drop(Viewer(d.clone(), true)); // supersedes generation; arms new deadline at t+400ms
                pump().await;

                // At t+260ms (past first deadline, before second deadline): first task must NOT upgrade early.
                tokio::time::advance(Duration::from_millis(110)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    0,
                    "superseded debounce timer must not trigger premature upgrade"
                );
                // At t+420ms (past second deadline): second task upgrades once.
                tokio::time::advance(Duration::from_millis(160)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    1,
                    "superseding debounce timer must complete upgrade after its own full window"
                );

                // 5. HID already closed / at full bitrate: zero close_hid calls.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 1;
                }
                d.test_hid_bitrate_below_full.store(false, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), true));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d.test_low_bw_upgrade_closes.load(Ordering::Acquire),
                    0,
                    "already-full-bitrate or closed HID must not be closed again"
                );

                // 6. Normal viewer drop (low == false) never schedules a low-bandwidth upgrade, nor does dropping one
                //    of two low-bandwidth viewers while another low-bandwidth viewer remains.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 2;
                    g.session.low_bandwidth_viewers = 0;
                }
                d.test_hid_bitrate_below_full.store(true, Ordering::Release);
                d.test_low_bw_upgrade_closes.store(0, Ordering::Release);
                drop(Viewer(d.clone(), false));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(d.test_low_bw_upgrade_closes.load(Ordering::Acquire), 0);

                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 3;
                    g.session.low_bandwidth_viewers = 2;
                }
                drop(Viewer(d.clone(), true));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(d.test_low_bw_upgrade_closes.load(Ordering::Acquire), 0);
            })
            .await;
    }

    /// 2C: `IPHONE_CONTROL_MEDIA_MODE=audio_only` desired-mode matrix + `Viewer::drop` 250 ms downgrade debounce
    /// (normal teardown, cancellation on quick reconnect / ABA, held finger protection, and `full` mode no-op).
    #[tokio::test(start_paused = true)]
    async fn audio_only_desired_mode_and_viewer_drop_debounce() {
        use std::sync::atomic::Ordering;

        async fn pump() {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }

        tokio::task::LocalSet::new()
            .run_until(async {
                let dir_full = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
                let d_full = Daemon::new(crate::Config::for_test(dir_full.path()));

                let dir_ao = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
                let mut cfg_ao = crate::Config::for_test(dir_ao.path());
                cfg_ao.media_mode = crate::config::MediaMode::AudioOnly;
                let d = Daemon::new(cfg_ao);

                // 0. Desired HID media mode matrix (`full` vs `audio_only` x `screen_viewers` x `low_bandwidth_viewers`).
                {
                    let g_full = d_full.inner.lock().await;
                    assert_eq!(
                        d_full.desired_hid_media_mode(&g_full),
                        ictl_device::MediaMode::Full { max_bitrate: ictl_device::FULL_BITRATE }
                    );
                }
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 0;
                    g.session.low_bandwidth_viewers = 0;
                    assert_eq!(d.desired_hid_media_mode(&g), ictl_device::MediaMode::AudioOnly);

                    g.session.screen_viewers = 1;
                    assert_eq!(
                        d.desired_hid_media_mode(&g),
                        ictl_device::MediaMode::Full { max_bitrate: ictl_device::FULL_BITRATE },
                        "active viewer/recording must keep HID in Full mode even under audio_only"
                    );

                    g.session.low_bandwidth_viewers = 1;
                    assert_eq!(
                        d.desired_hid_media_mode(&g),
                        ictl_device::MediaMode::Full { max_bitrate: ictl_device::LOW_BANDWIDTH_BITRATE }
                    );
                    g.session.screen_viewers = 0;
                    g.session.low_bandwidth_viewers = 0;
                }

                // 1. Normal downgrade: last viewer exits under `audio_only` -> 0 closes before 250 ms, 1 after 250 ms.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                d.test_hid_full_media_open.store(true, Ordering::Release);
                d.test_hid_contact_down.store(false, Ordering::Release);
                d.test_media_downgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), false));
                pump().await;
                assert_eq!(d.inner.lock().await.session.screen_viewers, 0);
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE - Duration::from_millis(20)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    0,
                    "downgrade must wait out the 250 ms debounce window"
                );
                tokio::time::advance(Duration::from_millis(40)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    1,
                    "last viewer exit in audio_only mode must close full-video HID after 250 ms"
                );
                assert!(!d.test_hid_full_media_open.load(Ordering::Acquire));

                // 2. Quick viewer reconnect inside 250 ms stays open -> cancels pending downgrade.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                d.test_hid_full_media_open.store(true, Ordering::Release);
                d.test_media_downgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), false)); // arms downgrade at t+250ms
                pump().await;
                tokio::time::advance(Duration::from_millis(100)).await;
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers += 1;
                    d.media_downgrade_gen.fetch_add(1, Ordering::AcqRel);
                }
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    0,
                    "new viewer joining within 250 ms must cancel downgrade"
                );
                assert!(d.test_hid_full_media_open.load(Ordering::Acquire));

                // 2b. True ABA generation guard (kills M21): Viewer A exits at t=0 (gen=g1 -> deadline t+250ms),
                //     Viewer B joins at t+100ms (gen=g2) and exits at t+150ms (gen=g3 -> deadline t+400ms).
                //     At t+270ms, `screen_viewers == 0` AND A's 250ms deadline has elapsed — ONLY `media_downgrade_gen`
                //     prevents A from prematurely tearing down HID before B's own 250ms window ends at t+400ms!
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                d.test_hid_full_media_open.store(true, Ordering::Release);
                d.test_media_downgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), false)); // Viewer A exits at t=0 -> arms g1 for t+250ms
                pump().await;
                tokio::time::advance(Duration::from_millis(100)).await;
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers += 1;
                    d.media_downgrade_gen.fetch_add(1, Ordering::AcqRel); // Viewer B joins -> g2
                }
                tokio::time::advance(Duration::from_millis(50)).await; // t+150ms
                drop(Viewer(d.clone(), false)); // Viewer B exits -> arms g3 for t+400ms
                pump().await;
                assert_eq!(d.inner.lock().await.session.screen_viewers, 0);

                // Advance to t+270ms (past A's t+250ms deadline, before B's t+400ms deadline) while screen_viewers == 0.
                tokio::time::advance(Duration::from_millis(120)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    0,
                    "stale generation from Viewer A must NOT close HID prematurely while screen_viewers == 0"
                );
                assert!(d.test_hid_full_media_open.load(Ordering::Acquire));

                // Advance to t+420ms (past B's t+400ms deadline) -> B's generation performs the single close.
                tokio::time::advance(Duration::from_millis(150)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    1,
                    "Viewer B's superseding generation must close HID once its own 250ms window expires"
                );
                assert!(!d.test_hid_full_media_open.load(Ordering::Acquire));

                // 3. Finger currently held down (`test_hid_contact_down`) must NOT be interrupted by downgrade.
                {
                    let mut g = d.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                d.test_hid_full_media_open.store(true, Ordering::Release);
                d.test_hid_contact_down.store(true, Ordering::Release);
                d.test_media_downgrade_closes.store(0, Ordering::Release);

                drop(Viewer(d.clone(), false));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d.test_media_downgrade_closes.load(Ordering::Acquire),
                    0,
                    "held HID contact must block audio_only downgrade teardown"
                );
                assert!(d.test_hid_full_media_open.load(Ordering::Acquire));
                d.test_hid_contact_down.store(false, Ordering::Release);

                // 4. `full` mode never schedules audio_only downgrade when last viewer exits.
                {
                    let mut g = d_full.inner.lock().await;
                    g.session.screen_viewers = 1;
                }
                d_full.test_hid_full_media_open.store(true, Ordering::Release);
                d_full.test_media_downgrade_closes.store(0, Ordering::Release);
                drop(Viewer(d_full.clone(), false));
                pump().await;
                tokio::time::advance(LOW_BANDWIDTH_UPGRADE_DEBOUNCE + Duration::from_millis(50)).await;
                pump().await;
                assert_eq!(
                    d_full.test_media_downgrade_closes.load(Ordering::Acquire),
                    0,
                    "full media_mode must keep existing idle timeout behavior"
                );
            })
            .await;
    }
}
