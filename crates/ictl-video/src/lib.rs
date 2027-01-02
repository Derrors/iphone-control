//! H.264 for the viewer's live picture (`GET /video`). WDA's MJPEG stream is 4 to 10 MB/s, too much for a tunnel
//! over the internet; H.264 of the same frames is about 1/15 of that at the same frame rate and, to the eye, the
//! same picture.
//!
//! Per connection: WDA's MJPEG over usbmuxd, one stream per phone shared by its pages ([`hub`]), with frames equal to
//! the previous one dropped (WDA repeats a still screen about 25 times a second) → the encoder (on macOS VideoToolbox inside this program, `vt.rs`; else ffmpeg
//! (`ffmpeg`: hardware encoder first, `mpjpeg` in, FLV out)) → the page as
//! messages of one type byte, a 4-byte big-endian length and the payload:
//!
//! - `0` JSON: `codec` (WebCodecs string), `description` (the `avcC`, hex), `width`/`height` (the frames' size),
//!   `encoder` (its short name), `stream` (the id for `POST /api/video/ack`) and `panel` (the frames are the phone's
//!   framebuffer, see [`transcode`], not WDA's pictures). Before the first frame, and again whenever
//!   the encoder restarts (rotation, falling behind)
//! - `1` a keyframe, `2` any other frame, in the `avcC` format
//!
//! Falling behind: buffers between here and the page (the kernel's, an SSH tunnel's window of a few MB) take in
//! frames far faster than a slow link delivers them, so how full the queue here is says nothing; with a 30 KB/s
//! reader the picture was 40 s late. The page therefore reports how many bytes it has read (`POST /api/video/ack`,
//! every 100 ms while frames arrive, [`Acks`]). While the page is behind (`Flow::behind`: the oldest frame it
//! hasn't confirmed is older than the usual round trip plus `SLACK` and the link's usual variation, or more is on
//! the way than the link delivers in that time), no new picture goes to the encoder; once the page has caught up, only the newest one does. Every encoded frame is still sent, so the chain of frames stays whole and no keyframe is needed (one would
//! take seconds on such a link): the frame rate drops to what the link carries and the picture stays about that
//! close to live. A page that never reports (an older one) only gets the queue check below.
//!
//! The queue to the page full (a page that doesn't report): frames are dropped until a keyframe, and a new encoder
//! session starts for one.

pub mod device;
mod ffmpeg;
mod flv;
pub mod fmp4;
pub mod hevc;
pub mod hub;
mod mjpeg;
pub mod process;
mod sps;
pub mod transcode;
#[cfg(target_os = "macos")]
mod vt;

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

pub use ffmpeg::{Encoders, LOW_BANDWIDTH_QP};
use flv::Packet;

/// Destination for pre-framed [`bytes::Bytes`] binary video messages.
///
/// Any `AsyncRead + AsyncWrite + Unpin + Send + 'static` stream (such as a raw socket or test `DuplexStream`)
/// implements [`VideoSink`] via a blanket impl. Hyper streaming adapters (`ictl-viewer`'s `BytesPipe`) implement it
/// directly to forward pre-framed `Bytes` into the response body with zero extra allocation or payload copying.
pub trait VideoSink: Send + 'static {
    /// Delivers pre-framed `Bytes` messages from `messages` until the channel closes, the peer disconnects, or a
    /// single message fails to make progress within `idle`.
    fn run(self, messages: mpsc::Receiver<Bytes>, idle: Duration) -> impl Future<Output = ()> + Send;
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> VideoSink for T {
    async fn run(self, messages: mpsc::Receiver<Bytes>, idle: Duration) {
        send_video_io(self, messages, idle).await;
    }
}

/// `IPHONE_CONTROL_VIEWER_CODEC` allows the phone's own screen video ([`device`]): `auto` (the default) or `device`
pub fn device_allowed() -> bool {
    ictl_protocol::env::get(ictl_protocol::env::VIEWER_CODEC)
        .is_none_or(|v| v.eq_ignore_ascii_case("auto") || v.eq_ignore_ascii_case("device"))
}

/// Maximum time to read a WDA frame or wait for progress writing to the page. WDA repeats even still frames.
pub const STREAM_IDLE: Duration = Duration::from_secs(8);
/// Messages waiting for the page; more means it is falling behind
const QUEUE: usize = 8;
/// Restarting for a keyframe at most this often (a link too slow for the picture would otherwise restart all the
/// time)
const RESTART_EVERY: Duration = Duration::from_secs(1);
/// A catch-up frame the encoder never returned a packet for (e.g. dropped by VideoToolbox or ffmpeg): start over
/// with the latest picture. Kept well above normal slow-encoder frame times (e.g. software VideoToolbox / x264 with
/// flush copies) so a slow but working encoder is not spuriously restarted.
const ENCODE_WAIT: Duration = Duration::from_secs(3);
/// An encoder that keeps failing on a connection is given up for the next one after this many tries
const TRIES: usize = 3;
/// How much later than usual the page may confirm a frame before frames are skipped
const SLACK: Duration = Duration::from_millis(300);
/// On top of [`SLACK`], how much the round trip is seen to vary (its 90th percentile over [`BASE_WINDOW`] less its
/// shortest), at most this much. Over Wi-Fi each report is a new connection and TLS handshake, about three round
/// trips, and a round trip that is 2 ms at best was 30 to 80 ms at times: reports 400 ms late now and then, which
/// made the picture skip to the next keyframe again and again although the link kept up
const MAX_JITTER: Duration = Duration::from_millis(700);
/// The usual round trip is the shortest seen over this long
const BASE_WINDOW: Duration = Duration::from_secs(10);
/// The link's speed is the fastest delivery seen over this long
const RATE_WINDOW: Duration = Duration::from_secs(5);
/// Minimum span across which delivery rate is measured once enough reports exist, smoothing single-ACK arrival jitter
/// and partial-chunk boundaries without delaying startup or new-burst measurement
const RATE_SPAN: Duration = Duration::from_millis(400);
/// No report for this long (one got lost, the page is gone or its timers are throttled): stop waiting for them
const REPORTS_STALE: Duration = Duration::from_secs(3);
/// Hard cap on unacknowledged message timestamps kept in [`Flow::in_flight`], bounding memory on non-acking clients
/// while preserving initial RTT measurement before the first report arrives.
const MAX_IN_FLIGHT: usize = 512;

/// Pages' reports of how much of each picture stream they have read, by stream id
#[derive(Default)]
pub struct Acks(std::sync::Mutex<std::collections::HashMap<String, watch::Sender<u64>>>);

impl Acks {
    /// The page read `bytes` of stream `id` so far. False for a stream that has ended
    pub fn report(&self, id: &str, bytes: u64) -> bool {
        let map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        map.get(id).is_some_and(|tx| {
            tx.send_replace(bytes);
            true
        })
    }

    fn register(self: &Arc<Self>) -> (AckGuard, watch::Receiver<u64>) {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = watch::channel(0);
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone(), tx);
        (AckGuard { acks: self.clone(), id }, rx)
    }
}

struct AckGuard {
    acks: Arc<Acks>,
    id: String,
}

impl Drop for AckGuard {
    fn drop(&mut self) {
        self.acks.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

/// One unconfirmed message tracked by [`Flow`].
struct InFlight {
    start: u64,
    end: u64,
    at: Instant,
    /// True once this message (or an earlier one ahead of it in the queue) was observed partially confirmed across
    /// multiple ACK intervals, meaning its completion time reflects bandwidth serialization / queueing rather than
    /// pure link round-trip jitter.
    serialized: bool,
}

/// What was sent to the page and what it confirmed
#[derive(Default)]
struct Flow {
    sent: u64,
    /// Messages sent to the page and not yet confirmed in full
    in_flight: VecDeque<InFlight>,
    /// Bytes confirmed so far
    acked: u64,
    /// Recent `(time, cumulative_bytes)` checkpoints over [`RATE_WINDOW`] for multi-report delivery rate estimation
    ack_points: VecDeque<(Instant, u64)>,
    /// When the last report of any kind came
    heard: Option<Instant>,
    /// Un-serialized round trips measured over [`BASE_WINDOW`]
    trips: VecDeque<(Instant, Duration)>,
    /// Delivery rates (bytes per second) over [`RATE_WINDOW`]
    rates: VecDeque<(Instant, f64)>,
    /// The page reports at all
    reports: bool,
}

impl Flow {
    fn sent(&mut self, len: usize, now: Instant) {
        let start = self.sent;
        self.sent += len as u64;
        if self.heard.is_some_and(|t| now.saturating_duration_since(t) > REPORTS_STALE) {
            self.in_flight.clear();
        }
        if self.in_flight.is_empty() && self.heard.is_some_and(|t| now.saturating_duration_since(t) > RATE_SPAN) {
            // Resuming after an idle period: start a fresh delivery-rate anchor so silence does not dilute the burst.
            self.ack_points.clear();
        }
        while self.in_flight.len() >= MAX_IN_FLIGHT {
            self.in_flight.pop_front();
        }
        let serialized = self.in_flight.front().is_some_and(|f| f.serialized);
        self.in_flight.push_back(InFlight { start, end: self.sent, at: now, serialized });
    }

    fn ack(&mut self, bytes: u64, now: Instant) {
        // the page can't have read what wasn't sent; anything past it is a broken or hostile report
        let bytes = bytes.min(self.sent);
        self.reports = true;
        self.heard = Some(now);
        while self.ack_points.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > RATE_WINDOW) {
            self.ack_points.pop_front();
        }
        while self.rates.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > RATE_WINDOW) {
            self.rates.pop_front();
        }
        if bytes > self.acked {
            // Prefer a checkpoint at least `RATE_SPAN` earlier so single-ACK arrival jitter or partial-chunk
            // boundaries cannot spike the estimated rate; fall back to the earliest checkpoint during startup or a
            // fresh burst so rate estimates stay responsive before `RATE_SPAN` has elapsed.
            let anchor = self
                .ack_points
                .iter()
                .rev()
                .find(|&&(t, _)| now.saturating_duration_since(t) >= RATE_SPAN)
                .or_else(|| self.ack_points.front());
            if let Some(&(t, b)) = anchor {
                let dt = now.saturating_duration_since(t).as_secs_f64();
                if dt > 0.01 && bytes > b {
                    self.rates.push_back((now, (bytes - b) as f64 / dt));
                }
            }
            self.acked = bytes;
            while self.ack_points.len() >= MAX_IN_FLIGHT {
                self.ack_points.pop_front();
            }
            self.ack_points.push_back((now, bytes));
        }
        let mut last = None;
        while let Some(front) = self.in_flight.front()
            && front.end <= bytes
        {
            let entry = self.in_flight.pop_front().expect("checked front");
            if !entry.serialized {
                last = Some(entry.at);
            }
        }
        if self.in_flight.front().is_some_and(|f| f.start < bytes) {
            for f in &mut self.in_flight {
                f.serialized = true;
            }
        }
        if let Some(at) = last {
            self.trips.push_back((now, now.saturating_duration_since(at)));
        }
        while self.trips.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > BASE_WINDOW) {
            self.trips.pop_front();
        }
    }

    /// How late a confirmation may be: the usual round trip (the shortest seen) plus [`SLACK`], plus how much the
    /// round trip varies on this link (up to [`MAX_JITTER`])
    fn allowance(&self) -> Duration {
        let mut d: Vec<Duration> = self.trips.iter().map(|(_, d)| *d).collect();
        d.sort();
        let Some(&min) = d.first() else { return SLACK };
        let p90 = d[(d.len() * 9 / 10).min(d.len() - 1)];
        min + SLACK + p90.saturating_sub(min).min(MAX_JITTER)
    }

    /// The page is behind: its oldest unconfirmed message is older than a usual round trip plus [`SLACK`], or more
    /// is on the way than the link delivers in that time (without this, the pictures arriving in the first [`SLACK`]
    /// after catching up would all go out at once). The rate is what was delivered, which on a fast link is only
    /// what was sent; with the round trip in the allowance the normal amount on the way (rate × round trip) stays
    /// under it, so the limit doesn't feed on itself. Nothing on the way is never behind: one frame always goes
    fn behind(&self, now: Instant) -> bool {
        let Some(oldest) = self.in_flight.front() else { return false };
        if !self.reports || self.heard.is_some_and(|t| now.saturating_duration_since(t) > REPORTS_STALE) {
            return false;
        }
        let allowed = self.allowance();
        if now.saturating_duration_since(oldest.at) > allowed {
            return true;
        }
        let rate = self.rates.iter().map(|(_, r)| *r).fold(0.0, f64::max);
        rate > 0.0 && self.sent.saturating_sub(self.acked) as f64 > rate * allowed.as_secs_f64()
    }
}

