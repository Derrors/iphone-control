//! The phone's own HEVC video as H.264 (`GET /video` when WDA's MJPEG isn't there: iOS 27 driven natively, or WDA
//! down), for pages that can't decode HEVC (Firefox, Chrome on most Linux). ffmpeg decodes the stream the daemon
//! hands on ([`super::device`]), cuts the padding off and encodes it with the encoder in use ([`Encoders`]); the
//! page gets the same messages as the H.264 picture of WDA's MJPEG (see the module docs), with `panel: true`: the
//! phone's framebuffer (portrait; landscape on some iPads), turned by the page from the interface's rotation.
//!
//! Multiple viewer tabs watching the same device and quality mode share one daemon screen stream and one ffmpeg
//! process through [`HevcHub`] / [`serve_subscriber`], while each subscriber keeps its own congestion control
//! (`Flow` / `Acks`) and drops to the next keyframe when behind without interrupting sibling tabs.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ictl_protocol::{SCREEN_KEYFRAME, ScreenMsg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, broadcast, mpsc};

use super::ffmpeg::FlvProcess;
use super::flv::Packet;
use super::{AbortOnDrop, Acks, Encoders, Flow, QUEUE, STREAM_IDLE, VideoSink, config_message, message, send_video};

/// The phone's frames waiting for ffmpeg; more and it can't keep up (a slow software encoder): start over from a
/// keyframe instead of falling further behind
const INPUT_QUEUE: usize = 32;
/// Largest message accepted from the daemon (a keyframe is well under 1 MB)
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// ffmpeg failing this many times in a row on one connection: fall back from GPU decode to CPU decode, then to the
/// next encoder, before ending the stream (the page falls back to MJPEG)
const TRIES: usize = 3;
/// A transcoder session that has emitted at least one frame and stayed alive this long (e.g. a still home screen
/// before a rotation/resolution change) is treated as healthy rather than a startup/short-lived crash.
const MIN_HEALTHY_AGE: Duration = Duration::from_secs(5);
/// A transcoder session that has emitted at least this many H.264 frames is treated as healthy even if the screen
/// rotates quickly before [`MIN_HEALTHY_AGE`].
const MIN_HEALTHY_FRAMES: u64 = 30;
/// Asking for a keyframe again while none came to start ffmpeg at
const ASK_EVERY: Duration = Duration::from_millis(500);
/// Broadcast buffer for subscribers sharing one transcoder ([`HevcHub`])
const HUB_BROADCAST: usize = 128;
/// Maximum frames/bytes buffered from the latest H.264 keyframe so newly joining tabs decode immediately
const MAX_GOP_FRAMES: usize = 180;
const MAX_GOP_BYTES: usize = 4 * 1024 * 1024;
/// Maximum GOP byte size replayed when a lagged subscriber catches up, avoiding a huge burst over slow links
const MAX_CATCHUP_GOP_BYTES: usize = 512 * 1024;

/// Transcoding pages at once, at most: each runs its own ffmpeg that decodes the phone's 60 fps HEVC and encodes it
/// again, a core or more apiece without a hardware decoder (and hardware encoders take only a few sessions)
pub const MAX_TRANSCODERS: usize = 4;

/// The places for transcoding pages ([`MAX_TRANSCODERS`]), shared by the viewer's connections
pub struct Slots {
    free: Arc<tokio::sync::Semaphore>,
    /// When "all taken" was last logged
    logged: Mutex<Option<Instant>>,
}

impl Default for Slots {
    fn default() -> Self {
        Self::new(MAX_TRANSCODERS)
    }
}

impl Slots {
    pub fn new(n: usize) -> Self {
        Self { free: Arc::new(tokio::sync::Semaphore::new(n)), logged: Mutex::new(None) }
    }

    /// A place for one page, held for as long as it watches; `None` when all are taken (logged once a minute)
    pub fn take(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let slot = self.free.clone().try_acquire_owned().ok();
        if slot.is_none() {
            let mut last = self.logged.lock().unwrap_or_else(|p| p.into_inner());
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                *last = Some(Instant::now());
                tracing::warn!(
                    "viewer: {MAX_TRANSCODERS} pages already get the phone's video transcoded to H.264; more get 503 until one closes"
                );
            }
        }
        slot
    }
}

/// Spawns the stdin writer task for raw Annex-B HEVC frames, appending [`super::hevc::AUD`] after every
/// frame so `ffmpeg`'s raw HEVC parser flushes the final frame immediately when the screen stops changing.
fn spawn_hevc_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut stdin: W,
) -> (mpsc::Sender<Vec<u8>>, tokio::task::JoinHandle<()>) {
    let (input, mut rx) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if super::hevc::write_frame(&mut stdin, &f).await.is_err() {
                return;
            }
        }
    });
    (input, writer)
}

/// One ffmpeg process: HEVC in, H.264 in FLV out
struct Transcoder {
    input: mpsc::Sender<Vec<u8>>,
    flv: FlvProcess,
}

impl Transcoder {
    fn spawn(ffmpeg: &Path, args: &[String]) -> Result<Self, String> {
        let (flv, input) = FlvProcess::spawn(ffmpeg, args, "ffmpeg (HEVC)", 4, spawn_hevc_writer)?;
        Ok(Self { input, flv })
    }

    async fn next(&mut self) -> Option<Result<Packet, String>> {
        self.flv.next().await
    }

    /// Why it ended
    fn error(&self) -> String {
        self.flv.error("ffmpeg ended")
    }
}

/// Asks the phone for a keyframe (through the daemon). False when the stream is gone
async fn ask<W: AsyncWrite + Unpin>(w: &mut W, asked: &mut Option<Instant>) -> bool {
    *asked = Some(Instant::now());
    w.write_all(&[SCREEN_KEYFRAME]).await.is_ok()
}

async fn next_packet(t: &mut Option<Transcoder>) -> Option<Result<Packet, String>> {
    match t {
        Some(t) => t.next().await,
        None => std::future::pending().await,
    }
}

/// Tracks whether a transcoder session survived long enough or produced enough frames to be considered healthy,
/// so rapid crash loops (even after emitting 1–N frames) trigger decoder/encoder fallback while rotation or
/// resolution-change restarts of a healthy session do not falsely degrade a hardware encoder.
#[derive(Default)]
struct CrashTracker {
    started: Option<Instant>,
    frames: u64,
    failures: usize,
}

impl CrashTracker {
    fn on_spawn(&mut self, now: Instant) {
        self.started = Some(now);
        self.frames = 0;
    }

    fn is_healthy(&self, now: Instant) -> bool {
        self.frames >= MIN_HEALTHY_FRAMES
            || (self.frames > 0 && self.started.is_some_and(|t| now.saturating_duration_since(t) >= MIN_HEALTHY_AGE))
    }

    fn on_frame(&mut self, now: Instant) {
        self.frames = self.frames.saturating_add(1);
        if self.is_healthy(now) {
            self.failures = 0;
        }
    }

    /// Records an unexpected transcoder exit and returns `true` once [`TRIES`] consecutive short-lived crashes
    /// have occurred and caller should fall back via [`next_encoder`].
    fn on_exit(&mut self, now: Instant) -> bool {
        let healthy = self.is_healthy(now);
        self.started = None;
        self.frames = 0;
        if healthy {
            self.failures = 0;
            false
        } else {
            self.failures += 1;
            self.failures >= TRIES
        }
    }

    fn reset_failures(&mut self) {
        self.failures = 0;
    }
}

/// The transcoder failed [`TRIES`] times in a row in short-lived sessions: first drop GPU HEVC decode to CPU HEVC
/// decode (keeping the hardware H.264 encoder); next, if ffmpeg `VideoToolbox` was standing in for
/// [`super::ffmpeg::Kind::Native`], degrade HEVC transcoding to `x264` across connections without disturbing
/// `Kind::Native` for WDA MJPEG; otherwise give up the indexed encoder ([`Encoders::give_up`]) for the next one.
/// False when none is left.
async fn next_encoder(enc: &Encoders, cmd: &mut super::ffmpeg::HevcCommand) -> bool {
    if cmd.hw_decode {
        tracing::debug!("HEVC GPU decode failed on {}, falling back to CPU HEVC decode", cmd.label);
        enc.give_up_hw_decode(cmd.encoder);
        if let Ok(c) = enc.hevc_command_for(cmd.points, cmd.qp, cmd.low, false) {
            *cmd = c;
            return true;
        }
    }
    if cmd.stand_in {
        // Degrade the VideoToolbox stand-in to x264 across connections (also returns `true` when another hub already
        // degraded it within cooldown). If `give_up_stand_in()` returns `false` because WDA MJPEG already moved
        // `current` off `Kind::Native` to an indexed encoder, re-query `hevc_command_for` and adopt it only when the
        // returned command is no longer a stand-in (preventing infinite retry loops).
        let degraded = enc.give_up_stand_in();
        if !degraded && enc.is_native_current() {
            return false;
        }
        return match enc.hevc_command_for(cmd.points, cmd.qp, cmd.low, true) {
            Ok(c) if !c.stand_in => {
                *cmd = c;
                true
            }
            _ => false,
        };
    }
    let Some(index) = cmd.encoder else { return false };
    if !enc.give_up(index).await {
        return false;
    }
    match enc.hevc_command_for(cmd.points, cmd.qp, cmd.low, true) {
        Ok(c) => {
            *cmd = c;
            true
        }
        Err(_) => false,
    }
}

/// Why subscribing to [`HevcHub`] failed before streaming started
#[derive(Debug)]
pub enum SubscribeError {
    /// No ffmpeg / working H.264 encoder (caller answers HTTP 404)
    NoEncoder(String),
    /// All [`MAX_TRANSCODERS`] shared transcoder slots are occupied by other devices/modes (caller answers HTTP 503)
    Busy,
    /// Opening the phone's screen stream from the daemon failed (caller answers HTTP 502)
    Stream(String),
}

#[derive(Clone)]
struct HubConfig {
    generation: u64,
    avcc: Arc<Vec<u8>>,
    size: (u32, u32),
    label: &'static str,
}

#[derive(Clone)]
enum HubEvent {
    Config(HubConfig),
    /// Pre-framed 5-byte viewer message (`[1|2, len_be32, payload...]`) shared across subscribers via O(1) `Bytes::clone`.
    Frame {
        key: bool,
        data: Bytes,
    },
    Ended,
}

#[derive(Default)]
struct GopBuffer {
    seq: u64,
    key_seq: u64,
    config: Option<HubConfig>,
    /// Recent `(seq, config)` pairs: a frame belongs to the config recorded at or before its sequence number.
    configs: Vec<(u64, HubConfig)>,
    frames: Vec<(bool, Bytes)>,
    bytes: usize,
    valid: bool,
}

struct GopSnapshot {
    seq: u64,
    key_seq: u64,
    config: Option<HubConfig>,
    frames: Vec<(bool, Bytes)>,
    valid: bool,
}

impl GopBuffer {
    fn snapshot(&self) -> GopSnapshot {
        GopSnapshot {
            seq: self.seq,
            key_seq: self.key_seq,
            config: self.config.clone(),
            frames: self.frames.clone(),
            valid: self.valid,
        }
    }

