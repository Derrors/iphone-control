//! The phone's own screen video (`GET /video?src=device`): the CoreDevice screen media stream (HEVC, iOS 27 and
//! later) as the daemon hands it on ([`ictl_protocol::Request::ScreenStream`]), passed to the page in the
//! same messages as the H.264 picture (see the module docs). Nothing is encoded here.
//!
//! Differences from the H.264 picture:
//! - the config message has `annexb: true` and no `description`: frames are Annex-B with their parameter sets in the
//!   keyframes, which is how WebCodecs takes HEVC without one;
//! - the picture is the phone's framebuffer (portrait; landscape on some iPads, such as the iPad mini 6) padded to
//!   multiples of 16 (1320×2868 arrives as 1328×2896): the page cuts the padding off and turns it by the `rotation`
//!   the daemon sends ([`ScreenMsg::Info`], type 3);
//! - falling behind can't be met by encoding fewer frames. Frames first wait while the page is behind (`Hold`: up to
//!   `HOLD`; over Wi-Fi a report is now and then a few hundred ms late though the link keeps up) and go together
//!   once it caught up; past that they are dropped until a keyframe, which is asked for (one is 15–50 KB and arrives
//!   about 20 ms later, with per-page exponential backoff from `ASK_MIN` up to `ASK_MAX` while lagging).
//!
//! Browsers that can't decode HEVC (most without hardware decoding: Firefox, Chrome on most Linux) get the H.264
//! picture or MJPEG instead; the page decides (`isConfigSupported`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use ictl_protocol::{SCREEN_KEYFRAME, ScreenMsg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::{AbortOnDrop, Acks, Flow, QUEUE, STREAM_IDLE, message, send_video};

/// Initial keyframe request interval while a lagging page drops frames
const ASK_MIN: Duration = Duration::from_millis(500);
/// Upper bound on per-page exponential backoff for repeated lag keyframe requests, protecting the phone's
/// shared HEVC encoder and healthy sibling tabs from 2 Hz IDR storms
const ASK_MAX: Duration = Duration::from_secs(4);
/// How long frames wait for a page that is behind before they are dropped until a keyframe
const HOLD: Duration = Duration::from_millis(400);
/// Maximum time allowed to flush a caught-up [`Hold`] batch through the `QUEUE`-bounded writer channel.
/// Matches [`HOLD`] so a healthy caught-up page drains all buffered frames (up to ~24 frames at 60 fps) smoothly
/// across `QUEUE = 8` without spurious drops, while a client that suddenly stalls mid-flush is bounded to [`HOLD`]
/// before dropping to a keyframe instead of hanging `serve` until `STREAM_IDLE`.
const FLUSH_TIMEOUT: Duration = HOLD;
/// … and how much of them
const HOLD_BYTES: usize = 1024 * 1024;
/// Largest message accepted from the daemon (a keyframe is well under 1 MB)
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// Per-page keyframe request pacer with exponential backoff (`500 ms -> 1 s -> 2 s -> 4 s`) during sustained lag.
/// Catching up via `/api/ack` bypasses escalated lag backoff down to [`ASK_MIN`], and delivering a keyframe resets
/// the backoff streak to zero.
#[derive(Default)]
struct KeyframePacer {
    last: Option<Instant>,
    streak: u32,
}

impl KeyframePacer {
    fn interval(&self) -> Duration {
        let shift = self.streak.saturating_sub(1).min(3);
        ASK_MIN.saturating_mul(1u32 << shift).min(ASK_MAX)
    }

    fn try_request(&mut self, now: Instant, caught_up: bool) -> bool {
        let wait = if caught_up { ASK_MIN } else { self.interval() };
        if self.last.is_some_and(|t| now.saturating_duration_since(t) < wait) {
            return false;
        }
        self.last = Some(now);
        self.streak = if caught_up { 1 } else { self.streak.saturating_add(1) };
        true
    }

    fn on_keyframe_delivered(&mut self) {
        self.streak = 0;
    }
}

