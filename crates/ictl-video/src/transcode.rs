//! The phone's own HEVC video as H.264 (`GET /video` when WDA's MJPEG isn't there: iOS 27 driven natively, or WDA
//! down), for pages that can't decode HEVC (Firefox, Chrome on most Linux). ffmpeg decodes the stream the daemon
//! hands on ([`super::device`]), cuts the padding off and encodes it with the encoder in use ([`Encoders`]); the
//! page gets the same messages as the H.264 picture of WDA's MJPEG (see the module docs): a portrait picture, turned
//! by the page from the interface's rotation as before.
//!
//! The phone's frames can't be skipped (each needs the ones before since the last keyframe), so falling behind is
//! met by stopping: frames stop going to ffmpeg while the page is behind or its queue is full, and once it caught up
//! the phone is asked for a keyframe and a new ffmpeg starts from it (its first frame is a keyframe too).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ictl_protocol::{SCREEN_KEYFRAME, ScreenMsg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, broadcast, mpsc};

use super::flv::{self, Packet};
use super::{AbortOnDrop, Acks, Encoders, Flow, QUEUE, STREAM_IDLE, config_message, message, send_video};

/// The phone's frames waiting for ffmpeg; more and it can't keep up (a slow software encoder): start over from a
/// keyframe instead of falling further behind
const INPUT_QUEUE: usize = 32;
/// Largest message accepted from the daemon (a keyframe is well under 1 MB)
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// ffmpeg failing this many times in a row on one connection: fall back from GPU decode to CPU decode, then to the
/// next encoder, before ending the stream (the page falls back to MJPEG)
const TRIES: usize = 3;
/// Asking for a keyframe again while none came to start ffmpeg at
const ASK_EVERY: Duration = Duration::from_millis(500);
/// Broadcast buffer for subscribers sharing one transcoder ([`HevcHub`])
const HUB_BROADCAST: usize = 128;
/// Maximum frames/bytes buffered from the latest H.264 keyframe so newly joining tabs decode immediately
const MAX_GOP_FRAMES: usize = 180;
const MAX_GOP_BYTES: usize = 4 * 1024 * 1024;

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

/// One ffmpeg process: HEVC in, H.264 in FLV out
struct Transcoder {
    input: mpsc::Sender<Vec<u8>>,
    out: mpsc::Receiver<Result<Packet, String>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _child: Child,
}

impl Drop for Transcoder {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Transcoder {
    fn spawn(ffmpeg: &PathBuf, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(ffmpeg)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ictl_l10n::trf!("启动 ffmpeg 失败:{e}", "Starting ffmpeg failed: {e}"))?;
        let (Some(mut stdin), Some(mut stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("ffmpeg pipes".into());
        };
        let (input, mut rx) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE);
        let writer = tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                if stdin.write_all(&f).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
        });
        let (tx, out) = mpsc::channel(16);
        let reader = tokio::spawn(async move {
            let mut p = flv::Parser::default();
            let mut buf = vec![0; 256 * 1024];
            loop {
                let n = match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                p.push(&buf[..n]);
                loop {
                    match p.next() {
                        Ok(Some(pk)) => {
                            if tx.send(Ok(pk)).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    }
                }
            }
        });
        let errors = Arc::new(Mutex::new(VecDeque::new()));
        let logger = tokio::spawn(super::ffmpeg::drain_stderr(stderr, "ffmpeg (HEVC)", errors.clone(), 4));
        Ok(Self { input, out, errors, tasks: vec![writer, reader, logger], _child: child })
    }

    /// Why it ended
    fn error(&self) -> String {
        let q = self.errors.lock().unwrap_or_else(|p| p.into_inner());
        if q.is_empty() { "ffmpeg ended".into() } else { q.iter().cloned().collect::<Vec<_>>().join("; ") }
    }
}

/// Asks the phone for a keyframe (through the daemon). False when the stream is gone
async fn ask<W: AsyncWrite + Unpin>(w: &mut W, asked: &mut Option<Instant>) -> bool {
    *asked = Some(Instant::now());
    w.write_all(&[SCREEN_KEYFRAME]).await.is_ok()
}

async fn next_packet(t: &mut Option<Transcoder>) -> Option<Result<Packet, String>> {
    match t {
        Some(t) => t.out.recv().await,
        None => std::future::pending().await,
    }
}

