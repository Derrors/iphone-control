//! Visual settle backed by the already-open HID 60 fps HEVC screen stream ([`ictl_device::ScreenFeed`]).
//!
//! When native control has an open HID session and `ffmpeg` is available on the host, the phone is
//! already pushing hardware-encoded HEVC frames over the tunnel. Decoding them directly to
//! `THUMB_W × THUMB_H` grayscale frames avoids transferring 2.5–5.3 MB lossless PNGs on every settle
//! poll, cutting settle latency on both USB and Wi-Fi. If the stream is unavailable, `ffmpeg` isn't
//! installed, or no decoded frame arrives within [`FIRST_FRAME_TIMEOUT`], callers fall back
//! transparently to the CoreDevice PNG polling loop.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ictl_device::ScreenFeed;
use ictl_video::process::{PipedFfmpeg, drain_stderr, format_errors_clipped};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, broadcast::error::RecvError, watch};

use crate::tools::{LOCAL_MOTION, VISUAL_STILL};
use ictl_imaging as imaging;

/// Minimum capture-time separation between two HEVC frames compared for stillness.
/// Slightly wider than the PNG loop's 150 ms sleep (whose actual capture gap includes ~250–300 ms
/// of CoreDevice PNG transfer) so brief pauses between match-3 cascades aren't mistaken for still.
pub(super) const FEED_STILL_WINDOW: Duration = Duration::from_millis(250);
/// Minimum spacing between thumbnails retained in [`FeedTracker`]'s sliding window (~8 entries max).
const TRACKER_SAMPLE_STEP: Duration = Duration::from_millis(30);
/// Slice of a frame wait after which `settle_from_feed` re-checks whether to stop (daemon stopping), so a silent
/// feed does not hold the settle for its whole budget.
const SHUTDOWN_SLICE: Duration = Duration::from_millis(50);
/// Minimum separation between two HEVC thumbnails checked by [`motion_from_feed`].
const MOTION_SAMPLE_GAP: Duration = Duration::from_millis(150);
/// Maximum time to wait for the first decoded thumbnail from `ffmpeg` before falling back to PNG polling.
/// Wide enough to survive iOS ignoring an early PLI/FIR right after a prior settle's keyframe (retried
/// via [`KEYFRAME_RETRY`]; `media.rs` paces requests to every 300 ms). Broken `ffmpeg` exits immediately
/// on EOF instead of waiting out this budget.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(750);
/// How long an idle `ffmpeg` decoder stays warm between consecutive settle/motion calls before exiting.
const IDLE_KEEPALIVE: Duration = Duration::from_secs(8);
/// Re-request a keyframe at this cadence while still waiting for an IDR (even if 60 fps delta frames
/// keep arriving) or if the feed goes silent on a static VFR screen.
const KEYFRAME_RETRY: Duration = Duration::from_millis(150);

const THUMB_BYTES: usize = (imaging::THUMB_W * imaging::THUMB_H) as usize;

/// Outcome of inspecting one decoded thumbnail in [`FeedTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Still gathering frames or picture is still moving.
    Moving,
    /// Two frames separated by at least [`FEED_STILL_WINDOW`] are below [`VISUAL_STILL`].
    Still { local_motion: bool },
}

/// Sliding-window motion tracker over timestamped `THUMB_W × THUMB_H` grayscale thumbnails.
/// Pure and deterministic so it can be thoroughly unit-tested without `ffmpeg` or a live phone.
pub(super) struct FeedTracker {
    window: Duration,
    step: Duration,
    history: VecDeque<(Instant, Vec<u8>)>,
}

impl FeedTracker {
    pub(super) fn new(window: Duration) -> Self {
        Self { window, step: TRACKER_SAMPLE_STEP, history: VecDeque::with_capacity(12) }
    }

    pub(super) fn reset(&mut self) {
        self.history.clear();
    }

    /// Consumes a decoded thumbnail captured at `at` and returns whether the screen has settled.
    pub(super) fn push(&mut self, at: Instant, thumb: &[u8]) -> Verdict {
        // Find the newest frame in history that is at least `self.window` older than `at`.
        let mut match_idx = None;
        for (i, (prev_at, _)) in self.history.iter().enumerate() {
            if at.saturating_duration_since(*prev_at) >= self.window {
                match_idx = Some(i);
            } else {
                break;
            }
        }
        if let Some(idx) = match_idx {
            // Drop any frames strictly older than `idx` — future frames are even newer.
            if idx > 0 {
                self.history.drain(..idx);
            }
            if let Some((_, prev_thumb)) = self.history.front() {
                let m = imaging::thumb_motion(prev_thumb, thumb);
                if m.mean < VISUAL_STILL {
                    let local_motion = m.max_tile >= LOCAL_MOTION && imaging::mostly_blank(thumb);
                    return Verdict::Still { local_motion };
                }
            }
        }
        let should_keep =
            self.history.back().is_none_or(|(last_at, _)| at.saturating_duration_since(*last_at) >= self.step);
        if should_keep {
            self.history.push_back((at, thumb.to_vec()));
        }
        Verdict::Moving
    }
}

/// Aborts the background HEVC writer task on drop (including cancellation or early return).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Resolves an executable `ffmpeg` path once per process from [`crate::protocol::ffmpeg_paths`].
fn cached_ffmpeg() -> Option<&'static Path> {
    static FFMPEG: OnceLock<Option<PathBuf>> = OnceLock::new();
    FFMPEG.get_or_init(|| find_ffmpeg(&crate::protocol::ffmpeg_paths())).as_deref()
}