/// Encodes one viewer binary video message into a single contiguous [`Bytes`] (`[kind, len_be32, payload...]`)
/// so [`VideoSink`] can forward it straight into the response body without a second allocation or copy.
fn message(kind: u8, payload: &[u8]) -> Bytes {
    let mut m = BytesMut::with_capacity(5 + payload.len());
    m.put_u8(kind);
    m.put_u32(u32::try_from(payload.len()).expect("video message payload fits in u32"));
    m.put_slice(payload);
    m.freeze()
}

/// `panel`: the frames are the phone's framebuffer ([`transcode`]), not WDA's pictures
fn config_message(avcc: &[u8], size: (u32, u32), encoder: &str, stream: &str, panel: bool) -> Option<Bytes> {
    // so the browser's decoder shows each frame at once instead of keeping a few (see `sps.rs`)
    let avcc = sps::low_delay(avcc).unwrap_or_else(|| avcc.to_vec());
    let avcc = avcc.as_slice();
    let hex: String = avcc.iter().map(|b| format!("{b:02x}")).collect();
    let v = json!({
        "stream": stream,
        "codec": flv::codec_string(avcc)?,
        "description": hex,
        "width": size.0,
        "height": size.1,
        "encoder": encoder,
        "panel": panel,
    });
    Some(message(0, v.to_string().as_bytes()))
}

trait EncoderSession: Send {
    fn size(&self) -> (u32, u32);
    fn index(&self) -> usize;
    fn push(&self, jpeg: Arc<Vec<u8>>);
    fn push_flush(&self, jpeg: Arc<Vec<u8>>) {
        self.push(jpeg);
    }
    fn next(&mut self) -> impl std::future::Future<Output = Option<Result<Packet, String>>> + Send;
    fn error(&self) -> String;
}

impl EncoderSession for ffmpeg::Session {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn index(&self) -> usize {
        self.index
    }

    fn push(&self, jpeg: Arc<Vec<u8>>) {
        ffmpeg::Session::push(self, jpeg);
    }

    fn push_flush(&self, jpeg: Arc<Vec<u8>>) {
        ffmpeg::Session::push_flush(self, jpeg);
    }

    fn next(&mut self) -> impl std::future::Future<Output = Option<Result<Packet, String>>> + Send {
        ffmpeg::Session::next(self)
    }

    fn error(&self) -> String {
        ffmpeg::Session::error(self)
    }
}

trait EncoderFactory: Send + Sync {
    type Session: EncoderSession;
    fn start(&self, width: u32, height: u32, qp: u8) -> Result<Self::Session, String>;
    fn label(&self) -> Option<&str>;
    fn give_up(&self, index: usize) -> impl std::future::Future<Output = bool> + Send;
}

impl EncoderFactory for Arc<Encoders> {
    type Session = ffmpeg::Session;

    fn start(&self, width: u32, height: u32, qp: u8) -> Result<Self::Session, String> {
        Encoders::start(self, width, height, qp)
    }

    fn label(&self) -> Option<&str> {
        Encoders::label(self)
    }

    fn give_up(&self, index: usize) -> impl std::future::Future<Output = bool> + Send {
        Encoders::give_up(self, index)
    }
}

/// Sends the picture of `src` (a phone's shared MJPEG stream) to `client` until either ends. The HTTP head is already
/// sent
pub async fn serve(enc: Arc<Encoders>, qp: u8, acks: Arc<Acks>, src: hub::Subscription, client: impl VideoSink) {
    serve_with(enc, qp, acks, src, client, Duration::from_millis(200), Instant::now).await
}