/// Opens the daemon's screen stream for `udid`. `Err`: why there is none (an older iOS, no device, the phone
/// locked when the tunnel had to be opened…); the caller answers the page with that
pub async fn open(
    socket: &std::path::Path,
    udid: &str,
    low_bandwidth: bool,
) -> Result<(tokio::io::BufReader<ictl_protocol::ipc::OwnedReadHalf>, ictl_protocol::ipc::OwnedWriteHalf), String> {
    match ictl_protocol::open_screen_stream(socket, Some(udid), low_bandwidth).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    }
}

/// Passes the stream to `client` until either ends. The HTTP head is already sent
pub async fn serve(
    mut src: tokio::io::BufReader<ictl_protocol::ipc::OwnedReadHalf>,
    mut daemon_w: ictl_protocol::ipc::OwnedWriteHalf,
    acks: Arc<Acks>,
    client: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
) {
    let (ack_guard, mut acked) = acks.register();
    let mut flow = Flow::default();

    // messages from the daemon, read on their own so a slow page never stalls the daemon's side
    let (msg_tx, mut msgs) = mpsc::channel::<(u8, Vec<u8>)>(8);
    let reader = tokio::spawn(async move {
        loop {
            let mut head = [0u8; 5];
            if src.read_exact(&mut head).await.is_err() {
                return;
            }
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > MAX_MESSAGE {
                return;
            }
            let mut body = vec![0u8; len];
            if src.read_exact(&mut body).await.is_err() || msg_tx.send((head[0], body)).await.is_err() {
                return;
            }
        }
    });
    let _reader = AbortOnDrop(reader);

    let (out_tx, out_rx) = mpsc::channel(QUEUE);
    let _writer = AbortOnDrop(tokio::spawn(send_video(client, out_rx, STREAM_IDLE)));

    // dropping frames until a keyframe (the page fell behind, or its queue was full)
    let mut need_key = false;
    let mut pacer = KeyframePacer::default();
    let mut held = Hold::default();
    loop {
        let wait_until = held.deadline().map(tokio::time::Instant::from_std);
        tokio::select! {
            _ = out_tx.closed() => return,
            m = msgs.recv() => {
                let Some((kind, body)) = m else { return };
                let now = Instant::now();
                match ScreenMsg::from_byte(kind) {
                    Some(ScreenMsg::Config) => {
                        let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body) else { continue };
                        v["stream"] = ack_guard.id.clone().into();
                        v["annexb"] = true.into();
                        v["description"] = "".into();
                        v["encoder"] = "iPhone".into();
                        let m = message(0, v.to_string().as_bytes());
                        flow.sent(m.len(), now);
                        if out_tx.send(m).await.is_err() {
                            return;
                        }
                    }
                    Some(ScreenMsg::Info) => {
                        let m = message(3, &body);
                        flow.sent(m.len(), now);
                        if out_tx.send(m).await.is_err() {
                            return;
                        }
                    }
                    Some(k @ (ScreenMsg::Key | ScreenMsg::Delta)) => {
                        let key = k == ScreenMsg::Key;
                        // frames were dropped: only a keyframe continues the picture
                        if need_key && !key {
                            if pacer.try_request(now, false) && daemon_w.write_all(&[SCREEN_KEYFRAME]).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let m = message(if key { 1 } else { 2 }, &body);
                        // the page is behind (or frames already wait): this one waits too, a while
                        if flow.behind(now) || !held.is_empty() {
                            held.push(m, key, now);
                            if held.expired(now) {
                                held.clear();
                                need_key = true;
                                if pacer.try_request(now, false)
                                    && daemon_w.write_all(&[SCREEN_KEYFRAME]).await.is_err()
                                {
                                    return;
                                }
                            }
                            continue;
                        }
                        match send(&out_tx, &mut flow, m, now) {
                            Sent::Yes => {
                                if key {
                                    need_key = false;
                                    pacer.on_keyframe_delivered();
                                }
                            }
                            Sent::Full => need_key = true,
                            Sent::Closed => return,
                        }
                    }
                    None => {}
                }
            }
            r = acked.changed() => {
                if r.is_err() {
                    return;
                }
                let bytes = *acked.borrow_and_update();
                let now = Instant::now();
                flow.ack(bytes, now);
                // caught up while frames waited: they go now, in order
                if !held.is_empty() && !flow.behind(now) {
                    match flush_held(&out_tx, &mut flow, held.take(), FLUSH_TIMEOUT).await {
                        FlushOutcome::Flushed { delivered_key } => {
                            if delivered_key {
                                need_key = false;
                                pacer.on_keyframe_delivered();
                            }
                        }
                        FlushOutcome::TimedOut => need_key = true,
                        FlushOutcome::Closed => return,
                    }
                }
                // caught up after dropping frames: a keyframe now rather than waiting for escalated lag backoff
                let now = Instant::now();
                if need_key
                    && !flow.behind(now)
                    && pacer.try_request(now, true)
                    && daemon_w.write_all(&[SCREEN_KEYFRAME]).await.is_err()
                {
                    return;
                }
            }
            // frames waited as long as they may and the page is still behind: drop them, a keyframe instead
            () = async { tokio::time::sleep_until(wait_until.unwrap_or_else(tokio::time::Instant::now)).await }, if wait_until.is_some() => {
                held.clear();
                need_key = true;
                if pacer.try_request(Instant::now(), false) && daemon_w.write_all(&[SCREEN_KEYFRAME]).await.is_err() {
                    return;
                }
            }
        }
    }
}