fn find_ffmpeg(candidates: &[PathBuf]) -> Option<PathBuf> {
    for p in candidates {
        if p.components().count() > 1 {
            if is_executable(p) {
                return Some(p.clone());
            }
            continue;
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let mut full = dir.join(p);
                if full.extension().is_none() {
                    full.set_extension(std::env::consts::EXE_EXTENSION);
                }
                if is_executable(&full) {
                    return Some(full);
                }
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use ictl_fs::unixfs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (cfg!(windows) || m.permissions().mode() & 0o111 != 0))
}

#[derive(Clone)]
struct DecodedFrame {
    seq: u64,
    epoch: usize,
    lag_epoch: usize,
    at: Instant,
    thumb: Vec<u8>,
}

struct SharedControl {
    active: AtomicBool,
    epoch: AtomicUsize,
    written_epoch: AtomicUsize,
    lag_epoch: AtomicUsize,
    rx_frames: AtomicUsize,
    written_frames: AtomicUsize,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    wake: Notify,
}

/// Ensures the writer pauses immediately if a settle/motion future exits early or is cancelled.
struct DeactivateGuard(Arc<SharedControl>);

impl Drop for DeactivateGuard {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
        self.0.wake.notify_one();
    }
}

/// Warm `ffmpeg` HEVC -> grayscale thumbnail decoder reused across consecutive settle/motion calls.
///
/// While idle between calls the writer pauses (0% CPU); after [`IDLE_KEEPALIVE`] of inactivity the writer
/// exits, closing `ffmpeg`'s stdin so the process shuts down cleanly. Dropping `FeedDecoder` aborts all
/// tasks and kills `ffmpeg` via `kill_on_drop(true)`.
pub(crate) struct FeedDecoder {
    ctrl: Arc<SharedControl>,
    frames: watch::Receiver<Option<DecodedFrame>>,
    writer: AbortOnDrop,
    reader: AbortOnDrop,
    _stderr: AbortOnDrop,
}

impl FeedDecoder {
    fn is_alive(&self) -> bool {
        !self.writer.0.is_finished() && !self.reader.0.is_finished()
    }

    fn spawn(feed: ScreenFeed) -> Option<Self> {
        let ffmpeg = cached_ffmpeg()?;
        let mut rx = feed.subscribe()?;
        // Ask for an IDR before spawning ffmpeg so the phone encodes it in parallel with process startup.
        feed.request_keyframe();

        // Match `imaging::thumb_of`'s `FilterType::Nearest` (`flags=neighbor`) and normalize limited-range
        // YUV to full-range `0..255` (`out_range=pc`) so `VISUAL_STILL` and `LOCAL_MOTION` keep identical
        // sensitivity across the HEVC and PNG settle paths.
        let vf = format!("scale={}:{}:flags=neighbor:out_range=pc,format=gray", imaging::THUMB_W, imaging::THUMB_H);
        let args = decoder_args(&vf);
        let PipedFfmpeg { mut child, mut stdin, mut stdout, stderr } = PipedFfmpeg::spawn(ffmpeg, &args).ok()?;
        let ctrl = Arc::new(SharedControl {
            active: AtomicBool::new(false),
            epoch: AtomicUsize::new(0),
            written_epoch: AtomicUsize::new(0),
            lag_epoch: AtomicUsize::new(0),
            rx_frames: AtomicUsize::new(0),
            written_frames: AtomicUsize::new(0),
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(2))),
            wake: Notify::new(),
        });

        let stderr_tail = Arc::clone(&ctrl.stderr_tail);
        let _stderr = AbortOnDrop(tokio::spawn(drain_stderr(stderr, "feed_settle ffmpeg", stderr_tail, 2)));

        let writer_ctrl = Arc::clone(&ctrl);
        let writer = AbortOnDrop(tokio::spawn(async move {
            let mut need_key = true;
            // `spawn()` already requested an IDR for epoch 1; only drain/re-request on subsequent epochs so
            // epoch 1 keeps the in-flight IDR instead of hitting `media.rs`'s 300 ms PLI cooldown.
            let mut last_epoch = 1usize;
            let mut last_written = Instant::now();
            let mut retry = tokio::time::interval(KEYFRAME_RETRY);
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            retry.tick().await;
            loop {
                if !writer_ctrl.active.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = writer_ctrl.wake.notified() => continue,
                        _ = tokio::time::sleep(IDLE_KEEPALIVE) => {
                            if !writer_ctrl.active.load(Ordering::Acquire) {
                                break;
                            }
                            continue;
                        }
                    }
                }
                let cur_epoch = writer_ctrl.epoch.load(Ordering::Acquire);
                if cur_epoch != last_epoch {
                    last_epoch = cur_epoch;
                    need_key = true;
                    // Drop any stale HEVC frames buffered during idle before requesting a fresh IDR.
                    while matches!(rx.try_recv(), Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))) {
                    }
                    feed.request_keyframe();
                    last_written = Instant::now();
                    retry.reset();
                }
                tokio::select! {
                    _ = writer_ctrl.wake.notified() => continue,
                    r = rx.recv() => match r {
                        Ok(frame) => {
                            writer_ctrl.rx_frames.fetch_add(1, Ordering::Relaxed);
                            if need_key && !frame.key {
                                continue;
                            }
                            if need_key {
                                // Publish `written_epoch` BEFORE writing the IDR so the reader task cannot
                                // wake up from `stdout.read_exact` and stamp the first frame with the old epoch.
                                writer_ctrl.written_epoch.store(cur_epoch, Ordering::Release);
                                need_key = false;
                            }
                            last_written = Instant::now();
                            if ictl_video::hevc::write_frame(&mut stdin, &frame.data).await.is_err() {
                                break;
                            }
                            writer_ctrl.written_frames.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(RecvError::Lagged(_)) => {
                            need_key = true;
                            writer_ctrl.lag_epoch.fetch_add(1, Ordering::AcqRel);
                            feed.request_keyframe();
                        }
                        Err(RecvError::Closed) => break,
                    },
                    _ = retry.tick() => {
                        if need_key || last_written.elapsed() >= KEYFRAME_RETRY {
                            feed.request_keyframe();
                        }
                    }
                }
            }
        }));

        let (frames_tx, frames) = watch::channel(None);
        let reader_ctrl = Arc::clone(&ctrl);
        let reader = AbortOnDrop(tokio::spawn(async move {
            let mut buf = vec![0u8; THUMB_BYTES];
            let mut seq = 0u64;
            loop {
                if stdout.read_exact(&mut buf).await.is_err() {
                    break;
                }
                seq += 1;
                let frame = DecodedFrame {
                    seq,
                    epoch: reader_ctrl.written_epoch.load(Ordering::Acquire),
                    lag_epoch: reader_ctrl.lag_epoch.load(Ordering::Acquire),
                    at: Instant::now(),
                    thumb: buf.clone(),
                };
                if frames_tx.send(Some(frame)).is_err() {
                    break;
                }
            }
            // Reap ffmpeg immediately after stdout closes (e.g. IDLE_KEEPALIVE exits writer and drops stdin)
            // so the daemon never holds a `<defunct>` zombie while `FeedDecoder` sits idle.
            if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }));

        Some(Self { ctrl, frames, writer, reader, _stderr })
    }

    fn begin_use(&mut self) -> (usize, u64, usize, DeactivateGuard) {
        let my_epoch = self.ctrl.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let start_seq = self.frames.borrow_and_update().as_ref().map_or(0, |f| f.seq);
        let lag_epoch = self.ctrl.lag_epoch.load(Ordering::Acquire);
        self.ctrl.active.store(true, Ordering::Release);
        self.ctrl.wake.notify_one();
        (my_epoch, start_seq, lag_epoch, DeactivateGuard(Arc::clone(&self.ctrl)))
    }

    async fn next_frame(&mut self, epoch: usize, last_seq: &mut u64, until: Instant) -> NextFrame {
        loop {
            if let Some(frame) =
                self.frames.borrow_and_update().as_ref().filter(|f| f.seq > *last_seq && f.epoch == epoch).cloned()
            {
                *last_seq = frame.seq;
                return NextFrame::Frame(frame);
            }
            let Some(remaining) = until.checked_duration_since(Instant::now()) else {
                return NextFrame::Timeout;
            };
            match tokio::time::timeout(remaining, self.frames.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => return NextFrame::Ended,
                Err(_) => return NextFrame::Timeout,
            }
        }
    }
}