    fn record_config(&mut self, avcc: Vec<u8>, size: (u32, u32), label: &'static str) -> (u64, HubConfig) {
        self.seq += 1;
        let generation = self.config.as_ref().map_or(1, |c| c.generation + 1);
        let cfg = HubConfig { generation, avcc: Arc::new(avcc), size, label };
        self.config = Some(cfg.clone());
        self.configs.push((self.seq, cfg.clone()));
        if self.configs.len() > 4 {
            self.configs.remove(0);
        }
        self.frames.clear();
        self.bytes = 0;
        self.key_seq = 0;
        self.valid = false;
        (self.seq, cfg)
    }

    /// The decoder config that was in effect when the event with sequence `seq` was recorded.
    fn config_at(&self, seq: u64) -> Option<&HubConfig> {
        self.configs.iter().rev().find(|(at, _)| *at <= seq).map(|(_, cfg)| cfg)
    }

    fn record_frame(&mut self, key: bool, data: impl AsRef<[u8]>) -> (u64, Bytes) {
        self.seq += 1;
        let payload = data.as_ref();
        let payload_len = payload.len();
        let framed = message(if key { 1 } else { 2 }, payload);
        if key {
            self.frames.clear();
            self.bytes = payload_len;
            self.valid = self.bytes <= MAX_GOP_BYTES;
            if self.valid {
                self.key_seq = self.seq;
                self.frames.push((true, framed.clone()));
            } else {
                self.key_seq = 0;
            }
        } else if self.valid {
            if self.frames.len() < MAX_GOP_FRAMES && self.bytes + payload_len <= MAX_GOP_BYTES {
                self.bytes += payload_len;
                self.frames.push((false, framed.clone()));
            } else {
                self.frames.clear();
                self.bytes = 0;
                self.key_seq = 0;
                self.valid = false;
            }
        }
        (self.seq, framed)
    }
}

struct SharedHevc {
    tx: broadcast::Sender<(u64, HubEvent)>,
    gop: Arc<Mutex<GopBuffer>>,
    alive: Arc<AtomicBool>,
    /// Signaled when a sole subscriber falls behind and wants a fresh keyframe promptly.
    wake_key: Arc<Notify>,
    _slot: tokio::sync::OwnedSemaphorePermit,
    _pump: AbortOnDrop,
}

type HevcKey = (String, bool);
type HevcSlot = Arc<tokio::sync::Mutex<Weak<SharedHevc>>>;

/// Shared HEVC-to-H.264 transcoders keyed by `(UDID, low_bandwidth)`: multiple viewer tabs watching the same phone
/// share one daemon `ScreenStream`, one `Slots` permit, and one `ffmpeg` process, while each tab keeps its own
/// congestion control (`Flow` / `Acks`) and drops to the next keyframe without interrupting sibling tabs.
#[derive(Default)]
pub struct HevcHub {
    streams: Mutex<HashMap<HevcKey, HevcSlot>>,
}

/// One viewer tab's subscription to a shared HEVC-to-H.264 stream.
pub struct HevcSubscription {
    shared: Arc<SharedHevc>,
    rx: broadcast::Receiver<(u64, HubEvent)>,
    snap: GopSnapshot,
}

impl HevcHub {
    /// Subscribes to the shared transcoder for `(udid, low)`, starting one with `open` if none is live yet.
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe<R, W, F, Fut>(
        &self,
        udid: &str,
        low: bool,
        enc: Arc<Encoders>,
        points: Option<(f64, f64)>,
        qp: u8,
        slots: &Slots,
        open: F,
    ) -> Result<HevcSubscription, SubscribeError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(R, W), String>>,
    {
        let key = (udid.to_ascii_uppercase(), low);
        let entry = {
            let mut streams = self.streams.lock().unwrap_or_else(|p| p.into_inner());
            streams.retain(|_, s| Arc::strong_count(s) > 1 || s.try_lock().map_or(true, |w| w.strong_count() > 0));
            streams.entry(key).or_default().clone()
        };
        let mut current = entry.lock().await;
        let shared = match current.upgrade().filter(|s| s.alive.load(Ordering::Acquire)) {
            Some(s) => s,
            None => {
                // Validate ffmpeg / encoder availability before claiming a slot or opening the phone's screen stream.
                let cmd = enc.hevc_command_for(points, qp, low, true).map_err(SubscribeError::NoEncoder)?;
                let slot = slots.take().ok_or(SubscribeError::Busy)?;
                let (src, daemon_w) = open().await.map_err(SubscribeError::Stream)?;
                let (tx, _) = broadcast::channel(HUB_BROADCAST);
                let gop = Arc::new(Mutex::new(GopBuffer::default()));
                let alive = Arc::new(AtomicBool::new(true));
                let wake_key = Arc::new(Notify::new());
                let pump = tokio::spawn(run_shared_transcoder(
                    enc,
                    cmd,
                    src,
                    daemon_w,
                    tx.clone(),
                    gop.clone(),
                    alive.clone(),
                    wake_key.clone(),
                ));
                let s = Arc::new(SharedHevc { tx, gop, alive, wake_key, _slot: slot, _pump: AbortOnDrop(pump) });
                *current = Arc::downgrade(&s);
                s
            }
        };
        // Subscribe under the GOP lock so `snap.seq` and `rx` have zero gap or reordering.
        let (rx, snap) = {
            let gop = shared.gop.lock().unwrap_or_else(|p| p.into_inner());
            (shared.tx.subscribe(), gop.snapshot())
        };
        Ok(HevcSubscription { shared, rx, snap })
    }
}

struct AliveGuard {
    alive: Arc<AtomicBool>,
    tx: broadcast::Sender<(u64, HubEvent)>,
}
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.tx.send((u64::MAX, HubEvent::Ended));
    }
}

/// Encoded H.264 pixel dimensions reported in `config_message`: parsed from the `avcC`'s SPS (reflecting any crop
/// and downscale applied by ffmpeg), falling back to logical `points` or `(0, 0)` only when the SPS cannot be read.
fn config_size(avcc: &[u8], points: Option<(f64, f64)>) -> (u32, u32) {
    super::sps::coded_size(avcc).unwrap_or_else(|| points.map_or((0, 0), |(w, h)| (w.min(h) as u32, w.max(h) as u32)))
}

#[allow(clippy::too_many_arguments)]
async fn run_shared_transcoder<R, W>(
    enc: Arc<Encoders>,
    mut cmd: super::ffmpeg::HevcCommand,
    mut src: R,
    mut daemon_w: W,
    tx: broadcast::Sender<(u64, HubEvent)>,
    gop: Arc<Mutex<GopBuffer>>,
    alive: Arc<AtomicBool>,
    wake_key: Arc<Notify>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let _alive = AliveGuard { alive, tx: tx.clone() };
    let (msg_tx, mut msgs) = mpsc::channel::<(u8, Vec<u8>)>(8);
    let _reader = AbortOnDrop(tokio::spawn(async move {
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
    }));

    let mut session: Option<Transcoder> = None;
    let mut tracker = CrashTracker::default();
    let mut asked: Option<Instant> = None;
    let mut wake_pending = false;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            m = msgs.recv() => {
                let Some((kind, body)) = m else { return };
                let key = match ScreenMsg::from_byte(kind) {
                    Some(ScreenMsg::Key) => true,
                    Some(ScreenMsg::Delta) => false,
                    _ => continue,
                };
                if session.is_none() {
                    if !key {
                        continue;
                    }
                    match Transcoder::spawn(&cmd.ffmpeg, &cmd.args) {
                        Ok(t) => {
                            session = Some(t);
                            tracker.on_spawn(Instant::now());
                        }
                        Err(e) => {
                            tracing::debug!("{e}");
                            return;
                        }
                    }
                }
                let Some(t) = &session else { continue };
                match t.input.try_send(body) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        session = None;
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        let why = session.take().as_ref().map(Transcoder::error).unwrap_or_default();
                        tracing::debug!("HEVC to H.264 ended: {why}");
                        if tracker.on_exit(Instant::now()) {
                            if !next_encoder(&enc, &mut cmd).await {
                                return;
                            }
                            tracker.reset_failures();
                        }
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                }
            }
            p = next_packet(&mut session) => match p {
                Some(Ok(Packet::Config(avcc))) => {
                    let size = config_size(&avcc, cmd.points);
                    let (seq, cfg) = gop.lock().unwrap_or_else(|p| p.into_inner()).record_config(avcc, size, cmd.label);
                    let _ = tx.send((seq, HubEvent::Config(cfg)));
                }
                Some(Ok(Packet::Frame { key, data })) => {
                    tracker.on_frame(Instant::now());
                    if key {
                        // A keyframe from the running session already answers a pending wake.
                        wake_pending = false;
                    }
                    let (seq, data) = gop.lock().unwrap_or_else(|p| p.into_inner()).record_frame(key, data);
                    let _ = tx.send((seq, HubEvent::Frame { key, data }));
                }
                end => {
                    let why = match end {
                        Some(Err(e)) => e,
                        _ => session.as_ref().map(Transcoder::error).unwrap_or_default(),
                    };
                    tracing::debug!("HEVC to H.264 ended: {why}");
                    session = None;
                    if tracker.on_exit(Instant::now()) {
                        if !next_encoder(&enc, &mut cmd).await {
                            return;
                        }
                        tracker.reset_failures();
                    }
                    if !ask(&mut daemon_w, &mut asked).await {
                        return;
                    }
                }
            },
            _ = wake_key.notified() => {
                // Only restart ffmpeg when this subscriber is alone; with sibling tabs active, let them keep the
                // shared stream running smoothly and let the lagging tab resume on the next GOP keyframe.
                if tx.receiver_count() <= 1 {
                    if asked.is_none_or(|t| t.elapsed() >= ASK_EVERY) {
                        wake_pending = false;
                        session = None;
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    } else {
                        // The request cooldown has not expired: keep the wake for the pump timer.
                        wake_pending = true;
                    }
                }
            }
            _ = tick.tick() => {
                if wake_pending {
                    // A wake queued during the cooldown still restarts ffmpeg once it expires, even while the
                    // running session emits nothing; recheck that this subscriber is still alone.
                    if tx.receiver_count() > 1 {
                        wake_pending = false;
                    } else if asked.is_none_or(|t| t.elapsed() >= ASK_EVERY) {
                        wake_pending = false;
                        session = None;
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                }
                if !wake_pending
                    && session.is_none()
                    && asked.is_none_or(|t| t.elapsed() >= ASK_EVERY)
                    && !ask(&mut daemon_w, &mut asked).await
                {
                    return;
                }
            }
        }
    }
}

/// Outcome of replaying a buffered GOP snapshot to a subscriber.
enum ReplayOutcome {
    /// Emitted config (if newer) and replayed all buffered GOP frames.
    Replayed,
    /// No GOP frames were replayed (config was missing/malformed or the snapshot held no valid GOP).
    NoFrames,
    /// Subscriber fell behind or exceeded the replay deadline before finishing all frames.
    FellBehind,
    /// Output writer or ack channel closed.
    Closed,
}