/// The transcoder failed [`TRIES`] times in a row without a frame: first drop GPU HEVC decode to CPU HEVC decode
/// (keeping the hardware H.264 encoder), and only if that also fails give up the encoder ([`Encoders::give_up`]) for
/// the next one. False when none is left, or when ffmpeg stood in for the native JPEG-only encoder.
async fn next_encoder(enc: &Encoders, cmd: &mut super::ffmpeg::HevcCommand, failures: &mut usize) -> bool {
    if cmd.hw_decode {
        tracing::debug!("HEVC GPU decode failed on {}, falling back to CPU HEVC decode", cmd.label);
        if let Ok(c) = enc.hevc_command_for(cmd.points, cmd.qp, cmd.low, false) {
            *cmd = c;
            *failures = 0;
            return true;
        }
    }
    let Some(index) = cmd.encoder else { return false };
    if !enc.give_up(index).await {
        return false;
    }
    match enc.hevc_command_for(cmd.points, cmd.qp, cmd.low, true) {
        Ok(c) => {
            *cmd = c;
            *failures = 0;
            true
        }
        Err(_) => false,
    }
}

/// Sends the phone's video from the daemon's screen stream (`src`, `daemon_w` to ask for keyframes) to `client` as
/// H.264 with `cmd` ([`Encoders::hevc_command`], made before the answer's head: without one the page is told 404 and
/// doesn't keep retrying an empty stream; its `points`, the screen in points, cut the video's padding off), until
/// either ends. The HTTP head is already sent
pub async fn serve(
    enc: Arc<Encoders>,
    mut cmd: super::ffmpeg::HevcCommand,
    acks: Arc<Acks>,
    mut src: tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    mut daemon_w: tokio::net::unix::OwnedWriteHalf,
    client: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
) {
    let (ack_guard, mut acked) = acks.register();
    let mut flow = Flow::default();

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

    let mut session: Option<Transcoder> = None;
    // frames out of the current ffmpeg; one that fails before any is not the stream's fault
    let mut produced = false;
    let mut failures: usize = 0;
    // stopped: the page is behind or its queue was full; a keyframe and a new ffmpeg once it caught up
    let mut stopped = false;
    // when a keyframe was last asked for; asked again every [`ASK_EVERY`] until ffmpeg runs
    let mut asked: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = out_tx.closed() => return,
            m = msgs.recv() => {
                let Some((kind, body)) = m else { return };
                let key = match ScreenMsg::from_byte(kind) {
                    Some(ScreenMsg::Key) => true,
                    Some(ScreenMsg::Delta) => false,
                    _ => continue,
                };
                if stopped {
                    continue;
                }
                if flow.behind(Instant::now()) {
                    stopped = true;
                    session = None;
                    continue;
                }
                if session.is_none() {
                    // a new ffmpeg starts at a keyframe (ffmpeg decodes nothing before one)
                    if !key {
                        continue;
                    }
                    match Transcoder::spawn(&cmd.ffmpeg, &cmd.args) {
                        Ok(t) => {
                            session = Some(t);
                            produced = false;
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
                    // ffmpeg can't keep up: start over from a keyframe
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        session = None;
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                    // its input is gone: ffmpeg ended, a failure like any other (it was started again for ever)
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        let why = session.take().as_ref().map(Transcoder::error).unwrap_or_default();
                        tracing::debug!("HEVC to H.264 ended: {why}");
                        failures += 1;
                        if !produced && failures >= TRIES && !next_encoder(&enc, &mut cmd, &mut failures).await {
                            return;
                        }
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                }
            }
            p = next_packet(&mut session) => match p {
                Some(Ok(Packet::Config(avcc))) => {
                    let size = cmd.points.map_or((0, 0), |(w, h)| (w.min(h) as u32, w.max(h) as u32));
                    let Some(m) = config_message(&avcc, size, cmd.label, &ack_guard.id) else { continue };
                    flow.sent(m.len(), Instant::now());
                    if out_tx.send(m).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Packet::Frame { key, data })) => {
                    produced = true;
                    failures = 0;
                    let m = message(if key { 1 } else { 2 }, &data);
                    let len = m.len();
                    match out_tx.try_send(m) {
                        Ok(()) => flow.sent(len, Instant::now()),
                        // the page's queue is full: no more until it drained, then from a keyframe
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            stopped = true;
                            session = None;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
                end => {
                    let why = match end {
                        Some(Err(e)) => e,
                        _ => session.as_ref().map(Transcoder::error).unwrap_or_default(),
                    };
                    tracing::debug!("HEVC to H.264 ended: {why}");
                    session = None;
                    failures += 1;
                    if !produced && failures >= TRIES && !next_encoder(&enc, &mut cmd, &mut failures).await {
                        return;
                    }
                    if !ask(&mut daemon_w, &mut asked).await {
                        return;
                    }
                }
            },
            r = acked.changed() => {
                if r.is_err() {
                    return;
                }
                flow.ack(*acked.borrow_and_update(), Instant::now());
                if stopped && !flow.behind(Instant::now()) && out_tx.capacity() == QUEUE {
                    stopped = false;
                    if !ask(&mut daemon_w, &mut asked).await {
                        return;
                    }
                }
            }
            _ = tick.tick() => {
                // the queue drained without a report (a page that doesn't report): go on
                if stopped && !flow.behind(Instant::now()) && out_tx.capacity() == QUEUE {
                    stopped = false;
                }
                // waiting for a keyframe to start ffmpeg at: ask (again: one asked for may not come)
                if !stopped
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
    Frame { key: bool, data: Arc<Vec<u8>> },
    Ended,
}

#[derive(Default)]
struct GopBuffer {
    seq: u64,
    config: Option<HubConfig>,
    frames: Vec<(bool, Arc<Vec<u8>>)>,
    bytes: usize,
    valid: bool,
}

struct GopSnapshot {
    seq: u64,
    config: Option<HubConfig>,
    frames: Vec<(bool, Arc<Vec<u8>>)>,
    valid: bool,
}

impl GopBuffer {
    fn snapshot(&self) -> GopSnapshot {
        GopSnapshot { seq: self.seq, config: self.config.clone(), frames: self.frames.clone(), valid: self.valid }
    }

    fn record_config(&mut self, avcc: Vec<u8>, size: (u32, u32), label: &'static str) -> (u64, HubConfig) {
        self.seq += 1;
        let generation = self.config.as_ref().map_or(1, |c| c.generation + 1);
        let cfg = HubConfig { generation, avcc: Arc::new(avcc), size, label };
        self.config = Some(cfg.clone());
        self.frames.clear();
        self.bytes = 0;
        self.valid = false;
        (self.seq, cfg)
    }

    fn record_frame(&mut self, key: bool, data: Vec<u8>) -> (u64, Arc<Vec<u8>>) {
        self.seq += 1;
        let data = Arc::new(data);
        if key {
            self.frames.clear();
            self.bytes = data.len();
            self.valid = self.bytes <= MAX_GOP_BYTES;
            if self.valid {
                self.frames.push((true, data.clone()));
            }
        } else if self.valid {
            if self.frames.len() < MAX_GOP_FRAMES && self.bytes + data.len() <= MAX_GOP_BYTES {
                self.bytes += data.len();
                self.frames.push((false, data.clone()));
            } else {
                self.frames.clear();
                self.bytes = 0;
                self.valid = false;
            }
        }
        (self.seq, data)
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
    let mut produced = false;
    let mut failures: usize = 0;
    let mut asked: Option<Instant> = None;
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
                            produced = false;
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
                        failures += 1;
                        if !produced && failures >= TRIES && !next_encoder(&enc, &mut cmd, &mut failures).await {
                            return;
                        }
                        if !ask(&mut daemon_w, &mut asked).await {
                            return;
                        }
                    }
                }
            }
            p = next_packet(&mut session) => match p {
                Some(Ok(Packet::Config(avcc))) => {
                    let size = cmd.points.map_or((0, 0), |(w, h)| (w.min(h) as u32, w.max(h) as u32));
                    let (seq, cfg) = gop.lock().unwrap_or_else(|p| p.into_inner()).record_config(avcc, size, cmd.label);
                    let _ = tx.send((seq, HubEvent::Config(cfg)));
                }
                Some(Ok(Packet::Frame { key, data })) => {
                    produced = true;
                    failures = 0;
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
                    failures += 1;
                    if !produced && failures >= TRIES && !next_encoder(&enc, &mut cmd, &mut failures).await {
                        return;
                    }
                    if !ask(&mut daemon_w, &mut asked).await {
                        return;
                    }
                }
            },
            _ = wake_key.notified() => {
                // Only restart ffmpeg when this subscriber is alone; with sibling tabs active, let them keep the
                // shared stream running smoothly and let the lagging tab resume on the next GOP keyframe.
                if tx.receiver_count() <= 1 && asked.is_none_or(|t| t.elapsed() >= ASK_EVERY) {
                    session = None;
                    if !ask(&mut daemon_w, &mut asked).await {
                        return;
                    }
                }
            }
            _ = tick.tick() => {
                if session.is_none()
                    && asked.is_none_or(|t| t.elapsed() >= ASK_EVERY)
                    && !ask(&mut daemon_w, &mut asked).await
                {
                    return;
                }
            }
        }
    }
}