enum NextFrame {
    Frame(DecodedFrame),
    Timeout,
    Ended,
}

fn acquire_decoder(slot: &mut Option<FeedDecoder>, feed: ScreenFeed) -> Option<&mut FeedDecoder> {
    if slot.as_ref().is_some_and(|d| !d.is_alive()) {
        *slot = None;
    }
    if slot.is_none() {
        *slot = FeedDecoder::spawn(feed);
    }
    slot.as_mut()
}

/// Attempts to visually settle the screen using the live HEVC `feed`, reusing a warm [`FeedDecoder`] when available.
///
/// Returns `Some((message, final_thumb))` when the feed produced frames and either settled or reached `max`;
/// returns `None` when `ffmpeg` isn't available, the decoder ended before producing a frame, or no decoded frame
/// arrived within [`FIRST_FRAME_TIMEOUT`], so the caller can fall back to PNG polling.
pub(super) async fn settle_from_feed(
    slot: &mut Option<FeedDecoder>,
    feed: ScreenFeed,
    t0: Instant,
    max: Duration,
    may_continue: &mut dyn FnMut() -> bool,
) -> Option<(String, Vec<u8>)> {
    acquire_decoder(slot, feed)?;
    run_settle_on_slot(slot, t0, max, may_continue).await
}

/// `may_continue`: asked before each frame wait; when it says no the settle ends at once with the last thumbnail
/// decoded so far (`settle_cut_short` message), so a stopping daemon does not wait out `max`.
async fn run_settle_on_slot(
    slot: &mut Option<FeedDecoder>,
    t0: Instant,
    max: Duration,
    may_continue: &mut dyn FnMut() -> bool,
) -> Option<(String, Vec<u8>)> {
    let decoder = slot.as_mut()?;
    let (epoch, mut last_seq, mut last_lag, _guard) = decoder.begin_use();
    let deadline = t0 + max;
    let first_deadline = (Instant::now() + FIRST_FRAME_TIMEOUT).min(deadline);

    let mut tracker = FeedTracker::new(FEED_STILL_WINDOW);
    let mut decoded = 0usize;
    let mut last_thumb: Option<Vec<u8>> = None;
    let mut local_rechecked = false;
    let mut broken = false;

    let outcome = loop {
        if !may_continue() {
            break last_thumb.take().map(|thumb| (crate::tools::observe::settle_cut_short(), thumb));
        }
        let wait_until = if decoded > 0 { deadline } else { first_deadline };
        // sleep in short slices and re-check `may_continue` between them, so a stop does not wait for the next frame
        // (a static VFR screen can go silent for the whole budget)
        let frame = loop {
            let slice_end = wait_until.min(Instant::now() + SHUTDOWN_SLICE);
            let r = decoder.next_frame(epoch, &mut last_seq, slice_end).await;
            match r {
                NextFrame::Timeout if Instant::now() < wait_until => {
                    if !may_continue() {
                        break None;
                    }
                }
                other => break Some(other),
            }
        };
        let Some(frame) = frame else {
            break last_thumb.take().map(|thumb| (crate::tools::observe::settle_cut_short(), thumb));
        };
        match frame {
            NextFrame::Frame(frame) => {
                decoded += 1;
                if frame.lag_epoch != last_lag {
                    last_lag = frame.lag_epoch;
                    tracker.reset();
                }
                let verdict = tracker.push(frame.at, &frame.thumb);
                last_thumb = Some(frame.thumb);
                match verdict {
                    Verdict::Moving => {}
                    Verdict::Still { local_motion } => {
                        // A brief UI fade-in on a mostly blank screen (e.g. a tab-bar highlight finishing at ~0.3 s)
                        // can trip `local_motion` on the very first 250 ms window; confirm across one extra window
                        // when budget allows so real spinners are still flagged without false positives.
                        if local_motion
                            && !local_rechecked
                            && deadline.saturating_duration_since(Instant::now())
                                >= FEED_STILL_WINDOW + Duration::from_millis(100)
                        {
                            local_rechecked = true;
                            tracker.reset();
                            if let Some(t) = last_thumb.as_deref() {
                                let _ = tracker.push(frame.at, t);
                            }
                            continue;
                        }
                        let local = if local_motion {
                            ictl_l10n::tr!(
                                ";但有一小块还在动(可能是加载圈或小动画),内容可能还没加载完,要等结果用 iphone_wait_for 或稍后再截图",
                                "; but a small area is still moving (perhaps a spinner or a small animation), content may still be loading; to wait for a result use iphone_wait_for or take a screenshot later"
                            )
                        } else {
                            ""
                        };
                        tracing::debug!(
                            "visual settle via HEVC ScreenFeed: still in {:.2} s (local_motion={local_motion}, rx={}, written={}, decoded={decoded})",
                            t0.elapsed().as_secs_f64(),
                            decoder.ctrl.rx_frames.load(Ordering::Relaxed),
                            decoder.ctrl.written_frames.load(Ordering::Relaxed),
                        );
                        let msg = ictl_l10n::trf!(
                            "画面已静止({:.1} 秒){local}",
                            "Picture still ({:.1} s){local}",
                            t0.elapsed().as_secs_f64()
                        );
                        break Some((msg, last_thumb.take().expect("just set")));
                    }
                }
            }
            NextFrame::Ended => {
                broken = true;
                let err_tail = stderr_summary(&decoder.ctrl.stderr_tail);
                tracing::debug!(
                    "feed_settle fallback: ffmpeg stdout ended (rx={}, written={}, decoded={decoded}, stderr={err_tail:?})",
                    decoder.ctrl.rx_frames.load(Ordering::Relaxed),
                    decoder.ctrl.written_frames.load(Ordering::Relaxed),
                );
                break None;
            }
            NextFrame::Timeout => {
                if decoded == 0 {
                    broken = true;
                    let err_tail = stderr_summary(&decoder.ctrl.stderr_tail);
                    tracing::debug!(
                        "feed_settle fallback: timed out waiting for first decoded frame (rx={}, written={}, stderr={err_tail:?})",
                        decoder.ctrl.rx_frames.load(Ordering::Relaxed),
                        decoder.ctrl.written_frames.load(Ordering::Relaxed),
                    );
                    break None;
                }
                break last_thumb.take().map(|thumb| (still_moving_msg(max), thumb));
            }
        }
    };

    drop(_guard);
    if broken {
        *slot = None;
    }
    outcome
}