/// Emits the snapshot's decoder config when newer than `sent_config_gen`, then replays all frames in
/// `snap.frames` paced by `out_tx` capacity, client acks, and a bounded deadline.
///
/// Returns [`ReplayOutcome::NoFrames`] without replaying any frames when the snapshot has no valid decoder config
/// (including malformed `avcc` that fails [`config_message`]) or has no valid buffered GOP.
async fn replay_gop(
    snap: &GopSnapshot,
    ack_id: &str,
    out_tx: &mpsc::Sender<Bytes>,
    acked: &mut tokio::sync::watch::Receiver<u64>,
    flow: &mut Flow,
    sent_config_gen: &mut u64,
) -> ReplayOutcome {
    let Some(cfg) = &snap.config else {
        return ReplayOutcome::NoFrames;
    };
    if cfg.generation != *sent_config_gen {
        let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, ack_id, true) else {
            return ReplayOutcome::NoFrames;
        };
        flow.sent(m.len(), Instant::now());
        if out_tx.send(m).await.is_err() {
            return ReplayOutcome::Closed;
        }
        *sent_config_gen = cfg.generation;
    }
    if !snap.valid || snap.frames.is_empty() {
        return ReplayOutcome::NoFrames;
    }
    let replay_deadline = Instant::now() + Duration::from_secs(2);
    for (_, frame) in &snap.frames {
        let len = frame.len();
        let mut msg = Some(frame.clone());
        loop {
            let now = Instant::now();
            if acked.has_changed().unwrap_or(false) {
                flow.ack(*acked.borrow_and_update(), now);
            }
            if flow.behind(now) {
                return ReplayOutcome::FellBehind;
            }
            let Some(rem) = replay_deadline.checked_duration_since(now) else {
                return ReplayOutcome::FellBehind;
            };
            let reserved = tokio::select! {
                biased;
                r = acked.changed() => {
                    if r.is_err() {
                        return ReplayOutcome::Closed;
                    }
                    flow.ack(*acked.borrow_and_update(), Instant::now());
                    continue;
                }
                p = tokio::time::timeout(rem, out_tx.reserve()) => p,
            };
            match reserved {
                Ok(Ok(permit)) => {
                    permit.send(msg.take().expect("replay message pending"));
                    flow.sent(len, Instant::now());
                    break;
                }
                Ok(Err(_)) => return ReplayOutcome::Closed,
                Err(_) => return ReplayOutcome::FellBehind,
            }
        }
    }
    ReplayOutcome::Replayed
}