async fn serve_with<B: EncoderFactory>(
    enc: B,
    qp: u8,
    acks: Arc<Acks>,
    src: hub::Subscription,
    client: impl VideoSink,
    tick_every: Duration,
    mut clock: impl FnMut() -> Instant,
) {
    let (ack_guard, mut acked) = acks.register();
    let mut flow = Flow::default();

    // the phone's frames, repeated ones dropped; the newest wins if encoding falls behind
    let mut frames = src.frames.clone();
    let _src = src;

    let (out_tx, out_rx) = mpsc::channel(QUEUE);
    let _writer = AbortOnDrop(tokio::spawn(send_video(client, out_rx, STREAM_IDLE)));

    let mut session: Option<B::Session> = None;
    let mut last: Option<Arc<Vec<u8>>> = None;
    // frames out of the current session; one that fails before any is the encoder's fault
    let mut produced = false;
    let mut failures = 0;
    // consecutive catch-up frames that timed out without producing a packet; counted toward `TRIES` / `give_up`
    // so a broken encoder does not restart forever
    let mut catchup_stalls = 0;
    // dropping frames until a keyframe (the queue to the page was full)
    let mut need_key = false;
    // the page is behind: the newest picture (`last`) waits instead of going to the encoder
    let mut waiting = false;
    // a catch-up frame was pushed into the encoder; hold newer frames in `waiting` until its encoded output
    // updates `flow.sent` so `Ev::Frame` cannot shove a second frame into the encoder behind `Flow`'s back
    let mut awaiting_encoded = false;
    let mut restarted = clock();
    let mut awaiting_since = restarted;
    let mut tick = tokio::time::interval(tick_every);

    loop {
        let ev = tokio::select! {
            _ = out_tx.closed() => return,
            r = frames.changed() => match r {
                Ok(()) => Ev::Frame(frames.borrow_and_update().clone()),
                // the phone's stream ended (unplugged, WDA restarted): the page reconnects
                Err(_) => return,
            },
            p = next_packet(&mut session) => Ev::Packet(p),
            r = acked.changed() => match r {
                Ok(()) => Ev::Acked(*acked.borrow_and_update()),
                Err(_) => return,
            },
            _ = tick.tick() => Ev::Tick,
        };
        match ev {
            Ev::Frame(None) => {}
            Ev::Frame(Some(j)) => {
                let Some(size) = mjpeg::jpeg_size(&j) else { continue };
                // a new size (the screen turned): a new session, whose first frame is a keyframe of that size
                if session.as_ref().is_none_or(|s| s.size() != size) {
                    let Some(s) = start(&enc, size, qp) else { return };
                    session = Some(s);
                    produced = false;
                    awaiting_encoded = false;
                    catchup_stalls = 0;
                }
                last = Some(j);
                let now = clock();
                if awaiting_encoded || flow.behind(now) {
                    waiting = true;
                } else if let (Some(s), Some(j)) = (&session, &last) {
                    s.push(j.clone());
                    waiting = false;
                }
            }
            Ev::Packet(Some(Ok(Packet::Config(avcc)))) => {
                let (Some(s), Some(label)) = (&session, enc.label()) else { continue };
                let Some(m) = config_message(&avcc, s.size(), label, &ack_guard.id, false) else { continue };
                flow.sent(m.len(), clock());
                // small and needed before any frame: wait for room
                if out_tx.send(m).await.is_err() {
                    return;
                }
            }
            Ev::Packet(Some(Ok(Packet::Frame { key, data }))) => {
                produced = true;
                if awaiting_encoded {
                    awaiting_encoded = false;
                    catchup_stalls = 0;
                }
                if need_key && !key {
                    continue;
                }
                need_key = false;
                let m = message(if key { 1 } else { 2 }, &data);
                let len = m.len();
                match out_tx.try_send(m) {
                    Ok(()) => flow.sent(len, clock()),
                    Err(mpsc::error::TrySendError::Full(_)) => need_key = true,
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            // ffmpeg ended or sent something unreadable
            Ev::Packet(end) => {
                let Some(s) = session.take() else { continue };
                awaiting_encoded = false;
                let why = match end {
                    Some(Err(e)) => e,
                    _ => s.error(),
                };
                tracing::debug!("picture encoder ended: {why}");
                failures += 1;
                // never got a frame out (this size, these frames), or keeps failing: try the next encoder
                if (!produced || failures >= TRIES) && !enc.give_up(s.index()).await {
                    return;
                }
                if !produced || failures >= TRIES {
                    failures = 0;
                    catchup_stalls = 0;
                }
                let Some(j) = &last else { continue };
                let Some(size) = mjpeg::jpeg_size(j) else { continue };
                let Some(s) = start(&enc, size, qp) else { return };
                s.push(j.clone());
                session = Some(s);
                produced = false;
                waiting = false;
            }
            Ev::Acked(bytes) => {
                let now = clock();
                flow.ack(bytes, now);
                // caught up: the newest picture, encoded against the last one sent
                if !awaiting_encoded
                    && let (Some(s), Some(j)) = (&session, take_waiting_if_ready(&mut waiting, &flow, now, &last))
                {
                    s.push_flush(j);
                    awaiting_encoded = true;
                    awaiting_since = now;
                }
            }
            Ev::Tick => {
                let now = clock();
                // the queue was full: once it has drained, a new session gives a keyframe now instead of at the next
                // scheduled one; an encoder that dropped the catch-up frame gets the same fresh start (bounded by
                // `TRIES` + `give_up` so a broken encoder cannot restart forever)
                let full_queue =
                    need_key && out_tx.capacity() == QUEUE && now.saturating_duration_since(restarted) >= RESTART_EVERY;
                let dropped_catchup = awaiting_encoded && now.saturating_duration_since(awaiting_since) >= ENCODE_WAIT;
                if (full_queue || dropped_catchup)
                    && let (Some(j), Some(old)) = (&last, &session)
                {
                    let size = old.size();
                    let index = old.index();
                    if dropped_catchup {
                        catchup_stalls += 1;
                        tracing::debug!(
                            "picture encoder catch-up frame produced no packet within {} s ({catchup_stalls}/{TRIES})",
                            ENCODE_WAIT.as_secs()
                        );
                        if catchup_stalls >= TRIES {
                            if !enc.give_up(index).await {
                                return;
                            }
                            catchup_stalls = 0;
                            failures = 0;
                        }
                    }
                    let Some(s) = start(&enc, size, qp) else { return };
                    s.push(j.clone());
                    session = Some(s);
                    produced = false;
                    awaiting_encoded = false;
                    waiting = false;
                    restarted = now;
                } else if !awaiting_encoded
                    && let (Some(s), Some(j)) = (&session, take_waiting_if_ready(&mut waiting, &flow, now, &last))
                {
                    // If the browser's final ack was lost on a still screen, `flow.behind` clears after its stale
                    // window; flush the held newest frame here so the picture never freezes on the penultimate frame.
                    s.push_flush(j);
                    awaiting_encoded = true;
                    awaiting_since = now;
                }
            }
        }
    }
}

/// Releases the held newest frame when `waiting` is set and `flow` is no longer behind (either via an incoming ack
/// or after the stale-ack window expires on `Ev::Tick`).
fn take_waiting_if_ready(
    waiting: &mut bool,
    flow: &Flow,
    now: Instant,
    last: &Option<Arc<Vec<u8>>>,
) -> Option<Arc<Vec<u8>>> {
    if *waiting && !flow.behind(now) {
        *waiting = false;
        return last.clone();
    }
    None
}

enum Ev {
    Frame(Option<Arc<Vec<u8>>>),
    Packet(Option<Result<Packet, String>>),
    Acked(u64),
    Tick,
}

fn start<B: EncoderFactory>(enc: &B, size: (u32, u32), qp: u8) -> Option<B::Session> {
    enc.start(size.0, size.1, qp).map_err(|e| tracing::debug!("{e}")).ok()
}

/// The MJPEG picture (`GET /stream`, when there is no H.264): the phone's frames with repeated ones dropped (WDA
/// repeats a still screen about 25 times a second, 4 to 10 MB/s for nothing), and only the newest frame when the
/// page reads slower than they come, so a slow link skips frames instead of falling behind more and more. Each frame
/// is followed right away by the next boundary and the next part's headers: Chrome shows a part only once it has
/// those (seen on Chrome 14x), and on a still screen no next frame would come. So the parts carry no
/// `Content-Length` (the next one isn't known yet); browsers cut at the boundary anyway. The HTTP response head is
/// the server's (`multipart/x-mixed-replace; boundary=ictl`)
pub async fn serve_mjpeg(src: hub::Subscription, client: impl AsyncRead + AsyncWrite + Unpin, idle: Duration) {
    let rx = src.frames.clone();
    let _src = src;
    let (rd, wr) = tokio::io::split(client);
    tokio::select! {
        _ = client_disconnected(rd) => {}
        _ = write_mjpeg(wr, rx, idle) => {}
    }
}

async fn write_mjpeg(
    mut client: impl AsyncWrite + Unpin,
    mut rx: watch::Receiver<Option<Arc<Vec<u8>>>>,
    idle: Duration,
) {
    const NEXT: &[u8] = b"\r\n--ictl\r\nContent-Type: image/jpeg\r\n\r\n";
    // the first part's boundary and headers, without the line break that ends a part (the response head is the
    // server's: `multipart/x-mixed-replace; boundary=ictl`)
    if !write_with_progress(&mut client, &NEXT[2..], idle).await {
        return;
    }
    while rx.changed().await.is_ok() {
        let Some(j) = rx.borrow_and_update().clone() else { continue };
        let mut part = Vec::with_capacity(j.len() + NEXT.len());
        part.extend_from_slice(&j);
        part.extend_from_slice(NEXT);
        if !write_with_progress(&mut client, &part, idle).await {
            return;
        }
    }
}

// A still picture may never need another write. Watch the request socket for EOF as well.
// Under hyper (`ictl-viewer`'s `Pipe`), `AsyncRead::poll_read` unconditionally returns `Poll::Pending`,
// so still-stream disconnect detection relies on hyper observing client FIN and dropping the response body
// (with OS TCP keepalive reaping silent half-open drops).
async fn client_disconnected(mut reader: impl AsyncRead + Unpin) {
    let mut buf = [0; 256];
    while matches!(reader.read(&mut buf).await, Ok(n) if n > 0) {}
}

// A large keyframe can take time over a tunnel. Apply the idle limit between successful writes.
async fn write_with_progress(writer: &mut (impl AsyncWrite + Unpin), mut data: &[u8], idle: Duration) -> bool {
    while !data.is_empty() {
        match tokio::time::timeout(idle, writer.write(data)).await {
            Ok(Ok(n)) if n > 0 => data = &data[n..],
            _ => return false,
        }
    }
    // over TLS the last record may still be buffered: each message (a frame) goes out now
    matches!(tokio::time::timeout(idle, writer.flush()).await, Ok(Ok(())))
}

async fn send_video(client: impl VideoSink, messages: mpsc::Receiver<Bytes>, idle: Duration) {
    client.run(messages, idle).await;
}

async fn send_video_io(
    client: impl AsyncRead + AsyncWrite + Unpin,
    mut messages: mpsc::Receiver<Bytes>,
    idle: Duration,
) {
    let (rd, mut wr) = tokio::io::split(client);
    tokio::select! {
        _ = client_disconnected(rd) => {}
        _ = async {
            while let Some(msg) = messages.recv().await {
                if !write_with_progress(&mut wr, &msg, idle).await {
                    return;
                }
            }
        } => {}
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn next_packet<S: EncoderSession>(s: &mut Option<S>) -> Option<Result<Packet, String>> {
    match s {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn leaving_a_still_mjpeg_picture_releases_the_source() {
        let (mut phone, src) = tokio::io::duplex(512);
        let (client, mut browser) = tokio::io::duplex(512);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let relay = tokio::spawn(serve_mjpeg(sub, client, Duration::from_secs(30)));
        phone
            .write_all(b"HTTP/1.1 200 OK\r\n\r\n--wda\r\nContent-Length: 4\r\n\r\n\xff\xd8\xff\xd9\r\n")
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            let mut frame = Vec::new();
            tokio::io::AsyncBufReadExt::read_until(&mut tokio::io::BufReader::new(&mut browser), 0xd9, &mut frame)
                .await
                .unwrap();
            assert!(frame.ends_with(b"\xff\xd8\xff\xd9"));
            drop(browser);
            relay.await.unwrap();
            assert_eq!(phone.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .expect("closing the page releases the source without waiting for another picture");
    }

    #[tokio::test]
    async fn video_writer_closes_the_encoder_queue_if_output_stops_making_progress() {
        let (client, mut browser) = tokio::io::duplex(2);
        let (tx, rx) = mpsc::channel(1);
        let writer = tokio::spawn(send_video(client, rx, Duration::from_millis(40)));
        tx.send(Bytes::from_static(&[1, 2, 3, 4, 5])).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            assert_eq!(browser.read_u8().await.unwrap(), 1);
            tx.closed().await;
            writer.await.unwrap();
        })
        .await
        .expect("the encoder is notified when its writer gives up");
    }

    /// A page that confirms in time is never behind; one whose confirmations stop coming is, once the oldest
    /// unconfirmed message is older than the usual round trip plus the slack
    /// A report of more than was sent (a broken or hostile page) counts as all of it, instead of wrapping the
    /// bytes on the way around (a panic in a debug build, a frozen picture in a release one)
    #[test]
    fn a_report_beyond_what_was_sent_is_taken_as_all_of_it() {
        let t0 = Instant::now();
        let mut f = Flow::default();
        f.sent(100, t0);
        f.ack(u64::MAX, t0 + Duration::from_millis(10));
        assert_eq!(f.acked, 100);
        f.sent(100, t0 + Duration::from_millis(20));
        assert!(!f.behind(t0 + Duration::from_millis(30)));
    }

    #[test]
    fn behind_means_late_beyond_the_usual_round_trip() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut f = Flow::default();
        f.sent(100, ms(0));
        assert!(!f.behind(ms(5000)), "no reports yet: an older page, never throttled");
        f.ack(100, ms(50));
        f.sent(100, ms(100));
        f.sent(100, ms(140));
        f.ack(300, ms(190));
        assert!(!f.behind(ms(1000)), "everything confirmed");
        f.sent(100, ms(1000));
        assert!(!f.behind(ms(1340)), "within 50 ms round trip + 300 ms");
        assert!(f.behind(ms(1360)));
        f.ack(400, ms(1400));
        assert!(!f.behind(ms(1400)));
        // reports stop coming (one got lost): no waiting for them forever. That one took 400 ms, so this link's round
        // trip varies by 350 ms, on top of the 50 + 300
        f.sent(100, ms(1500));
        assert!(!f.behind(ms(2150)));
        assert!(f.behind(ms(2250)));
        assert!(!f.behind(ms(4500)), "nothing heard for over 3 s");
    }

    #[test]
    fn tick_flushes_waiting_frame_after_lost_ack_stale_window() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut f = Flow::default();
        f.sent(100, ms(0));
        f.ack(100, ms(50));
        f.sent(100, ms(100));

        let last = Some(Arc::new(vec![0xFF, 0xD8, 0xFF, 0xD9]));
        let mut waiting = true;
        assert!(f.behind(ms(600)), "page is behind while ack is still within stale window");
        assert!(
            take_waiting_if_ready(&mut waiting, &f, ms(600), &last).is_none(),
            "held frame stays waiting while behind"
        );
        assert!(waiting);

        // Final ack is lost on a still screen: after Flow's stale window expires, Ev::Tick flushes `last` once.
        let flushed = take_waiting_if_ready(&mut waiting, &f, ms(4000), &last);
        assert_eq!(flushed.as_deref(), last.as_deref());
        assert!(!waiting, "waiting clears once the held frame is flushed");
        assert!(take_waiting_if_ready(&mut waiting, &f, ms(4200), &last).is_none(), "subsequent tick does not resend");
    }

    /// Over Wi-Fi the reports come 100 ms after the frames as a rule and now and then 450 ms: such a late one isn't
    /// falling behind. One that stops coming still is, a little later (at most [`MAX_JITTER`] later)
    #[test]
    fn a_link_that_varies_gets_its_variation_on_top() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut f = Flow::default();
        // 50 frames, each confirmed 100 ms later, every 10th 450 ms later
        let mut t = 0;
        for i in 0..50u64 {
            f.sent(1000, ms(t));
            f.ack((i + 1) * 1000, ms(t + if i % 10 == 9 { 450 } else { 100 }));
            t += 500;
        }
        f.sent(1000, ms(t));
        assert!(!f.behind(ms(t + 450)), "as late as this link's slow reports");
        assert!(f.behind(ms(t + 800)), "later than that: behind");
        // a link that varied wildly: the allowance stops growing
        let mut g = Flow::default();
        for i in 0..20u64 {
            g.sent(1000, ms(i * 3000));
            g.ack((i + 1) * 1000, ms(i * 3000 + if i % 2 == 0 { 50 } else { 2500 }));
        }
        assert_eq!(g.allowance(), Duration::from_millis(50) + SLACK + MAX_JITTER);
    }

    /// On a link that delivers 20 KB/s, a second 20 KB frame waits for the first: 300 ms of that link is 6 KB. On a
    /// link with a 200 ms round trip that keeps up, frames keep flowing
    #[test]
    fn no_more_on_the_way_than_the_link_carries_in_the_slack() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut f = Flow::default();
        f.sent(20_000, ms(0));
        f.ack(2_000, ms(100));
        f.ack(4_000, ms(200));
        assert!(f.behind(ms(250)), "16 KB still on the way, the link does 20 KB/s");
        f.ack(20_000, ms(1000));
        assert!(!f.behind(ms(1000)), "all delivered: the next frame goes");
        // 20 KB every 40 ms (500 KB/s) over a 200 ms round trip, reported every 100 ms as the page does: about
        // 120 KB is always on the way, and that is no reason to wait
        let mut g = Flow::default();
        for i in 0..100u64 {
            let t = i * 40;
            if t >= 200 && t % 100 == 0 {
                // what was sent up to 200 ms ago has arrived
                g.ack(((t - 200) / 40 + 1) * 20_000, ms(t));
            }
            assert!(!g.behind(ms(t)), "at {t} ms");
            g.sent(20_000, ms(t));
        }
    }

    /// A page reading 20 KB/s while the picture changes 15 times a second (several times what it can take, like a
    /// slow link behind an SSH tunnel) stays close to live: once the picture stops changing, its last frame arrives
    /// within a couple of seconds. Without the reports it was 40 s on the phone. Needs ffmpeg and takes about 15 s:
    /// `cargo test -p ictl-video slow_page -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn slow_page_stays_close_to_live() {
        use tokio::io::AsyncWriteExt;
        let enc = match Encoders::detect().await {
            Ok(e) => e,
            Err(m) => panic!("no H.264 encoder: {m}"),
        };
        // 90 different frames from ffmpeg's test source, cut with the same reader the phone's stream goes through;
        // without ffmpeg (macOS) a scrolling test picture from VideoToolbox's JPEG encoder
        let out = tokio::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=s=480x1040:r=15"])
            .args(["-frames:v", "90", "-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v", "3", "-f", "mpjpeg", "pipe:1"])
            .output()
            .await;
        let mut frames = Vec::new();
        if let Ok(out) = out {
            let mut whole = b"HTTP/1.0 200 OK\r\n\r\n".to_vec();
            whole.extend(out.stdout);
            let mut f = mjpeg::Frames::new(&whole[..]);
            while let Some(j) = f.next().await.unwrap() {
                frames.push(j);
            }
        } else {
            #[cfg(target_os = "macos")]
            for n in 0..90 {
                frames.push(vt::sample_jpeg(480, 1040, n).unwrap());
            }
        }
        assert_eq!(frames.len(), 90);

        // the phone: those frames at 15 a second, then a still screen (the stream stays open)
        let (mut phone, src) = tokio::io::duplex(1 << 20);
        let feeder = tokio::spawn(async move {
            phone.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: multipart/x-mixed-replace\r\n\r\n").await.unwrap();
            for j in &frames {
                let head =
                    format!("--BoundaryString\r\nContent-type: image/jpeg\r\nContent-Length: {}\r\n\r\n", j.len());
                phone.write_all(head.as_bytes()).await.unwrap();
                phone.write_all(j).await.unwrap();
                phone.write_all(b"\r\n").await.unwrap();
                tokio::time::sleep(Duration::from_millis(66)).await;
            }
            (Instant::now(), phone)
        });

        // the page, over a real TCP connection, reporting what it read every 100 ms like the control page
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut page = tokio::net::TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (server_side, _) = l.accept().await.unwrap();
        let acks = Arc::new(Acks::default());
        let hub = hub::MjpegHub::default();
        let src = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let _server = AbortOnDrop(tokio::spawn(serve(enc.clone(), enc.qp(), acks.clone(), src, server_side)));
        const RATE: f64 = 20.0 * 1024.0;
        let (mut buf, mut total, mut frames_in) = (Vec::new(), 0u64, 0);
        let (mut stream, mut last_frame, mut reported) = (None::<String>, None::<Instant>, Instant::now());
        let started = Instant::now();
        loop {
            let mut chunk = [0u8; 2048];
            let n = match tokio::time::timeout(Duration::from_secs(4), page.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => n,
                Ok(_) => panic!("stream ended"),
                // nothing for 4 s: done once the picture has stopped
                Err(_) if feeder.is_finished() => break,
                Err(_) => continue,
            };
            total += n as u64;
            buf.extend_from_slice(&chunk[..n]);
            while buf.len() >= 5 {
                let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                if buf.len() < 5 + len {
                    break;
                }
                if buf[0] == 0 {
                    let v: serde_json::Value = serde_json::from_slice(&buf[5..5 + len]).unwrap();
                    stream = v["stream"].as_str().map(str::to_owned);
                } else {
                    frames_in += 1;
                    last_frame = Some(Instant::now());
                }
                buf.drain(..5 + len);
            }
            if let Some(id) = &stream
                && reported.elapsed() >= Duration::from_millis(100)
            {
                acks.report(id, total);
                reported = Instant::now();
            }
            tokio::time::sleep(Duration::from_secs_f64(n as f64 / RATE)).await;
            assert!(started.elapsed() < Duration::from_secs(60), "took too long");
        }
        let (stopped, _phone) = feeder.await.unwrap();
        let late = last_frame.unwrap().saturating_duration_since(stopped);
        eprintln!("{frames_in} frames, {total} bytes; the last one arrived {late:?} after the picture stopped");
        assert!(late < Duration::from_secs(3), "fell {late:?} behind");
    }

    #[test]
    fn messages_have_type_and_length() {
        assert_eq!(message(2, b"abc").as_ref(), &[2, 0, 0, 0, 3, b'a', b'b', b'c']);
        assert_eq!(message(1, b"").as_ref(), &[1, 0, 0, 0, 0]);
        let multi = vec![0x5a; 0x0102];
        let framed = message(2, &multi);
        assert_eq!(&framed[..5], &[2, 0, 0, 1, 2]);
        assert_eq!(&framed[5..], multi.as_slice());
        let m = config_message(&[1, 0x64, 0, 0x28, 0xFF], (968, 2097), "VAAPI", "s1", false).unwrap();
        assert_eq!(&m[..5], &[0, 0, 0, 0, (m.len() - 5) as u8]);
        let v: serde_json::Value = serde_json::from_slice(&m[5..]).unwrap();
        assert_eq!(v["codec"], "avc1.640028");
        assert_eq!(v["description"], "01640028ff");
        assert_eq!((v["width"].as_u64(), v["height"].as_u64()), (Some(968), Some(2097)));
        assert_eq!(v["stream"], "s1");
        assert_eq!(v["panel"], false);
    }

    #[tokio::test]
    async fn reports_reach_their_stream_only() {
        let acks = Arc::new(Acks::default());
        let (g, mut rx) = acks.register();
        assert!(acks.report(&g.id, 42));
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow(), 42);
        assert!(!acks.report("other", 1));
        let id = g.id.clone();
        drop(g);
        assert!(!acks.report(&id, 43), "gone with the stream");
    }

    #[test]
    fn flow_in_flight_stays_bounded_without_acks_and_clears_when_stale() {
        let mut f = Flow::default();
        let t0 = Instant::now();
        for i in 0..(MAX_IN_FLIGHT * 3) {
            f.sent(100, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(f.in_flight.len(), MAX_IN_FLIGHT);
        assert_eq!(f.in_flight.back().unwrap().end, (MAX_IN_FLIGHT * 3 * 100) as u64);
        // Once a report arrives and later goes stale past REPORTS_STALE, subsequent sends drop stale entries.
        let t1 = t0 + Duration::from_secs(10);
        f.ack(100, t1);
        f.sent(100, t1 + Duration::from_millis(10));
        assert!(f.in_flight.len() > 1);
        f.sent(100, t1 + REPORTS_STALE + Duration::from_secs(1));
        assert_eq!(f.in_flight.len(), 1);
    }

    /// Minimal JPEG with valid SOI + SOF0 dimensions `(w, h)` and a trailing tag byte to distinguish frames.
    fn fake_jpeg(w: u16, h: u16, tag: u8) -> Vec<u8> {
        vec![
            0xFF,
            0xD8,
            0xFF,
            0xC0,
            0x00,
            0x0B,
            0x08,
            (h >> 8) as u8,
            h as u8,
            (w >> 8) as u8,
            w as u8,
            0xFF,
            0xD9,
            tag,
        ]
    }

    async fn read_video_msg(r: &mut (impl AsyncRead + Unpin)) -> (u8, Vec<u8>, usize) {
        let mut head = [0u8; 5];
        r.read_exact(&mut head).await.unwrap();
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await.unwrap();
        (head[0], body, 5 + len)
    }

    struct FakeSession {
        size: (u32, u32),
        tx: mpsc::UnboundedSender<Result<Packet, String>>,
        rx: mpsc::UnboundedReceiver<Result<Packet, String>>,
        sent_config: std::sync::atomic::AtomicBool,
        pushed_tags: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl EncoderSession for FakeSession {
        fn size(&self) -> (u32, u32) {
            self.size
        }

        fn index(&self) -> usize {
            0
        }

        fn push(&self, jpeg: Arc<Vec<u8>>) {
            let tag = *jpeg.last().unwrap_or(&0);
            self.pushed_tags.lock().unwrap().push(tag);
            let first = !self.sent_config.swap(true, std::sync::atomic::Ordering::SeqCst);
            if first {
                let _ = self.tx.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF])));
            }
            let _ = self.tx.send(Ok(Packet::Frame { key: first, data: vec![tag] }));
        }

        async fn next(&mut self) -> Option<Result<Packet, String>> {
            self.rx.recv().await
        }

        fn error(&self) -> String {
            "fake encoder ended".into()
        }
    }

    type FakeSessionLog = ((u32, u32), Arc<std::sync::Mutex<Vec<u8>>>);

    #[derive(Clone, Default)]
    struct FakeEncoders {
        sessions: Arc<std::sync::Mutex<Vec<FakeSessionLog>>>,
    }

    impl EncoderFactory for FakeEncoders {
        type Session = FakeSession;

        fn start(&self, width: u32, height: u32, _qp: u8) -> Result<Self::Session, String> {
            let (tx, rx) = mpsc::unbounded_channel();
            let pushed_tags = Arc::new(std::sync::Mutex::new(Vec::new()));
            self.sessions.lock().unwrap().push(((width, height), pushed_tags.clone()));
            Ok(FakeSession {
                size: (width, height),
                tx,
                rx,
                sent_config: std::sync::atomic::AtomicBool::new(false),
                pushed_tags,
            })
        }

        fn label(&self) -> Option<&str> {
            Some("Fake")
        }

        async fn give_up(&self, _index: usize) -> bool {
            false
        }
    }

    /// Drives the real `serve_with` `tokio::select!` loop to pin the `Ev::Tick` stale-ack recovery branch:
    /// if `Ev::Tick` stops flushing `waiting`, the final frame on a still screen is never encoded or delivered.
    #[tokio::test]
    async fn serve_tick_flushes_waiting_frame_after_lost_ack_stale_window() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(64 * 1024);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = FakeEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(5),
            move || *tick_clock.lock().unwrap(),
        )));

        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();

        let (kind, cfg_body, n0) =
            tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser)).await.expect("config delivered");
        assert_eq!(kind, 0);
        let cfg: serde_json::Value = serde_json::from_slice(&cfg_body).unwrap();
        let stream_id = cfg["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("first keyframe delivered");
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));

        // Report receipt of config + frame 1 so Flow enables ack-based pacing (RTT = 50 ms, allowance = 350 ms).
        *clock.lock().unwrap() += Duration::from_millis(50);
        assert!(acks.report(&stream_id, (n0 + n1) as u64));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Frame 2 is delivered while caught up, but its ack is lost on a still screen.
        *clock.lock().unwrap() += Duration::from_millis(50);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        let (kind, body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("frame 2 delivered");
        assert_eq!((kind, body.as_slice()), (2, &[2][..]));

        // Past allowance (350 ms) but inside REPORTS_STALE (3 s): frame 3 must be held in `waiting`, not pushed.
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(40), read_video_msg(&mut browser)).await.is_err(),
            "frame 3 stays held while page is behind inside REPORTS_STALE"
        );
        {
            let sessions = enc.sessions.lock().unwrap();
            assert_eq!(sessions.len(), 1);
            assert_eq!(*sessions[0].1.lock().unwrap(), vec![1, 2]);
        }

        // Advance past REPORTS_STALE without sending any ack: Ev::Tick must flush frame 3 once.
        *clock.lock().unwrap() += Duration::from_millis(4000);
        let (kind, body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("Ev::Tick flushes held frame 3 after lost-ack stale window expires");
        assert_eq!((kind, body.as_slice()), (2, &[3][..]));

        // Subsequent ticks must not re-encode frame 3.
        *clock.lock().unwrap() += Duration::from_millis(500);
        assert!(
            tokio::time::timeout(Duration::from_millis(40), read_video_msg(&mut browser)).await.is_err(),
            "held frame is flushed only once"
        );
        let sessions = enc.sessions.lock().unwrap();
        assert_eq!(*sessions[0].1.lock().unwrap(), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn serve_acked_flushes_waiting_frame_and_rotation_restarts_encoder_session() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(64 * 1024);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = FakeEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            // Long tick interval so Ev::Tick cannot mask a broken Ev::Acked flush.
            Duration::from_secs(3600),
            move || *tick_clock.lock().unwrap(),
        )));

        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (kind, cfg_body, n0) = read_video_msg(&mut browser).await;
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));

        *clock.lock().unwrap() += Duration::from_millis(50);
        let mut total = (n0 + n1) as u64;
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        *clock.lock().unwrap() += Duration::from_millis(50);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        let (kind, body, n2) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (2, &[2][..]));
        total += n2 as u64;

        // Fall behind and hold frame 3; then catch up via Ev::Acked before REPORTS_STALE.
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(30), read_video_msg(&mut browser)).await.is_err());

        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        let (kind, body, n3) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("Ev::Acked immediately flushes waiting frame");
        assert_eq!((kind, body.as_slice()), (2, &[3][..]));
        total += n3 as u64;
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Rotating the screen (128x64) starts a new encoder session and emits a fresh config + keyframe.
        phone.write_all(&mjpeg::part(&fake_jpeg(128, 64, 4))).await.unwrap();
        let (kind, cfg_body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("rotated config delivered");
        assert_eq!(kind, 0);
        let cfg: serde_json::Value = serde_json::from_slice(&cfg_body).unwrap();
        assert_eq!((cfg["width"].as_u64(), cfg["height"].as_u64()), (Some(128), Some(64)));
        let (kind, body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("rotated keyframe delivered");
        assert_eq!((kind, body.as_slice()), (1, &[4][..]));

        let sessions = enc.sessions.lock().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].0, (64, 128));
        assert_eq!(sessions[1].0, (128, 64));
    }

    #[tokio::test]
    async fn serve_tick_restarts_encoder_for_keyframe_after_full_queue_drains() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        // Tiny browser pipe so pausing reads stalls `send_video` and fills `out_tx` (capacity QUEUE).
        let (client, mut browser) = tokio::io::duplex(8);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = FakeEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks,
            sub,
            client,
            Duration::from_millis(5),
            move || *tick_clock.lock().unwrap(),
        )));

        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (kind, _, _) =
            tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser)).await.expect("initial config");
        assert_eq!(kind, 0);
        let (kind, body, _) =
            tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser)).await.expect("initial keyframe");
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));

        // Stop reading from `browser` and push more than QUEUE + 2 frames one-by-one so `out_tx` overflows
        // and sets `need_key = true` while `RESTART_EVERY` has not yet elapsed.
        let mut pushed = 1usize;
        for tag in 2u8..=(QUEUE as u8 + 6) {
            phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, tag))).await.unwrap();
            let want = pushed + 1;
            for _ in 0..100 {
                if enc.sessions.lock().unwrap()[0].1.lock().unwrap().len() >= want {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            pushed = want;
        }
        assert_eq!(enc.sessions.lock().unwrap().len(), 1, "no restart before queue drains and RESTART_EVERY elapses");

        // Drain every queued delta frame from `browser` so `out_tx.capacity() == QUEUE`, then advance past RESTART_EVERY.
        while let Ok((kind, _, _)) = tokio::time::timeout(Duration::from_millis(50), read_video_msg(&mut browser)).await
        {
            assert_eq!(kind, 2, "only previously queued delta frames before restart");
        }
        *clock.lock().unwrap() += RESTART_EVERY + Duration::from_millis(10);

        let (kind, _, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("Ev::Tick restarts encoder after queue drains");
        assert_eq!(kind, 0, "restarted encoder emits a fresh config");
        let (kind, _, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("restarted encoder emits an immediate keyframe");
        assert_eq!(kind, 1);
        assert_eq!(enc.sessions.lock().unwrap().len(), 2);
    }

    #[test]
    fn flow_serialized_frames_do_not_inflate_jitter_and_span_smooths_rate_spikes() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut f = Flow::default();

        // 1. Small config message completes in one ACK interval: baseline RTT = 50 ms, allowance = 350 ms.
        f.sent(200, ms(0));
        f.ack(200, ms(50));
        assert_eq!(f.allowance(), Duration::from_millis(50) + SLACK);

        // 2. Large 22 KB frames over a steady 20 KB/s link take 1100 ms each and are observed partially confirmed
        //    across multiple 100 ms ACK intervals; their serialization times must not inflate `allowance()` into
        //    `MAX_JITTER`. A frame queued behind a partially-confirmed frame also inherits `serialized = true`.
        let mut now_ms = 100u64;
        let mut acked = 200u64;
        for _ in 0..4 {
            f.sent(22_000, ms(now_ms));
            for _ in 0..11 {
                now_ms += 100;
                acked += 2_000;
                f.ack(acked, ms(now_ms));
            }
        }
        // Queue a second frame both AFTER and BEFORE a partial ACK: both must be marked `serialized` so neither's
        // queueing delay pollutes `trips` when a later ACK completes multiple frames at once.
        f.sent(22_000, ms(now_ms));
        now_ms += 100;
        acked += 2_000;
        f.ack(acked, ms(now_ms));
        f.sent(4_000, ms(now_ms + 50));
        now_ms += 1_200;
        acked += 24_000;
        f.ack(acked, ms(now_ms));

        f.sent(22_000, ms(now_ms));
        f.sent(4_000, ms(now_ms + 10));
        now_ms += 100;
        acked += 2_000;
        f.ack(acked, ms(now_ms));
        now_ms += 1_200;
        acked += 24_000;
        f.ack(acked, ms(now_ms));
        assert_eq!(
            f.allowance(),
            Duration::from_millis(50) + SLACK,
            "bandwidth-serialized frames must not inflate RTT jitter allowance"
        );

        // 3. Steady 20 KB/s ACKs with one jittery chunk-boundary report (4096 B over 133 ms = 30.8 KB/s): measuring
        //    rate across `RATE_SPAN` prevents a single-ACK spike from letting `behind()` false-negative on 10 KB.
        now_ms += 100;
        f.sent(16_096, ms(now_ms));
        for _ in 0..6 {
            now_ms += 100;
            acked += 2_000;
            f.ack(acked, ms(now_ms));
        }
        now_ms += 133;
        acked += 4_096;
        f.ack(acked, ms(now_ms));
        assert_eq!(acked, f.sent);
        let max_rate = f.rates.iter().map(|(_, r)| *r).fold(0.0, f64::max);
        assert!(
            max_rate < 25_000.0,
            "single jittery ACK must not spike estimated rate above ~24 KB/s (got {max_rate:.0} B/s)"
        );
        now_ms += 10;
        f.sent(10_000, ms(now_ms));
        assert!(f.behind(ms(now_ms)), "10 KB in flight must trigger pacing on a 20 KB/s link");

        // 4. Drain and sit idle past `RATE_SPAN` (but well inside `RATE_WINDOW`): `Flow::sent` clears `ack_points`
        //    when resuming from empty `in_flight` so the idle silence does not dilute the next 100 KB/s burst.
        now_ms += 500;
        acked = f.sent;
        f.ack(acked, ms(now_ms));
        now_ms += RATE_SPAN.as_millis() as u64 + 1_000;
        f.sent(40_000, ms(now_ms));
        f.ack(acked + 10_000, ms(now_ms + 100));
        f.ack(acked + 20_000, ms(now_ms + 200));
        let resumed_rate = f.rates.iter().map(|(_, r)| *r).fold(0.0, f64::max);
        assert!(
            resumed_rate > 90_000.0,
            "resuming after idle > RATE_SPAN must not dilute rate with silence (got {resumed_rate:.0} B/s)"
        );
        // While `in_flight` is non-empty, a gap > RATE_SPAN before sending another frame must NOT clear `ack_points`.
        let points_before = f.ack_points.len();
        f.sent(2_000, ms(now_ms + 200 + RATE_SPAN.as_millis() as u64 + 100));
        assert_eq!(f.ack_points.len(), points_before, "non-empty in_flight must preserve ack_points");

        // 5. Genuine un-serialized Wi-Fi RTT jitter still expands `allowance()`, including when two frames are in
        //    flight and the first is confirmed exactly at `next.start == bytes` (must NOT mark the second serialized).
        let mut wifi = Flow::default();
        let mut wacked = 0u64;
        for i in 0..8u64 {
            let wt = i * 500;
            wifi.sent(5_000, ms(wt));
            wacked += 5_000;
            wifi.ack(wacked, ms(wt + 20));
        }
        let wt = 8 * 500;
        wifi.sent(5_000, ms(wt));
        wifi.sent(5_000, ms(wt + 10));
        wacked += 5_000;
        wifi.ack(wacked, ms(wt + 20)); // lands exactly on second frame's `start`
        wacked += 5_000;
        wifi.ack(wacked, ms(wt + 410)); // 400 ms RTT on second frame
        assert_eq!(wifi.allowance(), Duration::from_millis(400) + SLACK);
    }

    struct GatedSession {
        size: (u32, u32),
        rx: mpsc::UnboundedReceiver<Result<Packet, String>>,
        pushed: Arc<std::sync::Mutex<Vec<(u8, bool)>>>,
        push_notify: Arc<tokio::sync::Notify>,
    }

    impl EncoderSession for GatedSession {
        fn size(&self) -> (u32, u32) {
            self.size
        }

        fn index(&self) -> usize {
            0
        }

        fn push(&self, jpeg: Arc<Vec<u8>>) {
            let tag = *jpeg.last().unwrap_or(&0);
            self.pushed.lock().unwrap().push((tag, false));
            self.push_notify.notify_one();
        }

        fn push_flush(&self, jpeg: Arc<Vec<u8>>) {
            let tag = *jpeg.last().unwrap_or(&0);
            self.pushed.lock().unwrap().push((tag, true));
            self.push_notify.notify_one();
        }

        async fn next(&mut self) -> Option<Result<Packet, String>> {
            self.rx.recv().await
        }

        fn error(&self) -> String {
            "gated encoder ended".into()
        }
    }

    struct GatedSessionControl {
        size: (u32, u32),
        tx: mpsc::UnboundedSender<Result<Packet, String>>,
        pushed: Arc<std::sync::Mutex<Vec<(u8, bool)>>>,
        push_notify: Arc<tokio::sync::Notify>,
    }

    #[derive(Clone, Default)]
    struct GatedEncoders {
        sessions: Arc<std::sync::Mutex<Vec<GatedSessionControl>>>,
        started_notify: Arc<tokio::sync::Notify>,
        give_ups: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl EncoderFactory for GatedEncoders {
        type Session = GatedSession;

        fn start(&self, width: u32, height: u32, _qp: u8) -> Result<Self::Session, String> {
            let (tx, rx) = mpsc::unbounded_channel();
            let pushed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let push_notify = Arc::new(tokio::sync::Notify::new());
            self.sessions.lock().unwrap().push(GatedSessionControl {
                size: (width, height),
                tx,
                pushed: pushed.clone(),
                push_notify: push_notify.clone(),
            });
            self.started_notify.notify_one();
            Ok(GatedSession { size: (width, height), rx, pushed, push_notify })
        }

        fn label(&self) -> Option<&str> {
            Some("Gated")
        }

        async fn give_up(&self, index: usize) -> bool {
            self.give_ups.lock().unwrap().push(index);
            false
        }
    }

    async fn wait_for_pushes(
        pushed: &Arc<std::sync::Mutex<Vec<(u8, bool)>>>,
        notify: &Arc<tokio::sync::Notify>,
        want: usize,
    ) -> Vec<(u8, bool)> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = notify.notified();
                {
                    let log = pushed.lock().unwrap();
                    if log.len() >= want {
                        return log.clone();
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for encoder push")
    }

    #[tokio::test]
    async fn serve_catchup_flushes_immediately_and_holds_new_frames_until_encoded() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(64 * 1024);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = GatedEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(10),
            move || *tick_clock.lock().unwrap(),
        )));

        // 1. First frame goes through normal `push` (`flushed == false`).
        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (tx0, pushed0, notify0) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                if let Some(s) = enc.sessions.lock().unwrap().first() {
                    return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                }
                notified.await;
            }
        })
        .await
        .expect("first session started");
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 1).await, vec![(1, false)]);

        tx0.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx0.send(Ok(Packet::Frame { key: true, data: vec![1] })).unwrap();
        let (kind, cfg_body, n0) = read_video_msg(&mut browser).await;
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));

        *clock.lock().unwrap() += Duration::from_millis(50);
        let mut total = (n0 + n1) as u64;
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 2. Frame 2 goes through normal `push`; leave it un-acked past `allowance()` so the stream falls behind.
        *clock.lock().unwrap() += Duration::from_millis(50);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 2).await, vec![(1, false), (2, false)]);
        tx0.send(Ok(Packet::Frame { key: false, data: vec![2] })).unwrap();
        let (kind, body, n2) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (2, &[2][..]));
        total += n2 as u64;

        // 3. Frame 3 arrives while behind -> held in `waiting`, not pushed yet.
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false), (2, false)]);

        // 4. Ack catches up -> `Ev::Acked` pushes Frame 3 via `push_flush` (`flushed == true`).
        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 3).await, vec![(1, false), (2, false), (3, true)]);

        // 5. Before Frame 3's encoded packet arrives (`awaiting_encoded == true`), Frame 4 must stay in `waiting`
        //    instead of being double-pushed into the encoder while `flow.in_flight` is still empty — even if another
        //    ACK (`Ev::Acked`) or timer tick (`Ev::Tick`) arrives during the awaiting window.
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 4))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            *pushed0.lock().unwrap(),
            vec![(1, false), (2, false), (3, true)],
            "new frame must wait while catch-up frame is still awaiting encoded output"
        );
        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            *pushed0.lock().unwrap(),
            vec![(1, false), (2, false), (3, true)],
            "Ev::Acked must not double-push a waiting frame while awaiting_encoded is still true"
        );

        // 6. Release Frame 3 -> `awaiting_encoded` clears; once acked, Frame 4 flushes via `push_flush`.
        tx0.send(Ok(Packet::Frame { key: false, data: vec![3; 64] })).unwrap();
        let (kind, body, n3) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (2, &[3; 64][..]));
        total += n3 as u64;
        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 4).await, vec![(1, false), (2, false), (3, true), (4, true)]);

        // 7. While Frame 4 is still awaiting encoded output (`awaiting_encoded == true`), Frame 41 arrives and sets
        //    `waiting = true`; a subsequent rotation starts a fresh session, resets `awaiting_encoded`, pushes Frame 5
        //    directly, and MUST also clear `waiting = false` so later ticks do not re-push Frame 5 via `push_flush`.
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 41))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false), (2, false), (3, true), (4, true)]);
        phone.write_all(&mjpeg::part(&fake_jpeg(128, 64, 5))).await.unwrap();
        let (tx1, size1, pushed1, notify1) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                {
                    let sessions = enc.sessions.lock().unwrap();
                    if sessions.len() >= 2 {
                        let s = &sessions[1];
                        return (s.tx.clone(), s.size, s.pushed.clone(), s.push_notify.clone());
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("rotated session started");
        assert_eq!(size1, (128, 64));
        assert_eq!(wait_for_pushes(&pushed1, &notify1, 1).await, vec![(5, false)]);
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(
            *pushed1.lock().unwrap(),
            vec![(5, false)],
            "direct push on Ev::Frame must clear stale waiting so Ev::Tick does not re-push Frame 5"
        );
        tx1.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx1.send(Ok(Packet::Frame { key: true, data: vec![5] })).unwrap();
        let (kind, _, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("rotated config delivered");
        assert_eq!(kind, 0);
        let (kind, body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("rotated keyframe delivered");
        assert_eq!((kind, body.as_slice()), (1, &[5][..]));

        // 8. `Ev::Tick` stale-ack recovery also flushes via `push_flush` and sets `awaiting_encoded = true`,
        //    preventing both `Ev::Frame` and subsequent ticks from double-pushing before Frame 6 is encoded.
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(128, 64, 6))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pushed1.lock().unwrap(), vec![(5, false)]);
        *clock.lock().unwrap() += REPORTS_STALE + Duration::from_millis(100);
        assert_eq!(wait_for_pushes(&pushed1, &notify1, 2).await, vec![(5, false), (6, true)]);
        phone.write_all(&mjpeg::part(&fake_jpeg(128, 64, 7))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            *pushed1.lock().unwrap(),
            vec![(5, false), (6, true)],
            "Ev::Tick catch-up must hold newer frames until encoded output arrives"
        );

        // 9. Encoder termination while `awaiting_encoded == true` and `waiting == true` resets both flags on restart:
        //    Frame 7 is pushed once as `(7, false)` (not re-pushed by later ticks via `push_flush`), and Frame 8 is
        //    pushed immediately instead of staying stuck in `waiting`.
        tx1.send(Err("encoder hiccup".into())).unwrap();
        let (pushed2, notify2) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                {
                    let sessions = enc.sessions.lock().unwrap();
                    if sessions.len() >= 3 {
                        let s = &sessions[2];
                        return (s.pushed.clone(), s.push_notify.clone());
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("restarted session started");
        assert_eq!(wait_for_pushes(&pushed2, &notify2, 1).await, vec![(7, false)]);
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(
            *pushed2.lock().unwrap(),
            vec![(7, false)],
            "encoder restart on Ev::Packet(end) must clear stale waiting so Ev::Tick does not re-push Frame 7"
        );
        phone.write_all(&mjpeg::part(&fake_jpeg(128, 64, 8))).await.unwrap();
        assert_eq!(wait_for_pushes(&pushed2, &notify2, 2).await, vec![(7, false), (8, false)]);
    }

    #[tokio::test]
    async fn serve_tick_full_queue_restart_resets_awaiting_encoded() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        // Tiny browser pipe so pausing reads stalls `send_video` and fills `out_tx` (capacity QUEUE).
        let (client, mut browser) = tokio::io::duplex(8);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = GatedEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(5),
            move || *tick_clock.lock().unwrap(),
        )));

        // 1. Deliver initial config + keyframe and ACK them so `Flow` starts pacing (`allowance = 350 ms`).
        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (tx0, pushed0, notify0) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                if let Some(s) = enc.sessions.lock().unwrap().first() {
                    return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                }
                notified.await;
            }
        })
        .await
        .expect("first session started");
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 1).await, vec![(1, false)]);
        tx0.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx0.send(Ok(Packet::Frame { key: true, data: vec![1] })).unwrap();
        let (kind, cfg_body, n0) = read_video_msg(&mut browser).await;
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));
        *clock.lock().unwrap() += Duration::from_millis(50);
        let mut total = (n0 + n1) as u64;
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 2. Pause browser reads and emit > QUEUE + 1 delta frames to overflow `out_tx` and set `need_key = true`.
        for i in 0..(QUEUE + 4) {
            tx0.send(Ok(Packet::Frame { key: false, data: vec![i as u8; 64] })).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 3. Drain all buffered messages from `browser` so `out_tx.capacity() == QUEUE`, while elapsed time since
        //    start stays under `RESTART_EVERY` (1 s) so the keyframe restart has not fired yet.
        while let Ok((kind, _, n)) = tokio::time::timeout(Duration::from_millis(40), read_video_msg(&mut browser)).await
        {
            assert_eq!(kind, 2);
            total += n as u64;
        }
        assert_eq!(enc.sessions.lock().unwrap().len(), 1);

        // 4. Advance past `allowance` (but still < `RESTART_EVERY`), hold Frame 2 in `waiting`, then ACK all drained
        //    bytes so `Ev::Acked` pushes Frame 2 via `push_flush` and sets `awaiting_encoded = true` (do not emit
        //    Frame 2's packet on `tx0`). Then feed Frame 20 so `waiting = true` too when Step 5 restarts the encoder.
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false)]);
        assert!(acks.report(&stream_id, total));
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 2).await, vec![(1, false), (2, true)]);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 20))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false), (2, true)]);

        // 5. Advance past `RESTART_EVERY`: `Ev::Tick` restarts the encoder for a keyframe, pushes `last` (Frame 20),
        //    and MUST clear both `awaiting_encoded` and `waiting` so later ticks do not re-push Frame 20 and Frame 3
        //    is pushed right away before session 1 emits packets.
        *clock.lock().unwrap() += RESTART_EVERY;
        let (pushed1, notify1) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                {
                    let sessions = enc.sessions.lock().unwrap();
                    if sessions.len() >= 2 {
                        let s = &sessions[1];
                        return (s.pushed.clone(), s.push_notify.clone());
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("Ev::Tick restarted session for keyframe");
        assert_eq!(wait_for_pushes(&pushed1, &notify1, 1).await, vec![(20, false)]);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            *pushed1.lock().unwrap(),
            vec![(20, false)],
            "full-queue restart must clear stale waiting so Ev::Tick does not re-push Frame 20"
        );

        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        assert_eq!(
            wait_for_pushes(&pushed1, &notify1, 2).await,
            vec![(20, false), (3, false)],
            "full-queue restart must clear awaiting_encoded so subsequent frames are not held back"
        );
    }

    #[tokio::test]
    async fn serve_tick_full_queue_restart_skips_redundant_flush_on_old_session() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(8);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = GatedEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(5),
            move || *tick_clock.lock().unwrap(),
        )));

        // 1. Deliver initial config + keyframe and ACK them so `Flow` starts pacing (`allowance = 350 ms`).
        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (tx0, pushed0, notify0) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                if let Some(s) = enc.sessions.lock().unwrap().first() {
                    return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                }
                notified.await;
            }
        })
        .await
        .expect("first session started");
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 1).await, vec![(1, false)]);
        tx0.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx0.send(Ok(Packet::Frame { key: true, data: vec![1] })).unwrap();
        let (kind, cfg_body, n0) = read_video_msg(&mut browser).await;
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));
        *clock.lock().unwrap() += Duration::from_millis(50);
        assert!(acks.report(&stream_id, (n0 + n1) as u64));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 2. Overflow `out_tx` (`need_key = true`) and drain `browser` without ACKing the drained deltas, so
        //    `flow.behind` is true while `awaiting_encoded` stays false.
        for i in 0..(QUEUE + 4) {
            tx0.send(Ok(Packet::Frame { key: false, data: vec![i as u8; 64] })).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok((kind, _, _)) = tokio::time::timeout(Duration::from_millis(40), read_video_msg(&mut browser)).await
        {
            assert_eq!(kind, 2);
        }
        assert_eq!(enc.sessions.lock().unwrap().len(), 1);

        // 3. Hold Frame 2 in `waiting` while behind (`< RESTART_EVERY`).
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false)]);

        // 4. Advance past both `REPORTS_STALE` and `RESTART_EVERY` together: `Ev::Tick` must restart directly into
        //    session 1 with `(2, false)` without first sending a redundant `push_flush` to the dying session 0.
        *clock.lock().unwrap() += REPORTS_STALE.max(RESTART_EVERY) + Duration::from_millis(100);
        let (pushed1, notify1) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                {
                    let sessions = enc.sessions.lock().unwrap();
                    if sessions.len() >= 2 {
                        let s = &sessions[1];
                        return (s.pushed.clone(), s.push_notify.clone());
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("Ev::Tick restarted session for keyframe");
        assert_eq!(wait_for_pushes(&pushed1, &notify1, 1).await, vec![(2, false)]);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            *pushed0.lock().unwrap(),
            vec![(1, false)],
            "dying session must not receive a redundant push_flush on the tick that replaces it"
        );
        assert_eq!(
            *pushed1.lock().unwrap(),
            vec![(2, false)],
            "restarted session must not re-push Frame 2 on subsequent ticks"
        );
    }

    /// A catch-up frame the encoder drops (no packet ever comes) must not stall the encoder: once the wait is
    /// over the tick restarts it with the latest picture, so a changing source keeps reaching the page.
    #[tokio::test]
    async fn serve_restarts_the_encoder_when_a_catch_up_frame_is_never_encoded() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(64 * 1024);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = GatedEncoders::default();
        let _server = AbortOnDrop(tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(10),
            move || *tick_clock.lock().unwrap(),
        )));

        // Frame 1 and its encoded output; ACK it so `Flow` starts pacing.
        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (tx0, pushed0, notify0) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                if let Some(s) = enc.sessions.lock().unwrap().first() {
                    return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                }
                notified.await;
            }
        })
        .await
        .expect("first session started");
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 1).await, vec![(1, false)]);
        tx0.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx0.send(Ok(Packet::Frame { key: true, data: vec![1] })).unwrap();
        let (kind, cfg_body, n0) = read_video_msg(&mut browser).await;
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (kind, body, n1) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (1, &[1][..]));
        *clock.lock().unwrap() += Duration::from_millis(50);
        let mut total = (n0 + n1) as u64;
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Frame 2 is delivered but not ACKed, so frame 3 arrives while the page is behind and waits.
        *clock.lock().unwrap() += Duration::from_millis(50);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 2).await, vec![(1, false), (2, false)]);
        tx0.send(Ok(Packet::Frame { key: false, data: vec![2] })).unwrap();
        let (kind, body, n2) = read_video_msg(&mut browser).await;
        assert_eq!((kind, body.as_slice()), (2, &[2][..]));
        total += n2 as u64;
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pushed0.lock().unwrap(), vec![(1, false), (2, false)]);

        // The ACK catches up: `Ev::Acked` pushes frame 3 via `push_flush`, and this encoder drops it (no packet).
        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 3).await, vec![(1, false), (2, false), (3, true)]);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 4))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            *pushed0.lock().unwrap(),
            vec![(1, false), (2, false), (3, true)],
            "frame 4 waits while the dropped catch-up frame is still awaited"
        );

        // No output for ENCODE_WAIT: the tick restarts the encoder with the latest picture, frame 4.
        *clock.lock().unwrap() += ENCODE_WAIT;
        let (tx1, pushed1, notify1) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = enc.started_notify.notified();
                {
                    let sessions = enc.sessions.lock().unwrap();
                    if sessions.len() >= 2 {
                        let s = &sessions[1];
                        return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("a dropped catch-up frame must restart the encoder with the latest picture");
        assert_eq!(wait_for_pushes(&pushed1, &notify1, 1).await, vec![(4, false)]);
        tx1.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx1.send(Ok(Packet::Frame { key: true, data: vec![4] })).unwrap();
        let (kind, _, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("restarted session config delivered");
        assert_eq!(kind, 0);
        let (kind, body, _) = tokio::time::timeout(Duration::from_secs(2), read_video_msg(&mut browser))
            .await
            .expect("restarted session keyframe delivered");
        assert_eq!((kind, body.as_slice()), (1, &[4][..]));
    }

    /// A slow encoder taking >1s (but < ENCODE_WAIT) is not spuriously restarted, while an encoder that stalls on
    /// catch-up `TRIES` times in a row triggers `give_up` and exits cleanly instead of restarting forever.
    #[tokio::test]
    async fn serve_tolerates_slow_catch_up_and_gives_up_after_consecutive_stalls() {
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let tick_clock = clock.clone();
        let (mut phone, src) = tokio::io::duplex(64 * 1024);
        let (client, mut browser) = tokio::io::duplex(64 * 1024);
        let hub = hub::MjpegHub::default();
        let sub = hub.subscribe("A", || async { Ok(src) }).await.unwrap();
        let acks = Arc::new(Acks::default());
        let enc = GatedEncoders::default();
        let serve_task = tokio::spawn(serve_with(
            enc.clone(),
            28,
            acks.clone(),
            sub,
            client,
            Duration::from_millis(10),
            move || *tick_clock.lock().unwrap(),
        ));

        let wait_session = |idx: usize| {
            let enc = enc.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let notified = enc.started_notify.notified();
                        {
                            let sessions = enc.sessions.lock().unwrap();
                            if sessions.len() > idx {
                                let s = &sessions[idx];
                                return (s.tx.clone(), s.pushed.clone(), s.push_notify.clone());
                            }
                        }
                        notified.await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("session {idx} never started"))
            }
        };

        phone.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 1))).await.unwrap();
        let (tx0, pushed0, notify0) = wait_session(0).await;
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 1).await, vec![(1, false)]);
        tx0.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
        tx0.send(Ok(Packet::Frame { key: true, data: vec![1] })).unwrap();
        let (_, cfg_body, n0) = read_video_msg(&mut browser).await;
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap()["stream"].as_str().unwrap().to_owned();
        let (_, _, n1) = read_video_msg(&mut browser).await;
        let mut total = (n0 + n1) as u64;
        *clock.lock().unwrap() += Duration::from_millis(50);
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 1. Slow-but-working catch-up (1.5s, past old 1s limit but < 3s ENCODE_WAIT): must NOT restart session 0.
        *clock.lock().unwrap() += Duration::from_millis(50);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 2))).await.unwrap();
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 2).await.len(), 2);
        tx0.send(Ok(Packet::Frame { key: false, data: vec![2] })).unwrap();
        let (_, _, n2) = read_video_msg(&mut browser).await;
        total += n2 as u64;
        *clock.lock().unwrap() += Duration::from_millis(500);
        phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, 3))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        *clock.lock().unwrap() += Duration::from_millis(20);
        assert!(acks.report(&stream_id, total));
        assert_eq!(wait_for_pushes(&pushed0, &notify0, 3).await.last(), Some(&(3, true)));
        *clock.lock().unwrap() += Duration::from_millis(1500);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(enc.sessions.lock().unwrap().len(), 1, "a 1.5s encode must not trigger a spurious restart");
        tx0.send(Ok(Packet::Frame { key: false, data: vec![3] })).unwrap();
        let (_, body3, n3) = read_video_msg(&mut browser).await;
        assert_eq!(body3, vec![3]);
        total += n3 as u64;
        *clock.lock().unwrap() += Duration::from_millis(50);
        assert!(acks.report(&stream_id, total));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 2. Three consecutive catch-up stalls: sessions 0 -> 1 -> 2 restart, and stall #3 calls give_up(0) and exits.
        let mut cur_tx = tx0;
        let mut cur_pushed = pushed0;
        let mut cur_notify = notify0;
        let mut tag = 10u8;
        for stall in 0..TRIES {
            let before_len = cur_pushed.lock().unwrap().len();
            *clock.lock().unwrap() += Duration::from_millis(50);
            phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, tag))).await.unwrap();
            assert_eq!(wait_for_pushes(&cur_pushed, &cur_notify, before_len + 1).await.len(), before_len + 1);
            cur_tx.send(Ok(Packet::Frame { key: false, data: vec![tag] })).unwrap();
            let (_, _, n) = read_video_msg(&mut browser).await;
            total += n as u64;
            tag += 1;

            *clock.lock().unwrap() += Duration::from_millis(1500);
            phone.write_all(&mjpeg::part(&fake_jpeg(64, 128, tag))).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            *clock.lock().unwrap() += Duration::from_millis(20);
            assert!(acks.report(&stream_id, total));
            assert_eq!(wait_for_pushes(&cur_pushed, &cur_notify, before_len + 2).await.last(), Some(&(tag, true)));
            tag += 1;

            // Stall past ENCODE_WAIT without sending a packet.
            *clock.lock().unwrap() += ENCODE_WAIT;
            if stall + 1 < TRIES {
                let (ntx, npushed, nnotify) = wait_session(stall + 1).await;
                assert_eq!(wait_for_pushes(&npushed, &nnotify, 1).await.len(), 1);
                ntx.send(Ok(Packet::Config(vec![1, 0x64, 0, 0x28, 0xFF]))).unwrap();
                ntx.send(Ok(Packet::Frame { key: true, data: vec![tag - 1] })).unwrap();
                let (_, _, nc) = read_video_msg(&mut browser).await;
                let (_, _, nk) = read_video_msg(&mut browser).await;
                total += (nc + nk) as u64;
                *clock.lock().unwrap() += Duration::from_millis(50);
                assert!(acks.report(&stream_id, total));
                tokio::time::sleep(Duration::from_millis(20)).await;
                cur_tx = ntx;
                cur_pushed = npushed;
                cur_notify = nnotify;
            }
        }
        tokio::time::timeout(Duration::from_secs(2), serve_task)
            .await
            .expect("serve_with must stop after TRIES consecutive catch-up stalls when give_up returns false")
            .unwrap();
        assert_eq!(*enc.give_ups.lock().unwrap(), vec![0]);
        assert_eq!(enc.sessions.lock().unwrap().len(), TRIES);
    }
}
