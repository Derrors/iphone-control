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
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ictl_device::ScreenFeed;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, broadcast::error::RecvError, watch};

use crate::imaging;
use crate::tools::{LOCAL_MOTION, VISUAL_STILL};

/// Minimum capture-time separation between two HEVC frames compared for stillness.
/// Slightly wider than the PNG loop's 150 ms sleep (whose actual capture gap includes ~250–300 ms
/// of CoreDevice PNG transfer) so brief pauses between match-3 cascades aren't mistaken for still.
pub(super) const FEED_STILL_WINDOW: Duration = Duration::from_millis(250);
/// Minimum spacing between thumbnails retained in [`FeedTracker`]'s sliding window (~8 entries max).
const TRACKER_SAMPLE_STEP: Duration = Duration::from_millis(30);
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
/// Cap on one stderr line kept for diagnostics (drain to EOF even on oversized/non-UTF-8 lines).
const STDERR_LINE_CAP: usize = 4096;
/// HEVC Access Unit Delimiter (NAL type 35, `pic_type = 2` for I/P/B) appended after each frame written
/// to `ffmpeg`'s raw HEVC stdin so the parser flushes the just-written access unit immediately even when
/// iOS stops sending subsequent P-frames on a completely static screen.
const HEVC_AUD: [u8; 7] = [0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50];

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

/// Resolves an executable `ffmpeg` path once per process from [`crate::config::ffmpeg_paths`].
fn cached_ffmpeg() -> Option<&'static Path> {
    static FFMPEG: OnceLock<Option<PathBuf>> = OnceLock::new();
    FFMPEG.get_or_init(|| find_ffmpeg(&crate::config::ffmpeg_paths())).as_deref()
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
                let full = dir.join(p);
                if is_executable(&full) {
                    return Some(full);
                }
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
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
    stderr_tail: Mutex<VecDeque<String>>,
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
        let mut child = tokio::process::Command::new(ffmpeg)
            .args([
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
                "-threads",
                "1",
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-vf",
                &vf,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "gray",
                "-flush_packets",
                "1",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;

        let mut stdin = child.stdin.take()?;
        let mut stdout = child.stdout.take()?;
        let stderr = child.stderr.take()?;
        let ctrl = Arc::new(SharedControl {
            active: AtomicBool::new(false),
            epoch: AtomicUsize::new(0),
            written_epoch: AtomicUsize::new(0),
            lag_epoch: AtomicUsize::new(0),
            rx_frames: AtomicUsize::new(0),
            written_frames: AtomicUsize::new(0),
            stderr_tail: Mutex::new(VecDeque::with_capacity(2)),
            wake: Notify::new(),
        });

        let stderr_ctrl = Arc::clone(&ctrl);
        let _stderr = AbortOnDrop(tokio::spawn(async move {
            drain_stderr(stderr, &stderr_ctrl.stderr_tail).await;
        }));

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
                            if stdin.write_all(&frame.data).await.is_err()
                                || stdin.write_all(&HEVC_AUD).await.is_err()
                                || stdin.flush().await.is_err()
                            {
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

/// Drains `stderr` as raw bytes to EOF so non-UTF-8 or oversized lines never stop draining or cause SIGPIPE.
async fn drain_stderr<R: AsyncRead + Unpin>(mut reader: R, tail: &Mutex<VecDeque<String>>) {
    let mut chunk = [0u8; 4096];
    let mut line = Vec::with_capacity(256);
    let mut skipping = false;
    let push_line = |buf: &mut Vec<u8>| {
        if buf.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(buf);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let clipped: String = trimmed.chars().take(200).collect();
            let mut q = tail.lock().unwrap_or_else(|p| p.into_inner());
            if q.len() >= 2 {
                q.pop_front();
            }
            q.push_back(clipped);
        }
        buf.clear();
    };
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        push_line(&mut line);
                        skipping = false;
                    } else if !skipping {
                        if line.len() < STDERR_LINE_CAP {
                            line.push(b);
                        } else {
                            skipping = true;
                        }
                    }
                }
            }
        }
    }
    push_line(&mut line);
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
) -> Option<(String, Vec<u8>)> {
    let decoder = acquire_decoder(slot, feed)?;
    let (epoch, mut last_seq, mut last_lag, _guard) = decoder.begin_use();
    let deadline = t0 + max;
    let first_deadline = (Instant::now() + FIRST_FRAME_TIMEOUT).min(deadline);

    let mut tracker = FeedTracker::new(FEED_STILL_WINDOW);
    let mut decoded = 0usize;
    let mut last_thumb: Option<Vec<u8>> = None;
    let mut local_rechecked = false;
    let mut broken = false;

    let outcome = loop {
        let wait_until = if decoded > 0 { deadline } else { first_deadline };
        match decoder.next_frame(epoch, &mut last_seq, wait_until).await {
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
    let decoder = acquire_decoder(slot, feed)?;
    let (epoch, mut last_seq, mut last_lag, _guard) = decoder.begin_use();
    let mut deadline = Instant::now() + FIRST_FRAME_TIMEOUT + MOTION_SAMPLE_GAP;
    let first_deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut first: Option<(Instant, Vec<u8>)> = None;
    let mut broken = false;

    let result = loop {
        let wait_until = if first.is_some() { deadline } else { first_deadline };
        match decoder.next_frame(epoch, &mut last_seq, wait_until).await {
            NextFrame::Frame(frame) => {
                if frame.lag_epoch != last_lag {
                    last_lag = frame.lag_epoch;
                    deadline = deadline.max(frame.at + Duration::from_millis(500));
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

fn stderr_summary(tail: &Mutex<VecDeque<String>>) -> String {
    let q = tail.lock().unwrap_or_else(|p| p.into_inner());
    q.iter().cloned().collect::<Vec<_>>().join("; ")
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
}