/// Checks whether a middle-empty screen still has localized motion (e.g. a custom loading spinner) using two HEVC
/// frames separated by at least [`MOTION_SAMPLE_GAP`], reusing the warm [`FeedDecoder`].
///
/// Returns `Some(true)` if moving on a mostly blank screen, `Some(false)` if still or busy, and `None` when the
/// feed/decoder is unavailable so the caller can fall back to CoreDevice PNG capture.
pub(super) async fn motion_from_feed(slot: &mut Option<FeedDecoder>, feed: ScreenFeed) -> Option<bool> {
    acquire_decoder(slot, feed)?;
    run_motion_on_slot(slot).await
}

async fn run_motion_on_slot(slot: &mut Option<FeedDecoder>) -> Option<bool> {
    let decoder = slot.as_mut()?;
    let (epoch, mut last_seq, mut last_lag, _guard) = decoder.begin_use();
    // Cap repeated lag-recovery extensions to one fixed wall-clock deadline so a persistently lagging feed cannot
    // extend the probe indefinitely while holding the device lock. Normal late first frames keep their full 500 ms
    // headroom below so static VFR screens still survive `media.rs`'s 300 ms PLI cooldown.
    let lag_give_up = Instant::now() + FIRST_FRAME_TIMEOUT + MOTION_SAMPLE_GAP;
    let first_deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut deadline = lag_give_up;
    let mut first: Option<(Instant, Vec<u8>)> = None;
    let mut broken = false;

    let result = loop {
        let wait_until = if first.is_some() { deadline } else { first_deadline };
        match decoder.next_frame(epoch, &mut last_seq, wait_until).await {
            NextFrame::Frame(frame) => {
                if frame.lag_epoch != last_lag {
                    if frame.at >= lag_give_up || Instant::now() >= lag_give_up {
                        break None;
                    }
                    last_lag = frame.lag_epoch;
                    deadline = deadline.max(frame.at + Duration::from_millis(500)).min(lag_give_up);
                    first = Some((frame.at, frame.thumb));
                    continue;
                }
                match &first {
                    None => {
                        // Allow at least 500 ms after the first decoded frame so static VFR screens survive
                        // `media.rs`'s 300 ms PLI cooldown without falling back to CoreDevice PNG captures.
                        deadline = deadline.max(frame.at + Duration::from_millis(500));
                        first = Some((frame.at, frame.thumb));
                    }
                    Some((t1, thumb1)) if frame.at.saturating_duration_since(*t1) >= MOTION_SAMPLE_GAP => {
                        let m = imaging::thumb_motion(thumb1, &frame.thumb);
                        let moving = (m.mean >= VISUAL_STILL || m.max_tile >= LOCAL_MOTION)
                            && imaging::mostly_blank(&frame.thumb);
                        break Some(moving);
                    }
                    Some(_) => {}
                }
            }
            NextFrame::Ended => {
                broken = true;
                break None;
            }
            NextFrame::Timeout => {
                if first.is_none() {
                    broken = true;
                }
                break None;
            }
        }
    };

    drop(_guard);
    if broken {
        *slot = None;
    }
    result
}

