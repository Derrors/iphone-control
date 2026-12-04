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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ictl_device::ScreenFeed;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast::error::RecvError, mpsc};

use crate::imaging;
use crate::tools::{LOCAL_MOTION, VISUAL_STILL};

/// Minimum capture-time separation between two HEVC frames compared for stillness.
/// Slightly wider than the PNG loop's 150 ms sleep (whose actual capture gap includes ~250–300 ms
/// of CoreDevice PNG transfer) so brief pauses between match-3 cascades aren't mistaken for still.
pub(super) const FEED_STILL_WINDOW: Duration = Duration::from_millis(250);
/// Minimum spacing between thumbnails retained in [`FeedTracker`]'s sliding window (~8 entries max).
const TRACKER_SAMPLE_STEP: Duration = Duration::from_millis(30);
/// Maximum time to wait for the first decoded thumbnail from `ffmpeg` before falling back to PNG polling.
/// Wide enough to survive iOS ignoring an early PLI/FIR right after a prior settle's keyframe (retried
/// via [`KEYFRAME_RETRY`]; `media.rs` paces requests to every 300 ms). Broken `ffmpeg` exits immediately
/// on EOF instead of waiting out this budget.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(750);
/// Re-request a keyframe at this cadence while still waiting for an IDR (even if 60 fps delta frames
/// keep arriving) or if the feed goes silent on a static VFR screen.
const KEYFRAME_RETRY: Duration = Duration::from_millis(150);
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

/// Attempts to visually settle the screen using the live HEVC `feed`.
///
/// Returns `Some(message)` when the feed produced frames and either settled or reached `max`;
/// returns `None` when `ffmpeg` isn't available, the feed closed before decoding a frame, or no
/// decoded frame arrived within [`FIRST_FRAME_TIMEOUT`], so the caller can fall back to PNG polling.
pub(super) async fn settle_from_feed(feed: ScreenFeed, t0: Instant, max: Duration) -> Option<String> {
    let ffmpeg = cached_ffmpeg()?;
    let mut rx = feed.subscribe()?;
    // Ask for an IDR before spawning ffmpeg so the phone encodes it in parallel with process startup.
    feed.request_keyframe();
    let deadline = t0 + max;
    let first_deadline = (Instant::now() + FIRST_FRAME_TIMEOUT).min(deadline);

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
            // and subsequent delta frames fail with missing RPS references (see apps/iphone-control/src/video/ffmpeg.rs).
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
    let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(2)));
    let stderr_buf = Arc::clone(&stderr_tail);
    let _stderr_reader = AbortOnDrop(tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let clipped: String = trimmed.chars().take(200).collect();
            let mut q = stderr_buf.lock().unwrap_or_else(|p| p.into_inner());
            if q.len() >= 2 {
                q.pop_front();
            }
            q.push_back(clipped);
        }
    }));
    let (ts_tx, mut ts_rx) = mpsc::unbounded_channel::<Instant>();
    let rx_frames = Arc::new(AtomicUsize::new(0));
    let written_frames = Arc::new(AtomicUsize::new(0));

    let writer_feed = feed.clone();
    let w_rx = Arc::clone(&rx_frames);
    let w_written = Arc::clone(&written_frames);
    let _writer = AbortOnDrop(tokio::spawn(async move {
        let mut need_key = true;
        let mut last_written = Instant::now();
        let mut retry = tokio::time::interval(KEYFRAME_RETRY);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        retry.tick().await;
        loop {
            tokio::select! {
                r = rx.recv() => match r {
                    Ok(frame) => {
                        w_rx.fetch_add(1, Ordering::Relaxed);
                        if need_key && !frame.key {
                            continue;
                        }
                        need_key = false;
                        last_written = Instant::now();
                        if stdin.write_all(&frame.data).await.is_err()
                            || stdin.write_all(&HEVC_AUD).await.is_err()
                            || stdin.flush().await.is_err()
                        {
                            break;
                        }
                        w_written.fetch_add(1, Ordering::Relaxed);
                        if ts_tx.send(last_written).is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        need_key = true;
                        writer_feed.request_keyframe();
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = retry.tick() => {
                    // Retry while still waiting for an IDR even if 60 fps delta frames keep arriving,
                    // and also nudge static VFR pauses so ffmpeg flushes its last buffered frame.
                    if need_key || last_written.elapsed() >= KEYFRAME_RETRY {
                        writer_feed.request_keyframe();
                    }
                }
            }
        }
    }));

    let mut tracker = FeedTracker::new(FEED_STILL_WINDOW);
    let mut buf = vec![0u8; THUMB_BYTES];
    let mut decoded = 0usize;
    let mut local_rechecked = false;
    let outcome = loop {
        let now = Instant::now();
        let wait_until = if decoded > 0 { deadline } else { first_deadline };
        let Some(remaining) = wait_until.checked_duration_since(now) else {
            if decoded == 0 {
                tracing::debug!(
                    "feed_settle fallback: no decoded frame within first-frame timeout (rx={}, written={})",
                    rx_frames.load(Ordering::Relaxed),
                    written_frames.load(Ordering::Relaxed),
                );
            }
            break if decoded > 0 { Some(still_moving_msg(max)) } else { None };
        };
        match tokio::time::timeout(remaining, stdout.read_exact(&mut buf)).await {
            Ok(Ok(_)) => {
                decoded += 1;
                let frame_at = ts_rx.try_recv().unwrap_or_else(|_| Instant::now());
                match tracker.push(frame_at, &buf) {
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
                            let _ = tracker.push(frame_at, &buf);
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
                            rx_frames.load(Ordering::Relaxed),
                            written_frames.load(Ordering::Relaxed),
                        );
                        break Some(ictl_l10n::trf!(
                            "画面已静止({:.1} 秒){local}",
                            "Picture still ({:.1} s){local}",
                            t0.elapsed().as_secs_f64()
                        ));
                    }
                }
            }
            Ok(Err(e)) => {
                let err_tail = stderr_summary(&stderr_tail);
                tracing::debug!(
                    "feed_settle fallback: ffmpeg stdout ended (rx={}, written={}, decoded={decoded}, stderr={err_tail:?}): {e}",
                    rx_frames.load(Ordering::Relaxed),
                    written_frames.load(Ordering::Relaxed),
                );
                break None;
            }
            Err(_) => {
                if decoded == 0 {
                    let err_tail = stderr_summary(&stderr_tail);
                    tracing::debug!(
                        "feed_settle fallback: timed out waiting for first decoded frame (rx={}, written={}, stderr={err_tail:?})",
                        rx_frames.load(Ordering::Relaxed),
                        written_frames.load(Ordering::Relaxed),
                    );
                }
                break if decoded > 0 { Some(still_moving_msg(max)) } else { None };
            }
        }
    };

    drop(_writer);
    drop(_stderr_reader);
    let _ = child.kill().await;
    let _ = child.wait().await;
    outcome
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