enum Sent {
    Yes,
    Full,
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
enum FlushOutcome {
    Flushed { delivered_key: bool },
    TimedOut,
    Closed,
}

async fn flush_held(
    out: &mpsc::Sender<Vec<u8>>,
    flow: &mut Flow,
    frames: Vec<(Vec<u8>, bool)>,
    timeout: Duration,
) -> FlushOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut delivered_key = false;
    for (m, key) in frames {
        let len = m.len();
        match tokio::time::timeout_at(deadline, out.send(m)).await {
            Ok(Ok(())) => {
                flow.sent(len, Instant::now());
                if key {
                    delivered_key = true;
                }
            }
            Ok(Err(_)) => return FlushOutcome::Closed,
            Err(_) => return FlushOutcome::TimedOut,
        }
    }
    FlushOutcome::Flushed { delivered_key }
}

fn send(out: &mpsc::Sender<Vec<u8>>, flow: &mut Flow, m: Vec<u8>, now: Instant) -> Sent {
    let len = m.len();
    match out.try_send(m) {
        Ok(()) => {
            flow.sent(len, now);
            Sent::Yes
        }
        Err(mpsc::error::TrySendError::Full(_)) => Sent::Full,
        Err(mpsc::error::TrySendError::Closed(_)) => Sent::Closed,
    }
}

/// Frames waiting for a page that is a little behind ([`HOLD`]): a keyframe makes those before it needless
#[derive(Default)]
struct Hold {
    frames: Vec<(Vec<u8>, bool)>,
    bytes: usize,
    since: Option<Instant>,
}

impl Hold {
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn push(&mut self, m: Vec<u8>, key: bool, now: Instant) {
        if key {
            self.clear();
        }
        self.since.get_or_insert(now);
        self.bytes += m.len();
        self.frames.push((m, key));
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.since = None;
    }

    /// Waited too long, or too much waits
    fn expired(&self, now: Instant) -> bool {
        self.since.is_some_and(|t| now.saturating_duration_since(t) >= HOLD) || self.bytes > HOLD_BYTES
    }

    /// When the waiting frames are given up
    fn deadline(&self) -> Option<Instant> {
        self.since.map(|t| t + HOLD)
    }