fn decoder_args(vf: &str) -> [&str; 27] {
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostats",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        // No `-fflags nobuffer`: with it, ffmpeg's HEVC input drops the initial parameter sets / IDR
        // and subsequent delta frames fail with missing RPS references.
        "-flags",
        "low_delay",
        // Skip HEVC in-loop deblocking and SAO filters: frames are downscaled ~28x to 48x104 grayscale
        // motion thumbnails where loop-filter CPU overhead yields negligible difference.
        "-skip_loop_filter",
        "all",
        "-threads",
        "1",
        "-f",
        "hevc",
        "-i",
        "pipe:0",
        "-vf",
        vf,
        "-f",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "-flush_packets",
        "1",
        "pipe:1",
    ]
}

fn stderr_summary(tail: &Mutex<VecDeque<String>>) -> String {
    format_errors_clipped(tail, 200)
}

fn still_moving_msg(max: Duration) -> String {
    ictl_l10n::trf!(
        "{:.1} 秒内画面一直在动,按最后的状态返回",
        "The picture kept moving for {:.1} s, returning the last state",
        max.as_secs_f64()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_args_skip_loop_filter_without_nobuffer() {
        let vf = format!("scale={}:{}:flags=neighbor:out_range=pc,format=gray", imaging::THUMB_W, imaging::THUMB_H);
        let args = decoder_args(&vf);
        let skip_idx = args.iter().position(|&a| a == "-skip_loop_filter").expect("skip_loop_filter present");
        assert_eq!(args[skip_idx + 1], "all");
        let input_idx = args.iter().position(|&a| a == "-i").expect("input flag present");
        assert!(skip_idx < input_idx, "-skip_loop_filter must precede -i pipe:0");
        assert!(!args.contains(&"nobuffer"), "must not pass -fflags nobuffer to HEVC input");
    }

    #[test]
    fn tracker_waits_for_full_window_and_detects_stillness_without_quantization_lag() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut tracker = FeedTracker::new(ms(250));
        let frame_a = vec![40u8; THUMB_BYTES];
        let frame_b = vec![180u8; THUMB_BYTES];

        // Moving animation for the first 300 ms
        assert_eq!(tracker.push(t0, &frame_a), Verdict::Moving);
        assert_eq!(tracker.push(t0 + ms(100), &frame_b), Verdict::Moving);
        assert_eq!(tracker.push(t0 + ms(250), &frame_b), Verdict::Moving, "diff vs frame_a at t0 is large");

        // Screen stays at frame_b from t=100ms onward; at t=350ms, newest anchor >= 250ms old is t=100ms (frame_b)
        assert_eq!(tracker.push(t0 + ms(300), &frame_b), Verdict::Moving, "200 ms since frame_b isn't enough");
        assert_eq!(
            tracker.push(t0 + ms(350), &frame_b),
            Verdict::Still { local_motion: false },
            "250 ms after frame_b settled, immediately still"
        );
    }

    #[test]
    fn tracker_flags_localized_spinner_on_blank_screen() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut tracker = FeedTracker::new(ms(250));
        let blank = vec![240u8; THUMB_BYTES];
        let mut with_spinner = blank.clone();
        for (x, y) in [(24, 50), (25, 50), (24, 51), (25, 51), (24, 52), (25, 52)] {
            with_spinner[y * imaging::THUMB_W as usize + x] = 40;
        }
        assert_eq!(tracker.push(t0, &blank), Verdict::Moving);
        assert_eq!(tracker.push(t0 + ms(250), &with_spinner), Verdict::Still { local_motion: true });

        // Resetting clears the pre-fade frame so a settled fade doesn't re-trigger `local_motion`,
        // while a persistent spinner still does if it changes again on the second window.
        tracker.reset();
        assert_eq!(tracker.push(t0 + ms(250), &with_spinner), Verdict::Moving);
        assert_eq!(tracker.push(t0 + ms(500), &with_spinner), Verdict::Still { local_motion: false });
    }

    fn test_decoder() -> (Option<FeedDecoder>, watch::Sender<Option<DecodedFrame>>, Arc<SharedControl>) {
        let ctrl = Arc::new(SharedControl {
            active: AtomicBool::new(false),
            epoch: AtomicUsize::new(0),
            written_epoch: AtomicUsize::new(0),
            lag_epoch: AtomicUsize::new(0),
            rx_frames: AtomicUsize::new(0),
            written_frames: AtomicUsize::new(0),
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(2))),
            wake: Notify::new(),
        });
        let (tx, frames) = watch::channel(None);
        let decoder = FeedDecoder {
            ctrl: Arc::clone(&ctrl),
            frames,
            writer: AbortOnDrop(tokio::spawn(std::future::pending::<()>())),
            reader: AbortOnDrop(tokio::spawn(std::future::pending::<()>())),
            _stderr: AbortOnDrop(tokio::spawn(std::future::pending::<()>())),
        };
        (Some(decoder), tx, ctrl)
    }

    async fn poll_once<F: std::future::Future>(fut: &mut std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx))).await
    }

    fn spinner_thumb(base: &[u8], x0: usize, y0: usize) -> Vec<u8> {
        let mut out = base.to_vec();
        for dy in 0..3 {
            for dx in 0..2 {
                out[(y0 + dy) * imaging::THUMB_W as usize + (x0 + dx)] = 40;
            }
        }
        out
    }

    /// #510: once asked to stop (daemon stopping) the HEVC feed settle ends within ~100 ms with the last frame
    /// decoded so far, instead of waiting out its `max` on a feed that has gone silent.
    #[tokio::test]
    async fn settle_on_slot_returns_within_100ms_once_may_continue_says_stop() {
        let (mut slot, tx, _ctrl) = test_decoder();
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let frame_a = vec![120u8; THUMB_BYTES];
        let stop = Arc::new(AtomicBool::new(false));
        let go_stop = Arc::clone(&stop);
        let asked = Instant::now();
        let mut go = || !go_stop.load(Ordering::SeqCst);
        let fut = run_settle_on_slot(&mut slot, t0, Duration::from_secs(3), &mut go);
        tokio::pin!(fut);
        // let it start (it records `start_seq` then), send one frame (epoch 1 is the first `begin_use`), then the feed
        // goes silent and shutdown arrives
        assert!(poll_once(&mut fut).await.is_pending());
        tx.send(Some(DecodedFrame { seq: 1, epoch: 1, lag_epoch: 0, at: t0, thumb: frame_a.clone() })).unwrap();
        tokio::select! {
            _ = &mut fut => panic!("must not settle before the stop"),
            () = tokio::time::sleep(ms(60)) => {}
        }
        stop.store(true, Ordering::SeqCst);
        let out =
            tokio::time::timeout(ms(100), &mut fut).await.expect("must stop within 100 ms").expect("frame decoded");
        assert!(asked.elapsed() < ms(500), "far below the 3 s max: {:?}", asked.elapsed());
        assert!(out.1 == frame_a, "returns the last thumbnail decoded");
        assert!(out.0.contains("not settled") || out.0.contains("还没稳定"), "{}", out.0);
    }

    #[tokio::test]
    async fn settle_on_slot_filters_stale_epochs_resets_on_lag_and_reuses_warm_slot_when_still() {
        let (mut slot, tx, ctrl) = test_decoder();
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let frame_a = vec![120u8; THUMB_BYTES];

        // Epoch 1: stale epoch 0 ignored, lag_epoch bump resets tracker so it waits another full window,
        // and once settled the warm slot is kept and `ctrl.active` is deactivated.
        {
            let mut yes = || true;
            let fut = ictl_l10n::scope(
                ictl_l10n::Lang::En,
                run_settle_on_slot(&mut slot, t0, Duration::from_secs(3), &mut yes),
            );
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            assert!(ctrl.active.load(Ordering::Acquire), "decoder must be active while settling");
            assert_eq!(ctrl.epoch.load(Ordering::Acquire), 1);

            tx.send(Some(DecodedFrame { seq: 1, epoch: 0, lag_epoch: 0, at: t0, thumb: frame_a.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "stale epoch frame must be ignored");

            tx.send(Some(DecodedFrame { seq: 2, epoch: 1, lag_epoch: 0, at: t0, thumb: frame_a.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "first frame only starts the window");

            // Jump 300 ms (> 250 ms) with a new lag_epoch: tracker must reset rather than settling immediately.
            tx.send(Some(DecodedFrame { seq: 3, epoch: 1, lag_epoch: 1, at: t0 + ms(300), thumb: frame_a.clone() }))
                .unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "lag_epoch bump must reset tracker history");

            tx.send(Some(DecodedFrame { seq: 4, epoch: 1, lag_epoch: 1, at: t0 + ms(550), thumb: frame_a.clone() }))
                .unwrap();
            let std::task::Poll::Ready(Some((msg, thumb))) = poll_once(&mut fut).await else {
                panic!("expected settle after 250 ms post-lag window");
            };
            assert!(msg.contains("Picture still"), "unexpected message: {msg}");
            assert!(!msg.contains("small area is still moving"), "must not flag spinner on still frame: {msg}");
            assert_eq!(thumb, frame_a);
        }
        assert!(!ctrl.active.load(Ordering::Acquire), "DeactivateGuard must pause writer on completion");
        assert!(slot.is_some(), "warm decoder slot must be retained after normal settle");

        // Epoch 2 reuses the same warm decoder, ignores leftover epoch 1 frames, and deactivates on cancellation.
        ctrl.lag_epoch.store(1, Ordering::Release);
        {
            let mut yes = || true;
            let fut = run_settle_on_slot(&mut slot, t0, Duration::from_secs(3), &mut yes);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            assert_eq!(ctrl.epoch.load(Ordering::Acquire), 2);
            assert!(ctrl.active.load(Ordering::Acquire));

            tx.send(Some(DecodedFrame { seq: 5, epoch: 1, lag_epoch: 1, at: t0 + ms(600), thumb: frame_a.clone() }))
                .unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "previous epoch frame must be ignored on reuse");
        }
        assert!(!ctrl.active.load(Ordering::Acquire), "dropping settle future mid-wait must deactivate writer");
        assert!(slot.is_some());
    }

    #[tokio::test]
    async fn settle_on_slot_rechecks_local_motion_once_clearing_fade_but_flagging_persistent_spinner() {
        let (mut slot, tx, _ctrl) = test_decoder();
        let ms = Duration::from_millis;
        let blank = vec![240u8; THUMB_BYTES];
        let spinner_a = spinner_thumb(&blank, 24, 50);
        let spinner_b = spinner_thumb(&blank, 26, 50);

        // Case 1: one-shot fade trips `local_motion` on the first 250 ms window, triggers one recheck window,
        // and clears the warning when the second 250 ms window is completely still.
        let t0 = Instant::now();
        {
            let mut yes = || true;
            let fut = ictl_l10n::scope(
                ictl_l10n::Lang::En,
                run_settle_on_slot(&mut slot, t0, Duration::from_secs(3), &mut yes),
            );
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());

            tx.send(Some(DecodedFrame { seq: 1, epoch: 1, lag_epoch: 0, at: t0, thumb: blank.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());

            tx.send(Some(DecodedFrame { seq: 2, epoch: 1, lag_epoch: 0, at: t0 + ms(250), thumb: spinner_a.clone() }))
                .unwrap();
            assert!(
                poll_once(&mut fut).await.is_pending(),
                "first local_motion with enough budget must recheck across one extra window"
            );

            tx.send(Some(DecodedFrame { seq: 3, epoch: 1, lag_epoch: 0, at: t0 + ms(500), thumb: spinner_a.clone() }))
                .unwrap();
            let std::task::Poll::Ready(Some((msg, thumb))) = poll_once(&mut fut).await else {
                panic!("settled fade should finish after one recheck window");
            };
            assert!(msg.contains("Picture still"), "unexpected msg: {msg}");
            assert!(!msg.contains("small area is still moving"), "rechecked fade must clear local_motion: {msg}");
            assert_eq!(thumb, spinner_a);
        }

        // Case 2: persistent spinner still changes during the recheck window -> flagged and does not loop again.
        let t1 = Instant::now();
        {
            let mut yes = || true;
            let fut = ictl_l10n::scope(
                ictl_l10n::Lang::En,
                run_settle_on_slot(&mut slot, t1, Duration::from_secs(3), &mut yes),
            );
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());

            tx.send(Some(DecodedFrame { seq: 4, epoch: 2, lag_epoch: 0, at: t1, thumb: blank.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());

            tx.send(Some(DecodedFrame { seq: 5, epoch: 2, lag_epoch: 0, at: t1 + ms(250), thumb: spinner_a.clone() }))
                .unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "initial local_motion triggers one recheck");

            tx.send(Some(DecodedFrame { seq: 6, epoch: 2, lag_epoch: 0, at: t1 + ms(500), thumb: spinner_b.clone() }))
                .unwrap();
            let std::task::Poll::Ready(Some((msg, thumb))) = poll_once(&mut fut).await else {
                panic!("persistent spinner must finish after the single recheck without looping again");
            };
            assert!(msg.contains("small area is still moving"), "persistent spinner must keep warning: {msg}");
            assert_eq!(thumb, spinner_b);
        }
    }

    #[tokio::test]
    async fn settle_on_slot_evicts_slot_on_ended_or_first_frame_timeout_but_keeps_on_moving_timeout() {
        // 1) Decoder channel ended -> returns None and clears the broken slot.
        let (mut slot, tx, ctrl) = test_decoder();
        {
            let mut yes = || true;
            let fut = run_settle_on_slot(&mut slot, Instant::now(), Duration::from_secs(3), &mut yes);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            drop(tx);
            assert_eq!(poll_once(&mut fut).await, std::task::Poll::Ready(None));
        }
        assert!(slot.is_none(), "Ended decoder must be evicted from slot");
        assert!(!ctrl.active.load(Ordering::Acquire));

        // 2) Timeout with zero decoded frames -> returns None and evicts broken slot.
        let (mut slot, _tx, ctrl) = test_decoder();
        let out = run_settle_on_slot(&mut slot, Instant::now(), Duration::from_millis(35), &mut || true).await;
        assert!(out.is_none(), "zero-frame timeout must fall back to PNG polling");
        assert!(slot.is_none(), "zero-frame timeout must evict decoder slot");
        assert!(!ctrl.active.load(Ordering::Acquire));

        // 3) Timeout after at least one decoded frame -> returns moving message + last thumb and KEEPS warm slot.
        let (mut slot, tx, ctrl) = test_decoder();
        let frame = vec![77u8; THUMB_BYTES];
        let t0 = Instant::now();
        let max = Duration::from_millis(40);
        let (msg, thumb) = {
            let mut yes = || true;
            let fut = ictl_l10n::scope(ictl_l10n::Lang::En, run_settle_on_slot(&mut slot, t0, max, &mut yes));
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 1, epoch: 1, lag_epoch: 0, at: t0, thumb: frame.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());
            fut.await.expect("moving timeout after decoded frame must return last thumb")
        };
        assert!(msg.contains("kept moving"), "unexpected moving timeout msg: {msg}");
        assert_eq!(thumb, frame);
        assert!(slot.is_some(), "healthy decoder that only hit max budget must stay warm in slot");
        assert!(!ctrl.active.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn motion_on_slot_detects_blank_motion_ignores_busy_screen_resets_on_lag_and_evicts_on_end() {
        let (mut slot, tx, ctrl) = test_decoder();
        let ms = Duration::from_millis;
        let blank = vec![240u8; THUMB_BYTES];
        let spinner_a = spinner_thumb(&blank, 24, 50);

        // 1) Localized motion on a mostly blank screen -> Some(true), warm slot kept.
        let t0 = Instant::now();
        {
            let fut = run_motion_on_slot(&mut slot);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 1, epoch: 1, lag_epoch: 0, at: t0, thumb: blank.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());
            // Below MOTION_SAMPLE_GAP (150 ms) is not compared yet.
            tx.send(Some(DecodedFrame { seq: 2, epoch: 1, lag_epoch: 0, at: t0 + ms(80), thumb: spinner_a.clone() }))
                .unwrap();
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 3, epoch: 1, lag_epoch: 0, at: t0 + ms(160), thumb: spinner_a.clone() }))
                .unwrap();
            assert_eq!(poll_once(&mut fut).await, std::task::Poll::Ready(Some(true)));
        }
        assert!(slot.is_some());
        assert!(!ctrl.active.load(Ordering::Acquire));

        // 2) Motion on a busy (non-blank) screen -> Some(false) because `mostly_blank` gates the check.
        let busy_a: Vec<u8> = (0..THUMB_BYTES).map(|i| ((i * 17) % 256) as u8).collect();
        let busy_b: Vec<u8> = (0..THUMB_BYTES).map(|i| ((i * 17 + 60) % 256) as u8).collect();
        assert!(!imaging::mostly_blank(&busy_b), "fixture must represent a non-blank screen");
        let t1 = Instant::now();
        {
            let fut = run_motion_on_slot(&mut slot);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 4, epoch: 2, lag_epoch: 0, at: t1, thumb: busy_a })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 5, epoch: 2, lag_epoch: 0, at: t1 + ms(160), thumb: busy_b })).unwrap();
            assert_eq!(poll_once(&mut fut).await, std::task::Poll::Ready(Some(false)));
        }
        assert!(slot.is_some());

        // 3) lag_epoch bump resets `first`, preventing comparison against the pre-lag frame.
        let t2 = Instant::now();
        {
            let fut = run_motion_on_slot(&mut slot);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 6, epoch: 3, lag_epoch: 0, at: t2, thumb: blank.clone() })).unwrap();
            assert!(poll_once(&mut fut).await.is_pending());
            tx.send(Some(DecodedFrame { seq: 7, epoch: 3, lag_epoch: 1, at: t2 + ms(200), thumb: spinner_a.clone() }))
                .unwrap();
            assert!(poll_once(&mut fut).await.is_pending(), "lag_epoch bump must reset baseline frame");
            tx.send(Some(DecodedFrame { seq: 8, epoch: 3, lag_epoch: 1, at: t2 + ms(360), thumb: spinner_a.clone() }))
                .unwrap();
            assert_eq!(
                poll_once(&mut fut).await,
                std::task::Poll::Ready(Some(false)),
                "identical post-lag frames must report still"
            );
        }
        assert!(slot.is_some());

        // 4) Decoder ended -> returns None and evicts the slot.
        ctrl.lag_epoch.store(1, Ordering::Release);
        {
            let fut = run_motion_on_slot(&mut slot);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            drop(tx);
            assert_eq!(poll_once(&mut fut).await, std::task::Poll::Ready(None));
        }
        assert!(slot.is_none());
        assert!(!ctrl.active.load(Ordering::Acquire));
    }

    /// A feed that keeps falling behind recovers on a new keyframe every few hundred ms with a new `lag_epoch`: each
    /// one resets the baseline and must not push the probe out past its fixed deadline while it holds the lock
    #[tokio::test]
    async fn motion_on_slot_gives_up_at_its_deadline_under_repeated_lag() {
        let (mut slot, tx, ctrl) = test_decoder();
        let ms = Duration::from_millis;
        let blank = vec![240u8; THUMB_BYTES];
        let t0 = Instant::now();
        {
            let fut = run_motion_on_slot(&mut slot);
            tokio::pin!(fut);
            assert!(poll_once(&mut fut).await.is_pending());
            for (i, lag) in [1usize, 2, 3].into_iter().enumerate() {
                let at = t0 + ms(350) * (i as u32 + 1);
                tx.send(Some(DecodedFrame { seq: i as u64 + 1, epoch: 1, lag_epoch: lag, at, thumb: blank.clone() }))
                    .unwrap();
                if i < 2 {
                    assert!(poll_once(&mut fut).await.is_pending(), "lag {lag} is still inside the probe's budget");
                }
            }
            assert_eq!(
                poll_once(&mut fut).await,
                std::task::Poll::Ready(None),
                "a third lag past the probe's fixed deadline must end it with no result"
            );
        }
        assert!(slot.is_some(), "the lagging decoder is healthy and stays warm for the fallback");
        assert!(!ctrl.active.load(Ordering::Acquire));
    }

    /// A normal first frame arriving late (near `FIRST_FRAME_TIMEOUT`) must still get its full 500 ms headroom for
    /// the second frame rather than being truncated to `FIRST_FRAME_TIMEOUT + MOTION_SAMPLE_GAP` (900 ms).
    #[tokio::test]
    async fn motion_on_slot_preserves_500ms_headroom_after_late_first_frame() {
        let (mut slot, tx, ctrl) = test_decoder();
        let ms = Duration::from_millis;
        let blank = vec![240u8; THUMB_BYTES];
        let feeder = tokio::spawn(async move {
            // First normal frame arrives late at ~650 ms (inside 750 ms first_deadline): deadline extends to ~1150 ms.
            tokio::time::sleep(ms(650)).await;
            let _ = tx.send(Some(DecodedFrame {
                seq: 1,
                epoch: 1,
                lag_epoch: 0,
                at: Instant::now(),
                thumb: blank.clone(),
            }));
            // Second normal frame arrives at ~1000 ms (past 900 ms lag_give_up, inside ~1150 ms headroom).
            tokio::time::sleep(ms(350)).await;
            let _ = tx.send(Some(DecodedFrame { seq: 2, epoch: 1, lag_epoch: 0, at: Instant::now(), thumb: blank }));
        });
        let verdict = run_motion_on_slot(&mut slot).await;
        feeder.await.unwrap();
        assert_eq!(
            verdict,
            Some(false),
            "normal second frame past 900 ms must succeed within the 500 ms post-first-frame headroom"
        );
        assert!(slot.is_some());
        assert!(!ctrl.active.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[test]
    fn find_ffmpeg_skips_directories_and_non_executables_and_picks_first_executable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-ffmpeg");
        let as_dir = dir.path().join("as-dir");
        let no_exec = dir.path().join("no-exec");
        let first_exec = dir.path().join("first-exec");
        let second_exec = dir.path().join("second-exec");

        std::fs::create_dir(&as_dir).unwrap();
        std::fs::write(&no_exec, b"not executable").unwrap();
        std::fs::set_permissions(&no_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&first_exec, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&first_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&second_exec, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&second_exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(find_ffmpeg(&[missing.clone(), as_dir.clone(), no_exec.clone()]), None);
        assert_eq!(find_ffmpeg(&[missing, as_dir, no_exec, first_exec.clone(), second_exec]), Some(first_exec));
    }
}