/// Streams a shared HEVC-to-H.264 subscription (`sub`) to one viewer page (`client`) with independent congestion
/// control (`acks` / `Flow`). A slow tab drops frames until the next keyframe without disrupting sibling tabs.
pub async fn serve_subscriber(
    sub: HevcSubscription,
    acks: Arc<Acks>,
    client: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) {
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

    if let Some(cfg) = &snap.config
        && let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, &ack_guard.id)
    {
        flow.sent(m.len(), Instant::now());
        if out_tx.send(m).await.is_err() {
            return;
        }
        sent_config_gen = cfg.generation;
        if snap.valid && !snap.frames.is_empty() {
            need_key = false;
            let replay_deadline = Instant::now() + Duration::from_secs(2);
            for (key, data) in &snap.frames {
                let m = message(if *key { 1 } else { 2 }, data);
                let len = m.len();
                let mut msg = Some(m);
                loop {
                    let now = Instant::now();
                    if acked.has_changed().unwrap_or(false) {
                        flow.ack(*acked.borrow_and_update(), now);
                    }
                    if flow.behind(now) {
                        need_key = true;
                        lagged = true;
                        wake_on_catchup = true;
                        break;
                    }
                    let Some(rem) = replay_deadline.checked_duration_since(now) else {
                        need_key = true;
                        lagged = true;
                        wake_on_catchup = true;
                        break;
                    };
                    let reserved = tokio::select! {
                        biased;
                        r = acked.changed() => {
                            if r.is_err() {
                                return;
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
                        Ok(Err(_)) => return,
                        Err(_) => {
                            need_key = true;
                            lagged = true;
                            wake_on_catchup = true;
                            break;
                        }
                    }
                }
                if need_key {
                    break;
                }
            }
        }
    }

    if !shared.alive.load(Ordering::Acquire) {
        return;
    }

    let mut recovery_tick = tokio::time::interval(Duration::from_millis(250));
    recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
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
                            if let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, &ack_guard.id) {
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
                                // If the encoder changed config while this tab was lagged, emit the latest config first.
                                let latest_cfg = shared.gop.lock().unwrap_or_else(|p| p.into_inner()).config.clone();
                                if let Some(cfg) = latest_cfg
                                    && cfg.generation != sent_config_gen
                                    && let Some(m) = config_message(&cfg.avcc, cfg.size, cfg.label, &ack_guard.id)
                                {
                                    flow.sent(m.len(), Instant::now());
                                    if out_tx.send(m).await.is_err() {
                                        return;
                                    }
                                    sent_config_gen = cfg.generation;
                                }
                                need_key = false;
                                lagged = false;
                                wake_on_catchup = false;
                            } else if flow.behind(now) {
                                need_key = true;
                                lagged = true;
                                wake_on_catchup = true;
                                continue;
                            }
                            let m = message(if key { 1 } else { 2 }, &data);
                            let len = m.len();
                            match out_tx.try_send(m) {
                                Ok(()) => flow.sent(len, now),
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
                let now = Instant::now();
                flow.ack(*acked.borrow_and_update(), now);
                if (lagged || wake_on_catchup) && !flow.behind(now) && out_tx.capacity() == QUEUE {
                    lagged = false;
                    if wake_on_catchup && shared.tx.receiver_count() <= 1 {
                        wake_on_catchup = false;
                        shared.wake_key.notify_one();
                    }
                }
            }
            _ = recovery_tick.tick() => {
                if (lagged || wake_on_catchup) && !flow.behind(Instant::now()) && out_tx.capacity() == QUEUE {
                    lagged = false;
                    if wake_on_catchup && shared.tx.receiver_count() <= 1 {
                        wake_on_catchup = false;
                        shared.wake_key.notify_one();
                    }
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
        assert!(snap2.valid && snap2.frames.len() == 1 && snap2.frames[0].1.as_slice() == [20]);
        // Oversized delta invalidates replay buffer to keep memory bounded.
        g.record_frame(false, vec![0; MAX_GOP_BYTES + 1]);
        let snap3 = g.snapshot();
        assert!(!snap3.valid && snap3.frames.is_empty());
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

        // Force broadcast lag while the subscriber is alone, then verify `wake_key` fires on catchup and a fresh
        // keyframe resumes delivery.
        let wake_wait = shared.wake_key.notified();
        tokio::pin!(wake_wait);
        for _ in 0..(HUB_BROADCAST + 4) {
            let (seq, data) = shared.gop.lock().unwrap().record_frame(false, vec![0x55; 4]);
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
}