/// Streams a shared HEVC-to-H.264 subscription (`sub`) to one viewer page (`client`) with independent congestion
/// control (`acks` / `Flow`). A slow tab drops frames while behind, then recovers on catchup by replaying the shared
/// GOP buffer when small enough (or waiting for / waking a fresh keyframe) without disrupting sibling tabs.
pub async fn serve_subscriber(sub: HevcSubscription, acks: Arc<Acks>, client: impl VideoSink) {
    let HevcSubscription { shared, mut rx, snap } = sub;
    let (ack_guard, mut acked) = acks.register();
    let mut flow = Flow::default();

    let (out_tx, out_rx) = mpsc::channel(QUEUE);
    let _writer = AbortOnDrop(tokio::spawn(send_video(client, out_rx, STREAM_IDLE)));

    let mut last_seq = snap.seq;
    let mut sent_config_gen: u64 = 0;
    let mut need_key = true;
    let mut lagged = false;
    let mut wake_on_catchup = false;
    // Keyframe sequence of the last GOP attempted during lag catchup; avoids re-replaying the same GOP in a loop if
    // a slow subscriber keeps falling behind during replay, and resets once a live frame is successfully sent.
    let mut attempted_catchup_key_seq: Option<u64> = None;

    if snap.config.is_some() {
        match replay_gop(&snap, &ack_guard.id, &out_tx, &mut acked, &mut flow, &mut sent_config_gen).await {
            ReplayOutcome::Closed => return,
            ReplayOutcome::Replayed => need_key = false,
            ReplayOutcome::NoFrames => {}
            ReplayOutcome::FellBehind => {
                need_key = true;
                lagged = true;
                wake_on_catchup = true;
            }
        }
    }

    if !shared.alive.load(Ordering::Acquire) {
        return;
    }

    let mut recovery_tick = tokio::time::interval(Duration::from_millis(250));
    recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let mut try_catchup = false;
        tokio::select! {
            _ = out_tx.closed() => return,
            ev = rx.recv() => match ev {
                Ok((_, HubEvent::Ended)) => return,
                Ok((seq, ev)) => {
                    if seq <= last_seq {
                        continue;
                    }
                    last_seq = seq;
                    match ev {
                        HubEvent::Ended => return,
                        HubEvent::Config(cfg) => {
                            if let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, &ack_guard.id, true) {
                                flow.sent(m.len(), Instant::now());
                                if out_tx.send(m).await.is_err() {
                                    return;
                                }
                                sent_config_gen = cfg.generation;
                            }
                        }
                        HubEvent::Frame { key, data } => {
                            let now = Instant::now();
                            if need_key {
                                if !key {
                                    continue;
                                }
                                // Only enforce empty-queue / not-behind gating when recovering from lag; initial
                                // sync must not drop the first keyframe because `Config` just occupied one slot.
                                if lagged && (flow.behind(now) || out_tx.capacity() < QUEUE) {
                                    continue;
                                }
                                // Emit the config this keyframe was encoded with, not a newer one from a restarted
                                // encoder: decoding it under another SPS/PPS fails. A superseded one is skipped.
                                let cfg_at = shared.gop.lock().unwrap_or_else(|p| p.into_inner()).config_at(seq).cloned();
                                match cfg_at {
                                    Some(cfg) if cfg.generation != sent_config_gen => {
                                        if cfg.generation < sent_config_gen {
                                            continue;
                                        }
                                        let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, &ack_guard.id, true)
                                        else {
                                            continue;
                                        };
                                        flow.sent(m.len(), Instant::now());
                                        if out_tx.send(m).await.is_err() {
                                            return;
                                        }
                                        sent_config_gen = cfg.generation;
                                    }
                                    Some(_) => {}
                                    None if sent_config_gen == 0 => continue,
                                    None => {}
                                }
                                need_key = false;
                                lagged = false;
                                wake_on_catchup = false;
                                attempted_catchup_key_seq = None;
                            } else if flow.behind(now) {
                                need_key = true;
                                lagged = true;
                                wake_on_catchup = true;
                                continue;
                            }
                            let len = data.len();
                            match out_tx.try_send(data) {
                                Ok(()) => {
                                    flow.sent(len, now);
                                    attempted_catchup_key_seq = None;
                                }
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    need_key = true;
                                    lagged = true;
                                    wake_on_catchup = true;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => return,
                            }
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !shared.alive.load(Ordering::Acquire) {
                        return;
                    }
                    need_key = true;
                    lagged = true;
                    wake_on_catchup = true;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            r = acked.changed() => {
                if r.is_err() {
                    return;
                }
                flow.ack(*acked.borrow_and_update(), Instant::now());
                try_catchup = true;
            }
            _ = recovery_tick.tick() => {
                try_catchup = true;
            }
        }

        if try_catchup && (lagged || wake_on_catchup) && !flow.behind(Instant::now()) && out_tx.capacity() == QUEUE {
            let maybe_replay = if need_key {
                let gop = shared.gop.lock().unwrap_or_else(|p| p.into_inner());
                let can_replay = gop.valid
                    && !gop.frames.is_empty()
                    && gop.bytes <= MAX_CATCHUP_GOP_BYTES
                    && gop.key_seq != 0
                    && attempted_catchup_key_seq != Some(gop.key_seq);
                // Two-half race defense against the producer (`record_frame` under GOP lock, then `tx.send`):
                // 1. Subscribing under the GOP lock before replacing `rx` eliminates the "subscribed after send" gap
                //    (and keeps `receiver_count()` from dipping transiently to zero).
                // 2. Setting `last_seq = snap.seq` below deduplicates the symmetric "subscribed before send" overlap
                //    where a frame already included in `snap` is broadcast to `new_rx` afterwards.
                can_replay.then(|| (shared.tx.subscribe(), gop.snapshot()))
            } else {
                None
            };
            if let Some((new_rx, snap)) = maybe_replay {
                rx = new_rx;
                attempted_catchup_key_seq = Some(snap.key_seq);
                last_seq = snap.seq;
                match replay_gop(&snap, &ack_guard.id, &out_tx, &mut acked, &mut flow, &mut sent_config_gen).await {
                    ReplayOutcome::Closed => return,
                    ReplayOutcome::Replayed => {
                        need_key = false;
                        lagged = false;
                        wake_on_catchup = false;
                    }
                    ReplayOutcome::NoFrames => {
                        need_key = true;
                        lagged = false;
                        if wake_on_catchup && shared.tx.receiver_count() <= 1 {
                            wake_on_catchup = false;
                            shared.wake_key.notify_one();
                        }
                    }
                    ReplayOutcome::FellBehind => {
                        need_key = true;
                        lagged = true;
                        wake_on_catchup = true;
                    }
                }
                if !shared.alive.load(Ordering::Acquire) {
                    return;
                }
            } else {
                lagged = false;
                if wake_on_catchup && shared.tx.receiver_count() <= 1 {
                    wake_on_catchup = false;
                    shared.wake_key.notify_one();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn transcoding_pages_are_limited_and_their_places_come_back() {
        let slots = Slots::new(2);
        let (a, b) = (slots.take().unwrap(), slots.take().unwrap());
        assert!(slots.take().is_none(), "all taken");
        drop(a);
        let c = slots.take().expect("a page left: its place is free");
        assert!(slots.take().is_none());
        drop((b, c));
    }

    #[test]
    fn gop_buffer_replays_current_gop_and_resets_on_new_keyframe_or_overflow() {
        let mut g = GopBuffer::default();
        let (s1, cfg) = g.record_config(vec![1, 2, 3], (430, 932), "x264");
        assert_eq!((s1, cfg.generation), (1, 1));
        assert!(!g.snapshot().valid);
        g.record_frame(false, vec![9]);
        assert!(!g.snapshot().valid, "delta before keyframe is not replayable");
        g.record_frame(true, vec![10, 11]);
        g.record_frame(false, vec![12]);
        let snap = g.snapshot();
        assert!(snap.valid);
        assert_eq!(snap.frames.len(), 2);
        assert!(snap.frames[0].0 && !snap.frames[1].0);
        // New keyframe replaces previous GOP.
        g.record_frame(true, vec![20]);
        let snap2 = g.snapshot();
        assert!(snap2.valid && snap2.frames.len() == 1 && snap2.frames[0].1.as_ref() == [1, 0, 0, 0, 1, 20]);
        // Exact MAX_GOP_BYTES payload still fits (header bytes are not double-counted against payload cap).
        g.record_frame(true, vec![0x7f; MAX_GOP_BYTES]);
        assert!(g.snapshot().valid, "exact MAX_GOP_BYTES payload keyframe must remain replayable");
        // Oversized delta invalidates replay buffer to keep memory bounded.
        g.record_frame(false, vec![0; MAX_GOP_BYTES + 1]);
        let snap3 = g.snapshot();
        assert!(!snap3.valid && snap3.frames.is_empty());
    }

    /// P-2: `GopBuffer` pre-frames `Bytes` once at the producer so GOP replay, broadcast delivery, and multiple
    /// `VideoSink` subscribers share the exact same underlying buffer allocation without re-framing or copying.
    #[tokio::test]
    async fn gop_buffer_pre_frames_bytes_for_zero_copy_shared_broadcast() {
        struct CaptureSink(Arc<Mutex<Vec<Bytes>>>);
        impl VideoSink for CaptureSink {
            async fn run(self, mut messages: mpsc::Receiver<Bytes>, _idle: Duration) {
                while let Some(msg) = messages.recv().await {
                    self.0.lock().unwrap().push(msg);
                }
            }
        }

        let (tx, _) = broadcast::channel(HUB_BROADCAST);
        let gop = Arc::new(Mutex::new(GopBuffer::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let wake_key = Arc::new(Notify::new());
        let slots = Slots::new(1);
        let slot = slots.take().unwrap();
        let pump = AbortOnDrop(tokio::spawn(std::future::pending::<()>()));
        let shared = Arc::new(SharedHevc {
            tx: tx.clone(),
            gop: gop.clone(),
            alive: alive.clone(),
            wake_key,
            _slot: slot,
            _pump: pump,
        });

        let (seq_k, key_bytes) = {
            let mut g = gop.lock().unwrap();
            let _ = g.record_config(vec![1, 0x64, 0, 0x28, 0xff], (430, 932), "x264");
            g.record_frame(true, vec![0xaa, 0xbb, 0xcc])
        };
        assert_eq!(key_bytes, message(1, &[0xaa, 0xbb, 0xcc]));
        let key_ptr = key_bytes.as_ptr();

        // Two subscribers subscribe after keyframe (GOP replay) and then receive a live broadcast delta.
        let sub1 = {
            let g = gop.lock().unwrap();
            HevcSubscription { shared: shared.clone(), rx: tx.subscribe(), snap: g.snapshot() }
        };
        let sub2 = {
            let g = gop.lock().unwrap();
            HevcSubscription { shared: shared.clone(), rx: tx.subscribe(), snap: g.snapshot() }
        };
        let acks = Arc::new(Acks::default());
        let cap1 = Arc::new(Mutex::new(Vec::new()));
        let cap2 = Arc::new(Mutex::new(Vec::new()));
        let t1 = tokio::spawn(serve_subscriber(sub1, acks.clone(), CaptureSink(cap1.clone())));
        let t2 = tokio::spawn(serve_subscriber(sub2, acks.clone(), CaptureSink(cap2.clone())));

        let (seq_d, delta_bytes) = gop.lock().unwrap().record_frame(false, vec![0x11, 0x22]);
        assert!(seq_d > seq_k);
        assert_eq!(delta_bytes, message(2, &[0x11, 0x22]));
        let delta_ptr = delta_bytes.as_ptr();
        let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: delta_bytes.clone() }));

        tokio::time::timeout(Duration::from_secs(2), async {
            while cap1.lock().unwrap().len() < 3 || cap2.lock().unwrap().len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both subscribers must receive config, replayed keyframe, and live delta");

        alive.store(false, Ordering::Release);
        let _ = tx.send((u64::MAX, HubEvent::Ended));
        t1.await.unwrap();
        t2.await.unwrap();

        for (label, cap) in [("sub1", cap1), ("sub2", cap2)] {
            let got = cap.lock().unwrap();
            assert_eq!(got.len(), 3, "{label}");
            assert_eq!(got[0][0], 0, "{label} config message");
            assert_eq!(got[1], key_bytes, "{label} replayed keyframe bytes");
            assert_eq!(got[2], delta_bytes, "{label} live delta bytes");
            assert_eq!(got[1].as_ptr(), key_ptr, "{label} replayed keyframe must be zero-copy");
            assert_eq!(got[2].as_ptr(), delta_ptr, "{label} live delta must be zero-copy");
        }
    }

    #[tokio::test]
    async fn hevc_hub_shares_one_slot_and_stream_per_device_and_mode() {
        let enc = Encoders::dummy_x264_for_test();
        let hub = HevcHub::default();
        let slots = Slots::new(1);
        let opened = Arc::new(AtomicUsize::new(0));
        let (phone_w1, daemon_r1) = tokio::io::duplex(4096);
        let (daemon_w1, _phone_r1) = tokio::io::duplex(4096);
        let pair1 = Mutex::new(Some((daemon_r1, daemon_w1)));

        let open1 = || {
            let opened = opened.clone();
            let p = pair1.lock().unwrap().take();
            async move {
                opened.fetch_add(1, Ordering::SeqCst);
                p.ok_or_else(|| "opened twice".into())
            }
        };
        let sub1 = hub.subscribe("udid-a", false, enc.clone(), None, 20, &slots, open1).await.unwrap();
        // Second tab (case-insensitive UDID, same `low`) reuses the same shared stream & single slot!
        let sub2 = hub
            .subscribe("UDID-A", false, enc.clone(), None, 20, &slots, || async {
                opened.fetch_add(1, Ordering::SeqCst);
                Err::<(tokio::io::DuplexStream, tokio::io::DuplexStream), _>("must not reopen".into())
            })
            .await
            .unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        // A different mode (`low = true`) needs a second slot -> Busy when Slots::new(1) is full.
        let busy = hub
            .subscribe("UDID-A", true, enc.clone(), None, 26, &slots, || async {
                Ok::<_, String>((tokio::io::duplex(64).0, tokio::io::duplex(64).1))
            })
            .await;
        assert!(matches!(busy, Err(SubscribeError::Busy)));

        // Closing the upstream phone stream terminates active subscribers cleanly rather than hanging.
        let acks = Arc::new(Acks::default());
        let (client_side, server_side) = tokio::io::duplex(4096);
        let serve_task = tokio::spawn(serve_subscriber(sub2, acks, server_side));
        drop(phone_w1);
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
        drop(client_side);

        // Dropping the remaining subscriber releases the slot so another device/mode can subscribe.
        drop(sub1);
        let (phone_w2, daemon_r2) = tokio::io::duplex(4096);
        let (daemon_w2, _phone_r2) = tokio::io::duplex(4096);
        let _sub3 = hub
            .subscribe("UDID-B", true, enc, None, 26, &slots, || async move { Ok((daemon_r2, daemon_w2)) })
            .await
            .unwrap();
        drop(phone_w2);
    }

    async fn read_msg(r: &mut tokio::io::DuplexStream) -> Option<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        if r.read_exact(&mut head).await.is_err() {
            return None;
        }
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload).await.ok()?;
        Some((head[0], payload))
    }

    fn make_test_shared() -> (Arc<SharedHevc>, broadcast::Sender<(u64, HubEvent)>) {
        let (tx, _) = broadcast::channel(HUB_BROADCAST);
        let slots = Slots::new(1);
        let slot = slots.take().unwrap();
        let shared = Arc::new(SharedHevc {
            tx: tx.clone(),
            gop: Arc::new(Mutex::new(GopBuffer::default())),
            alive: Arc::new(AtomicBool::new(true)),
            wake_key: Arc::new(Notify::new()),
            _slot: slot,
            _pump: AbortOnDrop(tokio::spawn(std::future::pending())),
        });
        (shared, tx)
    }

    #[tokio::test]
    async fn serve_subscriber_delivers_first_keyframe_immediately_after_config() {
        let (shared, tx) = make_test_shared();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        // Emit Config and the first keyframe back-to-back without yielding; the keyframe must NOT be dropped
        // just because Config momentarily occupies one slot in `out_tx`.
        let (s1, cfg) = shared.gop.lock().unwrap().record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
        let (s2, key) = shared.gop.lock().unwrap().record_frame(true, vec![0xaa, 0xbb, 0xcc]);
        let _ = tx.send((s1, HubEvent::Config(cfg)));
        let _ = tx.send((s2, HubEvent::Frame { key: true, data: key }));

        let m1 = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        let m2 = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(m1.0, 0, "first message must be config");
        let config: serde_json::Value = serde_json::from_slice(&m1.1).unwrap();
        assert_eq!(config["panel"], true, "the page turns the phone's framebuffer, not WDA's pictures");
        assert_eq!(m2, (1, vec![0xaa, 0xbb, 0xcc]), "first keyframe after config must not be dropped");

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((s2 + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_subscriber_replays_full_gop_larger_than_queue_and_wakes_key_after_catchup() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0u8; 4]);
            for i in 1u8..20 {
                g.record_frame(false, vec![i; 4]);
            }
        }
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        assert_eq!(snap.frames.len(), 20);
        assert!(snap.frames.len() > QUEUE);
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        // 1 config + all 20 GOP frames must arrive intact without truncating at `QUEUE = 8`.
        let cfg_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(cfg_msg.0, 0);
        for i in 0u8..20 {
            let msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
            assert_eq!(msg.0, if i == 0 { 1 } else { 2 });
            assert_eq!(msg.1, vec![i; 4]);
        }

        // Force broadcast lag while the subscriber is alone with a GOP larger than `MAX_CATCHUP_GOP_BYTES`
        // (132 × 4 KiB > 512 KiB), verifying catchup skips oversized GOP replay, wakes key, and resumes on the fresh keyframe.
        let wake_wait = shared.wake_key.notified();
        tokio::pin!(wake_wait);
        for _ in 0..(HUB_BROADCAST + 4) {
            let (seq, data) = shared.gop.lock().unwrap().record_frame(false, vec![0x55; 4096]);
            let _ = tx.send((seq, HubEvent::Frame { key: false, data }));
        }
        tokio::time::timeout(Duration::from_secs(2), wake_wait).await.expect("sole lagged subscriber must wake key");

        let (seq, key) = shared.gop.lock().unwrap().record_frame(true, vec![0xde, 0xad]);
        let _ = tx.send((seq, HubEvent::Frame { key: true, data: key }));

        let mut got_resumed = false;
        while let Ok(Some((kind, payload))) =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await
        {
            if kind == 1 && payload == [0xde, 0xad] {
                got_resumed = true;
                break;
            }
        }
        assert!(got_resumed, "subscriber must resume on the woken keyframe");

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((seq + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[test]
    fn crash_tracker_classifies_short_lived_and_healthy_sessions_on_both_sides_of_thresholds() {
        let t0 = Instant::now();
        let mut tracker = CrashTracker::default();

        // 1. Short-lived crashes AFTER producing frames (< MIN_HEALTHY_FRAMES and < MIN_HEALTHY_AGE) must NOT
        // reset `failures` on frame 1; 3 consecutive short-lived crashes trigger fallback.
        for attempt in 0..TRIES {
            let start = t0 + Duration::from_secs(attempt as u64 * 10);
            tracker.on_spawn(start);
            for f in 1..MIN_HEALTHY_FRAMES {
                tracker.on_frame(start + Duration::from_millis(f * 10));
            }
            let just_under_age = start + MIN_HEALTHY_AGE - Duration::from_millis(1);
            let should_fallback = tracker.on_exit(just_under_age);
            assert_eq!(should_fallback, attempt + 1 == TRIES, "attempt {attempt} (29 frames, <5s)");
        }
        tracker.reset_failures();

        // 2. Reaching MIN_HEALTHY_FRAMES even quickly (< MIN_HEALTHY_AGE) counts as healthy (rotation won't degrade).
        tracker.on_spawn(t0);
        for f in 1..=MIN_HEALTHY_FRAMES {
            tracker.on_frame(t0 + Duration::from_millis(f));
        }
        assert!(!tracker.on_exit(t0 + Duration::from_millis(200)), "30 frames in 200ms is healthy");
        assert_eq!(tracker.failures, 0);

        // 3. Emitting >= 1 frame and surviving >= MIN_HEALTHY_AGE (still screen before rotation) counts as healthy.
        let s3 = t0 + Duration::from_secs(100);
        tracker.on_spawn(s3);
        tracker.on_frame(s3 + Duration::from_millis(50));
        assert!(!tracker.on_exit(s3 + MIN_HEALTHY_AGE), "1 frame after MIN_HEALTHY_AGE is healthy");
        assert_eq!(tracker.failures, 0);

        // 4. Zero frames even past MIN_HEALTHY_AGE is still a failure (hung encoder never emitted a frame).
        let s4 = t0 + Duration::from_secs(200);
        for attempt in 0..TRIES {
            let start = s4 + Duration::from_secs(attempt as u64 * 20);
            tracker.on_spawn(start);
            let should_fallback = tracker.on_exit(start + MIN_HEALTHY_AGE + Duration::from_secs(5));
            assert_eq!(should_fallback, attempt + 1 == TRIES, "0-frame exit after age must still count as failure");
        }
    }

    #[tokio::test]
    async fn next_encoder_degrades_macos_stand_in_through_cpu_decode_to_x264_and_shares_across_connections() {
        let enc = Encoders::dummy_macos_for_test(true, 0);
        let mut cmd = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, true).unwrap();
        assert_eq!(cmd.label, "VideoToolbox");
        assert!(cmd.stand_in && cmd.hw_decode);

        // Step 1: drop GPU HEVC decode to CPU HEVC decode while keeping VideoToolbox encode, and remember it for new hubs.
        assert!(next_encoder(&enc, &mut cmd).await);
        assert_eq!(cmd.label, "VideoToolbox");
        assert!(cmd.stand_in && !cmd.hw_decode);
        let after_hw_fail = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, true).unwrap();
        assert_eq!(after_hw_fail.label, "VideoToolbox");
        assert!(after_hw_fail.stand_in && !after_hw_fail.hw_decode);

        // Step 2: stand-in still fails -> degrade to x264, shared across subsequent connections.
        assert!(next_encoder(&enc, &mut cmd).await);
        assert_eq!(cmd.label, "x264");
        assert!(!cmd.stand_in && !cmd.hw_decode && cmd.encoder.is_none());

        // Another connection immediately picks x264 instead of retrying broken VideoToolbox stand-in.
        let second_conn = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, true).unwrap();
        assert_eq!(second_conn.label, "x264");
        assert!(!second_conn.stand_in);

        // Step 3: if x264 also fails, next_encoder returns false without disabling Kind::Native for WDA MJPEG.
        assert!(!next_encoder(&enc, &mut cmd).await);
        assert_eq!(enc.label(), Some("VideoToolbox"));
    }

    #[tokio::test]
    async fn next_encoder_concurrent_stand_in_hubs_both_fall_back_to_x264() {
        let enc = Encoders::dummy_macos_for_test(true, 0);
        // Two concurrent hubs (e.g. high- and low-bandwidth, or two devices) both started on the VideoToolbox stand-in
        // and already dropped GPU HEVC decode to CPU decode.
        let mut hub_a = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, false).unwrap();
        let mut hub_b = enc.hevc_command_for(Some((430.0, 932.0)), 28, true, false).unwrap();
        assert!(hub_a.stand_in && !hub_a.hw_decode);
        assert!(hub_b.stand_in && !hub_b.hw_decode);

        // Hub A fails first and triggers stand-in degradation to x264.
        assert!(next_encoder(&enc, &mut hub_a).await);
        assert_eq!(hub_a.label, "x264");
        assert!(!hub_a.stand_in);

        // Hub B fails shortly after within cooldown: must ALSO switch to x264 instead of returning false and dropping!
        assert!(next_encoder(&enc, &mut hub_b).await, "second concurrent stand-in hub must fall back to x264");
        assert_eq!(hub_b.label, "x264");
        assert!(!hub_b.stand_in);
        assert_eq!(enc.label(), Some("VideoToolbox"), "Kind::Native for WDA MJPEG must remain untouched");
    }

    #[tokio::test]
    async fn next_encoder_stale_stand_in_adopts_non_stand_in_after_mjpeg_moves_off_native() {
        // Hub obtained a stand-in command while `current` was `Kind::Native` (and already dropped hw_decode).
        let enc_native = Encoders::dummy_macos_for_test(true, 0);
        let mut stale_cmd = enc_native.hevc_command_for(Some((430.0, 932.0)), 20, false, false).unwrap();
        assert!(stale_cmd.stand_in && stale_cmd.encoder.is_none());

        // Meanwhile WDA MJPEG gave up `Kind::Native` (index 0) and moved `current` to indexed `Kind::VideoToolbox` (1).
        let enc_moved = Encoders::dummy_macos_for_test(true, 1);
        assert!(
            next_encoder(&enc_moved, &mut stale_cmd).await,
            "stale stand-in command must adopt indexed VideoToolbox after MJPEG moved off Native"
        );
        assert_eq!(stale_cmd.label, "VideoToolbox");
        assert!(!stale_cmd.stand_in);
        assert_eq!(stale_cmd.encoder, Some(1));

        // Guard against infinite loop: when `current` is still Native without X264, `next_encoder` must return false.
        let enc_no_x264 = Encoders::dummy_macos_for_test(false, 0);
        let mut no_fallback = enc_no_x264.hevc_command_for(Some((430.0, 932.0)), 20, false, false).unwrap();
        assert!(!next_encoder(&enc_no_x264, &mut no_fallback).await);
        assert!(no_fallback.stand_in);
    }

    #[tokio::test]
    async fn serve_subscriber_recovers_lagged_tab_via_gop_replay_without_waking_key() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0x01; 4]);
        }
        // Hold a second active receiver so this tab is NOT alone (`receiver_count() > 1`), matching multi-tab viewing.
        let _sibling_rx = tx.subscribe();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        // Drain initial config + keyframe.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap().0,
            0
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap(),
            (1, vec![0x01; 4])
        );

        let wake_wait = shared.wake_key.notified();
        tokio::pin!(wake_wait);

        // Overflow the broadcast ring so this tab lags, ending with a fresh config + small GOP (key + 3 deltas)
        // and NO further keyframe afterwards (like a phone screen that went still).
        for _ in 0..(HUB_BROADCAST + 4) {
            let (seq, data) = shared.gop.lock().unwrap().record_frame(false, vec![0x22; 4]);
            let _ = tx.send((seq, HubEvent::Frame { key: false, data }));
        }
        let (seq_cfg, cfg) = shared.gop.lock().unwrap().record_config(vec![1, 0x64, 0x00, 0x28], (430, 932), "x264");
        let _ = tx.send((seq_cfg, HubEvent::Config(cfg)));
        let (seq_k, k) = shared.gop.lock().unwrap().record_frame(true, vec![0xaa, 0xbb]);
        let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
        for i in 1u8..=3 {
            let (seq_d, d) = shared.gop.lock().unwrap().record_frame(false, vec![i; 4]);
            let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
        }

        // Catchup must emit the updated config (gen 2) and replay the buffered GOP (key + 3 deltas) without waking ffmpeg.
        let mut saw_new_cfg = false;
        let mut saw_key = false;
        let mut deltas = Vec::new();
        while deltas.len() < 3 {
            let (kind, payload) =
                tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
            match kind {
                0 => saw_new_cfg = true,
                1 if payload == [0xaa, 0xbb] => saw_key = true,
                2 if saw_key => deltas.push(payload),
                _ => {}
            }
        }
        assert!(saw_new_cfg, "catchup GOP replay must emit updated decoder config first");
        assert_eq!(deltas, vec![vec![1; 4], vec![2; 4], vec![3; 4]]);

        // Subsequent live delta arrives immediately without waiting for another keyframe.
        let (seq_live, live) = shared.gop.lock().unwrap().record_frame(false, vec![0x99; 4]);
        let _ = tx.send((seq_live, HubEvent::Frame { key: false, data: live }));
        let msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(msg, (2, vec![0x99; 4]));

        assert!(
            tokio::time::timeout(Duration::from_millis(50), wake_wait).await.is_err(),
            "multi-tab GOP catchup must never wake/restart ffmpeg"
        );

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((seq_live + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_subscriber_does_not_loop_replaying_same_gop_after_catchup_falls_behind() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0x10; 4]);
        }
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks.clone(), server_side));

        // Read initial config (and extract stream ack id) + keyframe.
        let (kind, cfg_payload) =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(kind, 0);
        let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_payload).unwrap();
        let stream_id = cfg_json["stream"].as_str().unwrap().to_owned();
        let key_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(key_msg, (1, vec![0x10; 4]));

        // Establish a slow reported ack rate so a multi-frame GOP replay trips `flow.behind` mid-replay:
        // acknowledge bytes in two small steps > 20 ms apart.
        let initial_bytes = (5 + cfg_payload.len() + 5 + 4) as u64;
        assert!(acks.report(&stream_id, 5));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(acks.report(&stream_id, initial_bytes));

        // Push a new GOP (`seq_k` + 9 × 8 KiB deltas), then overflow the broadcast ring with tiny deltas so `seq_k`
        // is evicted from `rx` (forcing lag catchup rather than live keyframe delivery) while `GopBuffer` remains
        // valid and under `MAX_CATCHUP_GOP_BYTES` (~80.5 KiB total, yet far larger than the slow measured rate
        // allowance so catchup replay aborts midway).
        let (seq_k, k) = shared.gop.lock().unwrap().record_frame(true, vec![0xaa; 8 * 1024]);
        let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
        for _ in 0..9 {
            let (seq_d, d) = shared.gop.lock().unwrap().record_frame(false, vec![0xbb; 8 * 1024]);
            let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
        }
        let mut last_sent_seq = seq_k;
        for _ in 0..(HUB_BROADCAST + 2) {
            let (seq, data) = shared.gop.lock().unwrap().record_frame(false, vec![0x33; 4]);
            last_sent_seq = seq;
            let _ = tx.send((seq, HubEvent::Frame { key: false, data }));
        }

        // First catchup attempts replay of `seq_k`, sends the keyframe, then trips `flow.behind` before finishing.
        let mut total_read = initial_bytes;
        let first_replay =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(first_replay, (1, vec![0xaa; 8 * 1024]));
        total_read += (5 + first_replay.1.len()) as u64;

        // Once the client acknowledges everything sent so far, the next catchup MUST NOT replay the same `seq_k` GOP
        // a second time — instead it falls back to `wake_key` for this sole subscriber.
        let wake_wait = shared.wake_key.notified();
        tokio::pin!(wake_wait);
        assert!(acks.report(&stream_id, total_read));
        tokio::time::timeout(Duration::from_secs(2), wake_wait)
            .await
            .expect("second catchup on same GOP must fall back to wake_key instead of looping");

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((last_sent_seq + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_subscriber_skips_gop_replay_when_config_cannot_be_built() {
        let (shared, tx) = make_test_shared();
        // Truncated AVCC (< 4 bytes) causes `config_message` to return `None`; neither initial subscribe nor catchup
        // may emit H.264 frames before a valid decoder config has been sent.
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42], (430, 932), "x264");
            g.record_frame(true, vec![0xaa, 0xbb]);
            g.record_frame(false, vec![0xcc]);
        }
        let _sibling_rx = tx.subscribe();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        // Initial subscribe must send zero frames and keep `need_key = true` (subsequent delta is also ignored).
        let (seq_d, d) = shared.gop.lock().unwrap().record_frame(false, vec![0xdd]);
        let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
        assert!(
            tokio::time::timeout(Duration::from_millis(80), read_msg(&mut client_side)).await.is_err(),
            "must not replay or forward frames when initial config_message returns None"
        );

        // Once a valid config + keyframe arrive, the subscriber syncs cleanly.
        let (seq_cfg, cfg) = shared.gop.lock().unwrap().record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
        let _ = tx.send((seq_cfg, HubEvent::Config(cfg)));
        let (seq_k, k) = shared.gop.lock().unwrap().record_frame(true, vec![0x11, 0x22]);
        let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap().0,
            0
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap(),
            (1, vec![0x11, 0x22])
        );

        // Catchup path: replace config with a malformed AVCC + GOP, then overflow the broadcast ring so catchup runs.
        {
            let mut g = shared.gop.lock().unwrap();
            let (s_bad, bad_cfg) = g.record_config(vec![1, 0x64], (430, 932), "x264");
            let _ = tx.send((s_bad, HubEvent::Config(bad_cfg)));
            let (s_k2, k2) = g.record_frame(true, vec![0xee]);
            let _ = tx.send((s_k2, HubEvent::Frame { key: true, data: k2 }));
            for _ in 0..(HUB_BROADCAST + 2) {
                let (s_f, f) = g.record_frame(false, vec![0xff]);
                let _ = tx.send((s_f, HubEvent::Frame { key: false, data: f }));
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(350), read_msg(&mut client_side)).await.is_err(),
            "catchup must not replay GOP frames when updated config_message returns None"
        );

        // Subsequent valid config + keyframe restores delivery.
        let (seq_ok, ok_cfg) = shared.gop.lock().unwrap().record_config(vec![1, 0x64, 0x00, 0x28], (430, 932), "x264");
        let _ = tx.send((seq_ok, HubEvent::Config(ok_cfg)));
        let (seq_k3, k3) = shared.gop.lock().unwrap().record_frame(true, vec![0x77, 0x88]);
        let _ = tx.send((seq_k3, HubEvent::Frame { key: true, data: k3 }));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap().0,
            0
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap(),
            (1, vec![0x77, 0x88])
        );

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((seq_k3 + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_subscriber_exits_when_hub_dies_during_catchup_fell_behind() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0x10; 4]);
        }
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks.clone(), server_side));

        let (kind, cfg_payload) =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_payload).unwrap()["stream"].as_str().unwrap().to_owned();
        let key_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(key_msg, (1, vec![0x10; 4]));

        // Establish a slow ack rate (~200 B/s), then send one unacked 1 KiB delta so `flow.behind` stays true while
        // `rx` lags. Acking 1 KiB later raises the measured rate only to ~30 KB/s (allowance ~18 KiB), so replaying a
        // 32 KiB keyframe immediately trips `flow.behind` on frame 2 -> `ReplayOutcome::FellBehind` in < 1 ms.
        let initial_bytes = (5 + cfg_payload.len() + 5 + 4) as u64;
        assert!(acks.report(&stream_id, initial_bytes - 5));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(acks.report(&stream_id, initial_bytes));

        let (seq_hold, hold) = shared.gop.lock().unwrap().record_frame(false, vec![0x44; 1024]);
        let _ = tx.send((seq_hold, HubEvent::Frame { key: false, data: hold }));
        let hold_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(hold_msg.0, 2);

        // Overflow `rx` while `alive == true` with a GOP (< MAX_CATCHUP_GOP_BYTES) whose 32 KiB keyframe immediately
        // trips `flow.behind` mid-replay once catchup starts.
        {
            let mut g = shared.gop.lock().unwrap();
            let (seq_k, k) = g.record_frame(true, vec![0xaa; 32 * 1024]);
            let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
            for _ in 0..4 {
                let (seq_d, d) = g.record_frame(false, vec![0xbb; 32 * 1024]);
                let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
            }
            for _ in 0..(HUB_BROADCAST + 2) {
                let (seq_t, t) = g.record_frame(false, vec![0x33; 4]);
                let _ = tx.send((seq_t, HubEvent::Frame { key: false, data: t }));
            }
        }
        // Let `serve_subscriber` consume `RecvError::Lagged` while `alive` is still true.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Simulate hub death whose `Ended` broadcast happened just before `shared.tx.subscribe()` on catchup:
        // `alive` flips false and no further event will ever arrive on `new_rx`.
        shared.alive.store(false, Ordering::Release);

        // Unblock catchup via ack: `replay_gop` returns `FellBehind` well before the 2 s deadline, and the post-match
        // `alive` check must exit `serve_subscriber` promptly while `client_side` and `tx` are still open.
        assert!(acks.report(&stream_id, initial_bytes + (5 + hold_msg.1.len()) as u64));
        tokio::time::timeout(Duration::from_secs(1), serve_task)
            .await
            .expect("subscriber must exit on FellBehind when hub is no longer alive")
            .unwrap();
        drop((client_side, tx));
    }

    #[tokio::test]
    async fn serve_subscriber_allows_second_catchup_on_same_gop_after_live_frame_delivery() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0x01; 4]);
        }
        let _sibling_rx = tx.subscribe();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks.clone(), server_side));

        let (kind, cfg_payload) =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(kind, 0);
        let stream_id =
            serde_json::from_slice::<serde_json::Value>(&cfg_payload).unwrap()["stream"].as_str().unwrap().to_owned();
        let init_key = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(init_key, (1, vec![0x01; 4]));
        let mut total_read = (5 + cfg_payload.len() + 5 + init_key.1.len()) as u64;

        let wake_wait = shared.wake_key.notified();
        tokio::pin!(wake_wait);

        // First lag on GOP `seq_k`: overflow `rx` with tiny deltas so catchup #1 replays `seq_k` + 130 deltas.
        {
            let mut g = shared.gop.lock().unwrap();
            let (seq_k, k) = g.record_frame(true, vec![0xaa; 4]);
            let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
            for _ in 0..(HUB_BROADCAST + 2) {
                let (seq_d, d) = g.record_frame(false, vec![0x11; 4]);
                let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
            }
        }
        let mut saw_first_key = false;
        let mut first_deltas = 0usize;
        while first_deltas < HUB_BROADCAST + 2 {
            let (k, payload) =
                tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
            total_read += (5 + payload.len()) as u64;
            match k {
                1 if payload == [0xaa; 4] => saw_first_key = true,
                2 if saw_first_key && payload == [0x11; 4] => first_deltas += 1,
                _ => {}
            }
        }
        assert!(saw_first_key);

        // Deliver a live delta on the same GOP; successful live `try_send` must clear `attempted_catchup_key_seq`.
        let (seq_live, live) = shared.gop.lock().unwrap().record_frame(false, vec![0x22; 4]);
        let _ = tx.send((seq_live, HubEvent::Frame { key: false, data: live }));
        let live_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(live_msg, (2, vec![0x22; 4]));
        total_read += (5 + live_msg.1.len()) as u64;

        // Trigger a second lag on the exact same GOP (`seq_k` unchanged) via `flow.behind`:
        // measure a low initial rate (~200 B/s), leave a 4 KiB live delta unacked, then send one more delta.
        assert!(acks.report(&stream_id, total_read - 5));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(acks.report(&stream_id, total_read));

        let (seq_big, big) = shared.gop.lock().unwrap().record_frame(false, vec![0x33; 4096]);
        let _ = tx.send((seq_big, HubEvent::Frame { key: false, data: big }));
        let big_msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(big_msg.0, 2);
        total_read += (5 + big_msg.1.len()) as u64;

        let (seq_drop, drop_frame) = shared.gop.lock().unwrap().record_frame(false, vec![0x44; 4]);
        let _ = tx.send((seq_drop, HubEvent::Frame { key: false, data: drop_frame }));
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Acking the 4 KiB delta clears `flow.behind` (and raises the measured rate well above the ~5.5 KiB GOP);
        // catchup #2 must replay the same `seq_k` GOP again up to `[0x44; 4]` without waking ffmpeg.
        assert!(acks.report(&stream_id, total_read));
        let mut saw_second_key = false;
        let mut saw_trailing_delta = false;
        while !saw_trailing_delta {
            let (k, payload) =
                tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
            match k {
                1 if payload == [0xaa; 4] => saw_second_key = true,
                2 if saw_second_key && payload == [0x44; 4] => saw_trailing_delta = true,
                _ => {}
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), wake_wait).await.is_err(),
            "second catchup on same GOP must replay instead of waking ffmpeg"
        );

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((seq_drop + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_subscriber_catchup_deduplicates_frames_already_in_gop_snapshot() {
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            g.record_frame(true, vec![0x01; 4]);
        }
        let _sibling_rx = tx.subscribe();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap().0,
            0
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap(),
            (1, vec![0x01; 4])
        );

        // Hold the GOP lock across overflowing `rx` and recording the trailing frame `seq_overlap` so catchup
        // deterministically snapshots `seq_overlap` BEFORE the producer broadcasts it on `tx`.
        let (seq_overlap, overlap) = {
            let mut g = shared.gop.lock().unwrap();
            let (seq_k, k) = g.record_frame(true, vec![0xaa; 4]);
            let _ = tx.send((seq_k, HubEvent::Frame { key: true, data: k }));
            for _ in 0..(HUB_BROADCAST + 2) {
                let (seq_d, d) = g.record_frame(false, vec![0x11; 4]);
                let _ = tx.send((seq_d, HubEvent::Frame { key: false, data: d }));
            }
            g.record_frame(false, vec![0xbb; 4])
        };

        // Wait until catchup replays the GOP through `seq_overlap` (`[0xbb; 4]`).
        let mut saw_key = false;
        let mut saw_overlap = false;
        while !saw_overlap {
            let (k, payload) =
                tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
            match k {
                1 if payload == [0xaa; 4] => saw_key = true,
                2 if saw_key && payload == [0xbb; 4] => saw_overlap = true,
                _ => {}
            }
        }

        // Now broadcast `seq_overlap` (already replayed via `snap`) followed by a fresh delta `[0xcc; 4]`.
        // `last_seq = snap.seq` must drop the duplicate `seq_overlap` so `[0xcc; 4]` is the very next frame delivered.
        let _ = tx.send((seq_overlap, HubEvent::Frame { key: false, data: overlap }));
        let (seq_next, next) = shared.gop.lock().unwrap().record_frame(false, vec![0xcc; 4]);
        let _ = tx.send((seq_next, HubEvent::Frame { key: false, data: next }));

        let msg = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(msg, (2, vec![0xcc; 4]), "frame already replayed in catchup snapshot must not be delivered twice");

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((seq_next + 1, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn hevc_transcoder_writer_appends_aud_without_closing_stdin() {
        let (mut pipe_r, pipe_w) = tokio::io::duplex(4096);
        let (tx, writer) = spawn_hevc_writer(pipe_w);

        let frames = [
            vec![0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0x11],
            vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x22, 0x33],
            vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x44],
        ];
        for f in &frames {
            tx.send(f.clone()).await.unwrap();
        }

        // Keep `tx` open (stdin not closed): every frame must be flushed immediately followed by HEVC AUD.
        let mut expected = Vec::new();
        for f in &frames {
            expected.extend_from_slice(f);
            expected.extend_from_slice(&super::super::hevc::AUD);
        }
        let mut got = vec![0u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), pipe_r.read_exact(&mut got))
            .await
            .expect("frames + AUD must flush without closing stdin")
            .unwrap();
        assert_eq!(got, expected);

        drop(tx);
        writer.await.unwrap();
    }

    /// Splits a raw Annex-B HEVC stream (without AUDs) into per-frame access units: parameter sets
    /// stay attached to the following VCL NAL unit, and each VCL NAL terminates an access unit.
    fn split_hevc_access_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= stream.len() {
            if i + 4 <= stream.len() && stream[i..i + 4] == [0, 0, 0, 1] {
                starts.push((i, 4usize));
                i += 4;
            } else if stream[i..i + 3] == [0, 0, 1] {
                starts.push((i, 3usize));
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut aus = Vec::new();
        let mut cur = Vec::new();
        let mut has_vcl = false;
        for idx in 0..starts.len() {
            let (pos, sc_len) = starts[idx];
            let end = starts.get(idx + 1).map_or(stream.len(), |&(next, _)| next);
            let Some(&hdr) = stream.get(pos + sc_len) else { continue };
            let nal_type = (hdr >> 1) & 0x3f;
            let is_vcl = nal_type < 32;
            // Suffix SEI (40), EOS (36), EOB (37), and filler (38) stay attached to the preceding picture.
            let is_trailing = matches!(nal_type, 36..=38 | 40);
            if has_vcl && !is_trailing {
                aus.push(std::mem::take(&mut cur));
                has_vcl = false;
            }
            cur.extend_from_slice(&stream[pos..end]);
            if is_vcl {
                has_vcl = true;
            }
        }
        if !cur.is_empty() {
            aus.push(cur);
        }
        aus
    }

    async fn probe_ffmpeg_hevc_fixture(size: &str, frames: usize) -> Option<(bool, Vec<Vec<u8>>)> {
        let ffmpeg = Path::new("ffmpeg");
        let Ok(ver_out) = tokio::process::Command::new(ffmpeg)
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await
        else {
            super::super::ffmpeg::skip_or_fail_ffmpeg("no ffmpeg here");
            return None;
        };
        if !ver_out.status.success() {
            super::super::ffmpeg::skip_or_fail_ffmpeg("ffmpeg unavailable");
            return None;
        }
        let version_line = String::from_utf8_lossy(&ver_out.stdout).lines().next().unwrap_or_default().to_owned();
        let old = super::super::ffmpeg::is_old(&version_line);

        let frames_s = frames.to_string();
        let input = format!("testsrc=size={size}:rate=30");
        let hevc_out = tokio::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &input,
                "-frames:v",
                &frames_s,
                "-c:v",
                "libx265",
                "-x265-params",
                "keyint=30:bframes=0:aud=0:log-level=none",
                "-f",
                "hevc",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        let Ok(hevc_out) = hevc_out else {
            super::super::ffmpeg::skip_or_fail_ffmpeg("failed to run ffmpeg for HEVC fixture");
            return None;
        };
        if !hevc_out.status.success() || hevc_out.stdout.is_empty() {
            super::super::ffmpeg::skip_or_fail_ffmpeg("ffmpeg libx265 unavailable");
            return None;
        }
        let aus = split_hevc_access_units(&hevc_out.stdout);
        if aus.len() != frames {
            super::super::ffmpeg::skip_or_fail_ffmpeg(format!("unexpected HEVC access unit count ({})", aus.len()));
            return None;
        }
        Some((old, aus))
    }

    #[tokio::test]
    async fn hevc_transcoder_flushes_last_frame_without_closing_stdin() {
        let ffmpeg = Path::new("ffmpeg");
        // Synthesize 3 Annex-B HEVC frames with AUD disabled (`aud=0`) to mirror the phone's raw stream.
        let Some((old, aus)) = probe_ffmpeg_hevc_fixture("64x64", 3).await else {
            return;
        };

        let args = super::super::ffmpeg::hevc_args_with(&super::super::ffmpeg::Kind::X264, None, 26, old, false, false)
            .expect("x264 supports HEVC transcoding");
        let mut transcoder = Transcoder::spawn(ffmpeg, &args).unwrap();
        for au in aus {
            transcoder.input.send(au).await.unwrap();
        }

        // Deliberately keep `transcoder.input` open (do NOT close stdin): all 3 frames, including the final
        // one, must come out of ffmpeg without waiting for a 4th frame or EOF.
        let mut got_config = false;
        let mut got_frames = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while got_frames < 3 {
            match tokio::time::timeout_at(deadline, transcoder.next()).await {
                Ok(Some(Ok(Packet::Config(_)))) => got_config = true,
                Ok(Some(Ok(Packet::Frame { .. }))) => got_frames += 1,
                Ok(other) => {
                    panic!("transcoder ended early after {got_frames} frames: {other:?} ({})", transcoder.error())
                }
                Err(_) => panic!(
                    "timed out after {got_frames}/3 frames with stdin still open (missing HEVC AUD?): {}",
                    transcoder.error()
                ),
            }
        }
        assert!(got_config, "expected decoder config before frames");
        // Hold `transcoder` alive until assertions complete so stdin stays open throughout.
        drop(transcoder);
    }

    #[tokio::test]
    async fn transcode_config_size_reports_sps_coded_pixels_with_points_fallback() {
        use super::super::sps::fixtures::{CODED_SIZE_FIXTURES, decode_hex};

        let fixture = |name: &str| {
            CODED_SIZE_FIXTURES
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("missing frozen fixture {name}"))
        };

        let cropped = fixture("iphone_cropped_1290x2796");
        assert_eq!(config_size(&decode_hex(cropped.avcc_hex), Some((430.0, 932.0))), (1290, 2796));

        let downscaled = fixture("iphone_downscaled_590x1280");
        let downscaled_avcc = decode_hex(downscaled.avcc_hex);
        assert_eq!(config_size(&downscaled_avcc, Some((430.0, 932.0))), (590, 1280));

        let uncropped = fixture("iphone_uncropped_1296x2816");
        assert_eq!(config_size(&decode_hex(uncropped.avcc_hex), None), (1296, 2816));

        // Synthetic header-only avcC without an SPS falls back safely to logical points (or (0, 0) when absent).
        let header_only = [1u8, 0x64, 0x00, 0x28];
        assert_eq!(config_size(&header_only, Some((932.0, 430.0))), (430, 932));
        assert_eq!(config_size(&header_only, None), (0, 0));

        // Verify the config JSON delivered to subscribers carries the SPS pixel size rather than logical points.
        let (shared, tx) = make_test_shared();
        {
            let mut g = shared.gop.lock().unwrap();
            let size = config_size(&downscaled_avcc, Some((430.0, 932.0)));
            g.record_config(downscaled_avcc, size, "x264");
            g.record_frame(true, vec![0xaa, 0xbb]);
        }
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        let (kind, cfg_payload) =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap();
        assert_eq!(kind, 0);
        let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_payload).unwrap();
        assert_eq!((cfg_json["width"].as_u64(), cfg_json["height"].as_u64()), (Some(590), Some(1280)));

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((u64::MAX, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    async fn write_screen_msg(w: &mut (impl AsyncWrite + Unpin), kind: ScreenMsg, body: &[u8]) {
        let mut head = [0u8; 5];
        head[0] = kind as u8;
        head[1..5].copy_from_slice(&(body.len() as u32).to_be_bytes());
        w.write_all(&head).await.unwrap();
        w.write_all(body).await.unwrap();
        w.flush().await.unwrap();
    }

    #[tokio::test]
    async fn hevc_transcoder_downscale_flushes_single_frame_and_reports_sps_coded_size() {
        let ffmpeg = Path::new("ffmpeg");
        // 64x1360 exceeds HEVC_DOWNSCALE_MAX (1280) with minimal pixel area so libx265 runs fast while exercising
        // both portrait crop and long-edge downscale.
        let Some((old, aus)) = probe_ffmpeg_hevc_fixture("64x1360", 2).await else {
            return;
        };

        // Case 1: points=Some((60, 1340)) + downscale=true -> crop 60x1340 -> scale to 58x1280 (NOT points 60x1340).
        // Case 2: points=None + downscale=true -> uncropped 64x1360 -> scale to 60x1280 (NOT (0, 0)).
        for (points, expected) in [(Some((60.0, 1340.0)), (58u64, 1280u64)), (None, (60u64, 1280u64))] {
            let args =
                super::super::ffmpeg::hevc_args_with(&super::super::ffmpeg::Kind::X264, points, 26, old, false, true)
                    .expect("x264 supports HEVC transcoding");
            let cmd = super::super::ffmpeg::HevcCommand {
                ffmpeg: ffmpeg.to_path_buf(),
                args,
                label: "x264",
                encoder: Some(0),
                stand_in: false,
                points,
                qp: 26,
                low: true,
                hw_decode: false,
            };
            let (mut daemon_feed, hub_src) = tokio::io::duplex(256 * 1024);
            let (hub_daemon_w, _daemon_ctrl_r) = tokio::io::duplex(1024);
            let (shared, tx) = make_test_shared();
            let rx = tx.subscribe();
            let snap = shared.gop.lock().unwrap().snapshot();
            let hub_task = tokio::spawn(run_shared_transcoder(
                Encoders::dummy_x264_for_test(),
                cmd,
                hub_src,
                hub_daemon_w,
                tx,
                shared.gop.clone(),
                shared.alive.clone(),
                shared.wake_key.clone(),
            ));
            let acks = Arc::new(Acks::default());
            let (mut client_side, server_side) = tokio::io::duplex(256 * 1024);
            let serve_task = tokio::spawn(serve_subscriber(HevcSubscription { shared, rx, snap }, acks, server_side));

            // Feed ONLY the first keyframe and keep the stream open (no EOF, no 2nd frame yet):
            // without `fps=30`, both config and keyframe must arrive immediately.
            write_screen_msg(&mut daemon_feed, ScreenMsg::Key, &aus[0]).await;
            let (kind0, cfg_payload) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client_side))
                .await
                .expect("config must arrive on single frame without EOF (fps=30 holds frame 1)")
                .unwrap();
            assert_eq!(kind0, 0);
            let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_payload).unwrap();
            assert_eq!(
                (cfg_json["width"].as_u64(), cfg_json["height"].as_u64()),
                (Some(expected.0), Some(expected.1)),
                "config width/height must match SPS coded pixels for points={points:?}"
            );
            let (kind1, key_data) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client_side))
                .await
                .expect("keyframe 1 must flush immediately with stdin open (fps=30 holds frame 1)")
                .unwrap();
            assert_eq!(kind1, 1);
            assert!(!key_data.is_empty());

            // Feed frame 2 (delta) while keeping the stream open: must also flush without waiting for frame 3 or EOF.
            write_screen_msg(&mut daemon_feed, ScreenMsg::Delta, &aus[1]).await;
            let (kind2, delta_data) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client_side))
                .await
                .expect("delta frame 2 must flush immediately with stdin open")
                .unwrap();
            assert_eq!(kind2, 2);
            assert!(!delta_data.is_empty());

            drop(daemon_feed);
            tokio::time::timeout(Duration::from_secs(5), hub_task).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), serve_task).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn next_encoder_records_hw_decode_cooldown_for_indexed_encoder() {
        let enc = Encoders::dummy_vaapi_for_test(
            std::path::PathBuf::from("ffmpeg"),
            std::path::PathBuf::from("/dev/dri/renderD999"),
            0,
        );
        let mut cmd = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, true).unwrap();
        assert_eq!(cmd.label, "VAAPI");
        assert_eq!(cmd.encoder, Some(0));
        assert!(cmd.hw_decode);
        assert!(cmd.args.windows(2).any(|w| w == ["-hwaccel", "vaapi"]));

        // First fallback drops GPU HEVC decode to CPU HEVC decode while keeping VAAPI encode, and records the
        // cooldown on `Encoders` so subsequent hubs do not repeat `TRIES` GPU-decode crashes.
        assert!(next_encoder(&enc, &mut cmd).await);
        assert_eq!(cmd.label, "VAAPI");
        assert_eq!(cmd.encoder, Some(0));
        assert!(!cmd.hw_decode);
        assert!(!cmd.args.iter().any(|a| a == "-hwaccel"));

        let second_hub = enc.hevc_command_for(Some((430.0, 932.0)), 20, false, true).unwrap();
        assert_eq!(second_hub.label, "VAAPI");
        assert_eq!(second_hub.encoder, Some(0));
        assert!(!second_hub.hw_decode, "subsequent hub within cooldown must skip broken GPU HEVC decode");
        assert!(!second_hub.args.iter().any(|a| a == "-hwaccel"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shared_transcoder_falls_back_from_hw_decode_and_remembers_across_hubs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let flv_path = dir.path().join("sample.flv");
        let log_path = dir.path().join("calls.log");
        let script_path = dir.path().join("fake-ffmpeg.sh");

        // Build a minimal valid FLV stream carrying one AVC sequence header + one AVC keyframe.
        let mut flv_bytes = super::super::flv::tests::header();
        flv_bytes.extend_from_slice(&super::super::flv::tests::tag(9, &[0x17, 0x00, 0, 0, 0, 1, 0x64, 0x00, 0x28]));
        flv_bytes.extend_from_slice(&super::super::flv::tests::tag(9, &[0x17, 0x01, 0, 0, 0, 0, 0, 0, 2, 0x65, 0x88]));
        std::fs::write(&flv_path, &flv_bytes).unwrap();

        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-hwaccel\" ]; then\n    printf 'hw\\n' >> '{}'\n    printf 'vaapi decode unsupported\\n' >&2\n    exit 218\n  fi\ndone\nprintf 'cpu\\n' >> '{}'\ncat '{}'\nexec sleep 60\n",
            log_path.display(),
            log_path.display(),
            flv_path.display(),
        );
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let enc = Encoders::dummy_vaapi_for_test(script_path, std::path::PathBuf::from("/dev/dri/renderD999"), 0);
        let hub = HevcHub::default();
        let slots = Slots::new(2);

        let spawn_fake_daemon = || {
            let (mut daemon_feed, hub_src) = tokio::io::duplex(64 * 1024);
            let (hub_daemon_w, mut daemon_ctrl_r) = tokio::io::duplex(1024);
            let task = tokio::spawn(async move {
                let sample_hevc = [0x00u8, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaa];
                write_screen_msg(&mut daemon_feed, ScreenMsg::Key, &sample_hevc).await;
                let mut byte = [0u8; 1];
                while daemon_ctrl_r.read_exact(&mut byte).await.is_ok() {
                    if byte[0] == SCREEN_KEYFRAME {
                        let mut head = [0u8; 5];
                        head[0] = ScreenMsg::Key as u8;
                        head[1..5].copy_from_slice(&(sample_hevc.len() as u32).to_be_bytes());
                        if daemon_feed.write_all(&head).await.is_err()
                            || daemon_feed.write_all(&sample_hevc).await.is_err()
                            || daemon_feed.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
            });
            (hub_src, hub_daemon_w, task)
        };

        // Hub 1: GPU HEVC decode fails TRIES (3) times with rc=218, then falls back automatically to CPU HEVC decode
        // and delivers decoder config + keyframe without dropping the viewer stream.
        let (src1, w1, daemon1) = spawn_fake_daemon();
        let sub1 = hub
            .subscribe("TEST-VAAPI-1", false, enc.clone(), Some((430.0, 932.0)), 20, &slots, || async {
                Ok((src1, w1))
            })
            .await
            .unwrap();
        let acks = Arc::new(Acks::default());
        let (mut client1, server1) = tokio::io::duplex(64 * 1024);
        let serve1 = tokio::spawn(serve_subscriber(sub1, acks.clone(), server1));

        let (k0, cfg1) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client1))
            .await
            .expect("hub 1 must deliver config after hw_decode fallback restart")
            .unwrap();
        assert_eq!(k0, 0);
        let cfg1_json: serde_json::Value = serde_json::from_slice(&cfg1).unwrap();
        assert_eq!(cfg1_json["encoder"].as_str(), Some("VAAPI"));
        let (k1, frame1) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client1))
            .await
            .expect("hub 1 must deliver keyframe after hw_decode fallback restart")
            .unwrap();
        assert_eq!((k1, frame1), (1, vec![0, 0, 0, 2, 0x65, 0x88]));

        let calls_after_hub1: Vec<String> =
            std::fs::read_to_string(&log_path).unwrap().lines().map(str::to_owned).collect();
        assert_eq!(
            calls_after_hub1,
            vec!["hw", "hw", "hw", "cpu"],
            "hub 1 should crash TRIES times on GPU HEVC decode then restart cleanly on CPU decode"
        );

        // Hub 2 on the same Encoders: must start directly with CPU HEVC decode (0 additional GPU-decode crashes).
        let (src2, w2, daemon2) = spawn_fake_daemon();
        let sub2 = hub
            .subscribe("TEST-VAAPI-2", false, enc.clone(), Some((430.0, 932.0)), 20, &slots, || async {
                Ok((src2, w2))
            })
            .await
            .unwrap();
        let (mut client2, server2) = tokio::io::duplex(64 * 1024);
        let serve2 = tokio::spawn(serve_subscriber(sub2, acks, server2));

        let (k0_2, _) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client2))
            .await
            .expect("hub 2 must immediately deliver config via CPU decode")
            .unwrap();
        assert_eq!(k0_2, 0);
        let (k1_2, frame2) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut client2))
            .await
            .expect("hub 2 must immediately deliver keyframe via CPU decode")
            .unwrap();
        assert_eq!((k1_2, frame2), (1, vec![0, 0, 0, 2, 0x65, 0x88]));

        let calls_after_hub2: Vec<String> =
            std::fs::read_to_string(&log_path).unwrap().lines().map(str::to_owned).collect();
        assert_eq!(
            calls_after_hub2,
            vec!["hw", "hw", "hw", "cpu", "cpu"],
            "hub 2 within HW_DECODE_COOLDOWN must skip GPU HEVC decode with 0 extra crashes"
        );

        serve1.abort();
        serve2.abort();
        daemon1.abort();
        daemon2.abort();
    }

    #[tokio::test]
    async fn serve_subscriber_sends_each_queued_keyframe_under_its_own_config() {
        let (shared, tx) = make_test_shared();
        let rx = tx.subscribe();
        let snap = shared.gop.lock().unwrap().snapshot();
        let sub = HevcSubscription { shared: shared.clone(), rx, snap };
        let acks = Arc::new(Acks::default());
        let (mut client_side, server_side) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(serve_subscriber(sub, acks, server_side));

        // The producer emits config A, keyframe A, then restarts and emits config B, keyframe B, all queued in
        // the broadcast ring before the subscriber drains any of them.
        {
            let mut g = shared.gop.lock().unwrap();
            let (s_ca, cfg_a) = g.record_config(vec![1, 0x42, 0x00, 0x1e], (430, 932), "x264");
            let (s_ka, ka) = g.record_frame(true, vec![0xaa, 0xaa]);
            let (s_cb, cfg_b) = g.record_config(vec![1, 0x64, 0x00, 0x28], (430, 932), "x264");
            let (s_kb, kb) = g.record_frame(true, vec![0xbb, 0xbb]);
            for (seq, ev) in [
                (s_ca, HubEvent::Config(cfg_a)),
                (s_ka, HubEvent::Frame { key: true, data: ka }),
                (s_cb, HubEvent::Config(cfg_b)),
                (s_kb, HubEvent::Frame { key: true, data: kb }),
            ] {
                let _ = tx.send((seq, ev));
            }
        }

        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(tokio::time::timeout(Duration::from_secs(2), read_msg(&mut client_side)).await.unwrap().unwrap());
        }
        assert_eq!(got.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(), vec![0, 1, 0, 1]);
        let description = |payload: &[u8]| {
            serde_json::from_slice::<serde_json::Value>(payload).unwrap()["description"].as_str().unwrap().to_owned()
        };
        assert_eq!(description(&got[0].1), "0142001e", "keyframe A must be decoded under config A");
        assert_eq!(got[1].1, vec![0xaa, 0xaa]);
        assert_eq!(description(&got[2].1), "01640028", "keyframe B must be decoded under config B");
        assert_eq!(got[3].1, vec![0xbb, 0xbb]);

        shared.alive.store(false, Ordering::Release);
        let _ = tx.send((u64::MAX, HubEvent::Ended));
        tokio::time::timeout(Duration::from_secs(2), serve_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn run_shared_transcoder_services_a_wake_queued_during_the_request_cooldown() {
        let (mut daemon_feed, hub_src) = tokio::io::duplex(64 * 1024);
        let (hub_daemon_w, mut daemon_ctrl) = tokio::io::duplex(1024);
        let (tx, _rx) = broadcast::channel(HUB_BROADCAST);
        let gop = Arc::new(Mutex::new(GopBuffer::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let wake_key = Arc::new(Notify::new());
        // A process that stays alive and silent until its input closes, like a session that emits no keyframe.
        let (program, args): (&str, Vec<String>) = if cfg!(windows) {
            ("cmd", vec!["/C".into(), "more > nul".into()])
        } else {
            ("sh", vec!["-c".into(), "cat > /dev/null".into()])
        };
        let cmd = crate::ffmpeg::HevcCommand {
            ffmpeg: std::path::PathBuf::from(program),
            args,
            label: "test",
            encoder: None,
            stand_in: false,
            points: None,
            qp: 20,
            low: false,
            hw_decode: false,
        };
        let pump = tokio::spawn(run_shared_transcoder(
            Encoders::dummy_x264_for_test(),
            cmd,
            hub_src,
            hub_daemon_w,
            tx,
            gop,
            alive,
            wake_key.clone(),
        ));

        // The startup tick asks the daemon for a keyframe; a keyframe then starts the ffmpeg session.
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(2), daemon_ctrl.read_exact(&mut byte))
            .await
            .expect("startup keyframe request")
            .unwrap();
        assert_eq!(byte[0], SCREEN_KEYFRAME);
        write_screen_msg(&mut daemon_feed, ScreenMsg::Key, &[0, 0, 0, 1, 0x26, 0x01, 0xaa]).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        // The sole subscriber wakes key within ASK_EVERY while that session runs and no frame follows.
        wake_key.notify_one();
        tokio::time::timeout(Duration::from_secs(2), daemon_ctrl.read_exact(&mut byte))
            .await
            .expect("a wake during the cooldown must still restart ffmpeg once the cooldown expires")
            .unwrap();
        assert_eq!(byte[0], SCREEN_KEYFRAME);
        pump.abort();
    }
}