    fn take(&mut self) -> Vec<(Vec<u8>, bool)> {
        let f = std::mem::take(&mut self.frames);
        self.clear();
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames wait up to [`HOLD`] (or [`HOLD_BYTES`]); a keyframe replaces whatever waited before it
    #[test]
    fn frames_wait_a_while_for_a_late_page() {
        let t0 = Instant::now();
        let mut h = Hold::default();
        assert!(h.deadline().is_none());
        h.push(vec![2; 100], false, t0);
        h.push(vec![2; 100], false, t0 + Duration::from_millis(40));
        assert!(!h.expired(t0 + Duration::from_millis(390)));
        assert!(h.expired(t0 + HOLD));
        assert_eq!(h.deadline(), Some(t0 + HOLD));
        h.push(vec![1; 50], true, t0 + Duration::from_millis(100));
        assert_eq!(h.frames.len(), 1, "the keyframe alone");
        assert_eq!(h.deadline(), Some(t0 + Duration::from_millis(100) + HOLD), "and it waits from now");
        assert_eq!(h.take().len(), 1);
        assert!(h.is_empty() && h.bytes == 0);
        h.push(vec![2; HOLD_BYTES + 1], false, t0);
        assert!(h.expired(t0), "too much waiting");
    }

    #[test]
    fn keyframe_pacer_backs_off_under_sustained_lag_and_recovers_on_catchup() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut p = KeyframePacer::default();

        // First lag request goes out immediately; subsequent sustained-lag requests back off 500ms -> 1s -> 2s -> 4s.
        assert!(p.try_request(ms(0), false));
        assert!(!p.try_request(ms(499), false));
        assert!(p.try_request(ms(500), false));
        assert!(!p.try_request(ms(1499), false));
        assert!(p.try_request(ms(1500), false));
        assert!(!p.try_request(ms(3499), false));
        assert!(p.try_request(ms(3500), false));
        assert!(!p.try_request(ms(7499), false));
        assert!(p.try_request(ms(7500), false), "capped at ASK_MAX (4 s)");
        assert!(!p.try_request(ms(11499), false));
        assert!(p.try_request(ms(11500), false), "stays capped at 4 s");

        // Catching up bypasses the 4 s lag backoff down to ASK_MIN (500 ms), without firing immediately after a just-sent ask.
        assert!(!p.try_request(ms(11900), true), "still respects ASK_MIN right after a request");
        assert!(p.try_request(ms(12000), true), "catch-up asks after ASK_MIN instead of waiting 4 s");

        // Delivering a keyframe resets streak back to 0, so a future lag event restarts from 500 ms.
        p.on_keyframe_delivered();
        assert_eq!(p.interval(), ASK_MIN);
        assert!(p.try_request(ms(12500), false));
        assert_eq!(p.interval(), ASK_MIN);
    }

    #[tokio::test]
    async fn flush_held_delivers_more_than_queue_frames_in_order_without_dropping() {
        let (out_tx, mut out_rx) = mpsc::channel(QUEUE);
        let mut flow = Flow::default();
        let count = QUEUE * 2 + 4; // 20 frames > QUEUE (8)
        let frames: Vec<(Vec<u8>, bool)> = (0..count).map(|i| (vec![i as u8; 16], i == 0)).collect();
        let reader = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(m) = out_rx.recv().await {
                got.push(m);
            }
            got
        });
        let outcome = flush_held(&out_tx, &mut flow, frames, FLUSH_TIMEOUT).await;
        assert_eq!(outcome, FlushOutcome::Flushed { delivered_key: true });
        drop(out_tx);
        let got = reader.await.unwrap();
        assert_eq!(got.len(), count);
        for (i, m) in got.iter().enumerate() {
            assert_eq!(m, &vec![i as u8; 16], "frame {i} arrived in order");
        }
    }

    #[tokio::test]
    async fn flush_held_returns_closed_immediately_when_receiver_drops() {
        let (out_tx, out_rx) = mpsc::channel(QUEUE);
        drop(out_rx);
        let mut flow = Flow::default();
        let frames = vec![(vec![1u8; 8], true)];
        let outcome = tokio::time::timeout(
            Duration::from_millis(200),
            flush_held(&out_tx, &mut flow, frames, Duration::from_secs(10)),
        )
        .await
        .expect("closed receiver must return immediately without waiting for timeout");
        assert_eq!(outcome, FlushOutcome::Closed);
    }

    #[tokio::test]
    async fn flush_held_times_out_when_consumer_stalls_so_caller_sets_need_key() {
        let (out_tx, _out_rx) = mpsc::channel(QUEUE);
        let mut flow = Flow::default();
        // More frames than QUEUE with a consumer that never reads: flush must hit timeout instead of hanging.
        let frames: Vec<(Vec<u8>, bool)> = (0..=QUEUE).map(|i| (vec![i as u8; 8], i == 0)).collect();
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            flush_held(&out_tx, &mut flow, frames, Duration::from_millis(50)),
        )
        .await
        .expect("stalled flush must terminate at timeout");
        assert_eq!(outcome, FlushOutcome::TimedOut);
    }
}
