//! 启动 CoreDevice 屏幕媒体流。HID 事件只有在媒体流存在时才会被系统接受（否则静默丢弃），
//! 所以 HID 会话期间要一直持有它。
//!
//! 流本身是手机硬件编码的 HEVC（RTP，payload type 100，不加密），约 60 帧/秒、原生分辨率（宽高补到 16 的倍数，
//! 1320×2868 的屏编成 1328×2896）。收下来还原成一帧帧的 Annex-B（[`ScreenFeed`]），给控制台当画面用；
//! 没人订阅时照样收、照样解包（便宜），只是不往外发。
//!
//! 回传给手机的 RTCP 照 Device Hub 的做法（上游 idevice 抓包整理）：每收完一帧回一个帧确认，每 50 毫秒一个 RCTL，
//! 每秒一个接收报告。上游说不回 RCTL 的话，剧烈运动时编码器和接收端的参考帧会对不上、画面花掉而解码不报错。
//! 关键帧只在开头有一个（KeyFrameInterval 0），之后要靠 PLI/FIR 请求（实测 15～20 毫秒后到）。
//!
//! 码率上限在起流时协商（[`FULL_BITRATE`]，弱网模式 [`LOW_BANDWIDTH_BITRATE`]），之后改不了：换上限要关掉 HID 会话重开。
//! 手机实测只认上限：报价里写更小的分辨率，它照样编原生分辨率；帧率也不随上限变（约 60 帧/秒，见 [`build_screen_video_offer`]）。
//!
//! 起流部分移植自 idevice v0.1.68 `tools/src/coredevice_stream.rs`（MIT，Copyright Jackson Coxson），
//! 去掉了日志输出和应答转储，错误改成 `DeviceError`。

use idevice::{
    ReadWrite, RsdService,
    core_device::{
        CallInfoBlob, DEFAULT_SCREEN_VIDEO_BITRATE, DisplayServiceClient, RtpPacket, build_frame_ack,
        build_keyframe_request, build_liveness, build_rctl, build_screen_audio_offer, build_screen_video_offer,
        build_start_audio_parameters, build_start_video_parameters, is_rtcp,
    },
    rsd::RsdHandshake,
    tcp::handle::{AdapterHandle, UdpSocketHandle},
};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc};

use crate::{DeviceError, Result, limit};

/// 每一步的时限。超时不能在外层直接取消：音频流可能已经起来了，必须走到 stop
const STEP: Duration = Duration::from_secs(10);

/// 我们（控制端）支持的特性，不是设备的。Device Hub 屏幕共享发 140；
/// 发设备的掩码会让协商出无效的视频配置。
const CLIENT_SUPPORTED_FEATURES: u64 = 140;

/// CoreDevice display media stream mode used to keep a native HID session alive on iOS 27+.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaMode {
    /// Audio + HEVC video stream capped at `max_bitrate` bit/s (required for live viewer / recording).
    Full { max_bitrate: u32 },
    /// Audio-only keepalive stream without starting the phone's HEVC encoder (verified on iOS 27.3).
    /// Drops hardware video encoding overhead while still authorizing HID touch/key events.
    AudioOnly,
}

impl MediaMode {
    /// Returns whether this mode omits the video stream (`AudioOnly`).
    pub const fn is_audio_only(self) -> bool {
        matches!(self, Self::AudioOnly)
    }

    /// Returns the video bitrate cap (`0` for [`Self::AudioOnly`]).
    pub const fn max_bitrate(self) -> u32 {
        match self {
            Self::Full { max_bitrate } => max_bitrate,
            Self::AudioOnly => 0,
        }
    }
}

/// Resolves the effective [`MediaMode`] for `display`: non-primary foldable displays
/// (`!display.primary && display.id != DEFAULT_HID_DISPLAY`) require binding the video stream's `displayId`,
/// so [`MediaMode::AudioOnly`] automatically falls back to [`MediaMode::Full`] at [`FULL_BITRATE`].
pub fn effective_media_mode(requested: MediaMode, display: Option<&crate::display::DeviceDisplay>) -> MediaMode {
    if requested.is_audio_only() && display.is_some_and(|d| !d.primary && d.id != crate::display::DEFAULT_HID_DISPLAY) {
        return MediaMode::Full { max_bitrate: FULL_BITRATE };
    }
    requested
}

/// 活着的媒体流。UDP 套接字必须一直绑定，丢掉就会解绑端口。
///
/// 手机按码率不停地发 RTP 包，jktcp 给每个 UDP 端口的是无界队列：不读的话包一直堆在内存里，HID 会话开多久就
/// 堆多久。`receive` 任务一直读：音频丢掉，视频（在 [`MediaMode::Full`] 下）解包成帧（[`ScreenFeed`]），随媒体流结束
pub(crate) struct ScreenMediaStream {
    client: DisplayServiceClient<Box<dyn ReadWrite>>,
    receive: tokio::task::JoinHandle<()>,
    feed: Option<ScreenFeed>,
}

impl Drop for ScreenMediaStream {
    fn drop(&mut self) {
        // 任务持有两个套接字：中止后它们随之释放、解绑端口；订阅者随之收到流结束
        self.receive.abort();
    }
}

/// 一帧画面：Annex-B（起始码分隔的 NAL），关键帧前面带着 VPS/SPS/PPS（手机按请求补发的关键帧不带，这里补上），
/// 所以从任何一个关键帧开始都能解
#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub key: bool,
    pub data: Arc<Vec<u8>>,
}

/// 屏幕媒体流的画面：订阅（[`Self::subscribe`]）拿到之后的每一帧，要关键帧用 [`Self::request_keyframe`]。
/// 克隆便宜；HID 会话关掉（媒体流停止）后订阅者收到 `Closed`。所以这里只留弱引用：持有 feed 的订阅者
/// 要是握着发送端，通道就永远不关，媒体流换掉后它一直等不到帧
#[derive(Clone)]
pub struct ScreenFeed {
    frames: broadcast::WeakSender<ScreenFrame>,
    keyframe: mpsc::UnboundedSender<()>,
}

impl ScreenFeed {
    /// `None`: the media stream has stopped
    pub fn subscribe(&self) -> Option<broadcast::Receiver<ScreenFrame>> {
        self.frames.upgrade().map(|f| f.subscribe())
    }

    /// 请手机尽快发一个关键帧（新订阅者、跟不上丢了帧时）
    pub fn request_keyframe(&self) {
        let _ = self.keyframe.send(());
    }
}

/// 一秒多的帧：订阅者落后更多就收到 `Lagged`，要从下一个关键帧接着来
const FEED_CAPACITY: usize = 90;
/// 关键帧请求最多这么频繁（PLI/FIR 每个都会让手机编一个 15～50 KB 的关键帧）
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);

/// Drains audio RTP packets for an [`MediaMode::AudioOnly`] keepalive stream so jktcp's unbounded UDP
/// queue never accumulates packets in memory.
fn receive_audio_only(audio: UdpSocketHandle) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { while audio.recv().await.is_ok() {} })
}

/// 收两个套接字上的数据，直到它们关闭：音频丢掉；视频解包、组帧、发给订阅者，并回传 RTCP（见模块说明）
fn receive(
    audio: UdpSocketHandle,
    video: UdpSocketHandle,
    our_ssrc: u32,
    frames: broadcast::Sender<ScreenFrame>,
    mut keyframe: mpsc::UnboundedReceiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut pipe = VideoPipeline::new();
        // 手机发 RTP 的端口（RTCP 回到这里），收到第一个包才知道
        let mut device_port = 0u16;
        let (mut media_ssrc, mut first_seq, mut last_seq) = (0u32, None::<u16>, 0u16);
        let (mut received, mut fir_seq) = (0u16, 0u8);
        let mut last_keyframe_ask = None::<Instant>;
        let mut keyframe_wanted = false;
        let start = Instant::now();
        let mut rctl = tokio::time::interval(Duration::from_millis(50));
        let mut report = tokio::time::interval(Duration::from_secs(1));
        loop {
            // mpsc 的接收可以安全取消：没收完的包留在队列里，下一轮照样读到
            tokio::select! {
                r = audio.recv() => if r.is_err() { return },
                r = video.recv() => {
                    let Ok(dg) = r else { return };
                    if is_rtcp(&dg.data) {
                        continue;
                    }
                    let Some(p) = RtpPacket::parse(&dg.data) else { continue };
                    device_port = dg.source_port;
                    media_ssrc = p.ssrc;
                    if first_seq.is_none() {
                        first_seq = Some(p.sequence_number);
                        last_seq = p.sequence_number;
                    } else if seq_less_than(last_seq, p.sequence_number) {
                        last_seq = p.sequence_number;
                    }
                    // 没人订阅时照样解包、扫一遍 NAL（要记参数集、数帧回确认），但不复制成帧、不进广播队列（新订阅者会要关键帧，参数集补在它前面）
                    let watched = frames.receiver_count() > 0;
                    for done in pipe.push(p.sequence_number, p.timestamp, p.marker, p.payload, watched) {
                        if let Some(ts) = done.ack_ts {
                            received = received.wrapping_add(1);
                            let _ = video.send_to(device_port, build_frame_ack(our_ssrc, ts)).await;
                        }
                        if let Some(f) = done.frame {
                            let _ = frames.send(f);
                        }
                    }
                    if pipe.take_keyframe_wanted() {
                        keyframe_wanted = true;
                    }
                }
                r = keyframe.recv() => {
                    if r.is_none() {
                        return;
                    }
                    keyframe_wanted = true;
                }
                _ = rctl.tick() => {
                    for done in pipe.flush_expired(Instant::now()) {
                        if let Some(ts) = done.ack_ts {
                            received = received.wrapping_add(1);
                            let _ = video.send_to(device_port, build_frame_ack(our_ssrc, ts)).await;
                        }
                        if let Some(f) = done.frame {
                            let _ = frames.send(f);
                        }
                    }
                    if pipe.take_keyframe_wanted() {
                        keyframe_wanted = true;
                    }
                    if device_port != 0 {
                        let clock = (start.elapsed().as_millis() & 0xffff) as u16;
                        let rel = last_seq.wrapping_sub(first_seq.unwrap_or(last_seq));
                        let _ = video.send_to(device_port, build_rctl(our_ssrc, clock, received, rel)).await;
                    }
                }
                _ = report.tick() => {
                    if device_port != 0 {
                        let _ = video.send_to(device_port, build_liveness(our_ssrc, "iphone-control", &[])).await;
                    }
                }
            }
            if keyframe_wanted && device_port != 0 && last_keyframe_ask.is_none_or(|t| t.elapsed() >= KEYFRAME_EVERY) {
                keyframe_wanted = false;
                last_keyframe_ask = Some(Instant::now());
                fir_seq = fir_seq.wrapping_add(1);
                let ask = build_keyframe_request(our_ssrc, "iphone-control", media_ssrc, &[], fir_seq);
                let _ = video.send_to(device_port, ask).await;
            }
        }
    })
}

/// RTP reorder buffer bound (matches RFC 7798 / `idevice`).
const MAX_REORDER_BUFFER: usize = 128;
/// Maximum subsequent packets to hold a parameter-less initial IDR keyframe before expiring and requesting a new one.
const STARTUP_KEY_HOLD_PACKETS: usize = 8;
/// Maximum wall-clock time to hold a parameter-less initial IDR keyframe waiting for late startup VPS/SPS/PPS packets.
const STARTUP_KEY_HOLD_WINDOW: Duration = Duration::from_millis(150);
const HEVC_NAL_HEADER_LEN: usize = 2;
const NAL_TYPE_AP: u8 = 48;
const NAL_TYPE_FU: u8 = 49;

/// Modular 16-bit RTP sequence comparison (RFC 1982): true if `a` precedes `b`.
#[inline]
fn seq_less_than(a: u16, b: u16) -> bool {
    let diff = b.wrapping_sub(a);
    diff != 0 && diff < 0x8000
}

struct ReorderPacket {
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
}

/// One frame completed in RTP sequence order by [`VideoPipeline`].
struct CompletedFrame {
    /// Annex-B frame to broadcast (`None` when `watched` was false).
    frame: Option<ScreenFrame>,
    /// RTP timestamp to acknowledge via RTCP frame-ack (`Some` when closed by the frame's RTP marker bit).
    ack_ts: Option<u32>,
}

/// Initial IDR keyframe that completed before full VPS/SPS/PPS parameter sets arrived.
///
/// Held within bounded packet/time limits ([`STARTUP_KEY_HOLD_PACKETS`], [`STARTUP_KEY_HOLD_WINDOW`]) so late startup
/// parameter packets belonging to this exact `timestamp` can complete this first frame instead of ACKing an undecodable
/// picture or applying parameters from a later keyframe with different codec settings.
struct PendingStartupKey {
    timestamp: u32,
    ack_ts: Option<u32>,
    data: Vec<u8>,
    watched: bool,
    /// Parameter sets collected strictly for `timestamp` (`[VPS, SPS, PPS]`, each with a 4-byte Annex-B start code).
    params: [Option<Vec<u8>>; 3],
    since: Instant,
    packets_since: usize,
    trailing: Vec<PendingTrailing>,
}

/// Frames assembled while [`PendingStartupKey`] is waiting for its startup parameter sets.
enum PendingTrailing {
    Delta(CompletedFrame),
    /// A follow-up keyframe that arrived before full parameter sets were available; validated and configured (or
    /// dropped without ACK) when the pending startup hold resolves.
    UnconfiguredKey {
        ack_ts: Option<u32>,
        data: Vec<u8>,
        watched: bool,
        has_own_params: bool,
    },
}

/// Single-layer RTP reorderer + RFC 7798 HEVC depacketizer + frame assembler.
///
/// Reorders out-of-order RTP packets in modular 16-bit sequence order while keeping each packet's `(timestamp, marker)`
/// intact, depacketizes single/AP/FU NAL units directly into [`Assembler`] (zero-copy on the in-order hot path, without
/// double-buffering through a second reorder queue), and after any sequence gap skips packets until a contiguous
/// timestamp transition confirms a clean new picture start so partial pictures are never broadcast or ACKed.
struct VideoPipeline {
    reorder: BTreeMap<u16, ReorderPacket>,
    next_seq: Option<u16>,
    /// Wall-clock start of buffering startup packets in `reorder` before `next_seq` is established (e.g. a first
    /// packet carrying SPS/PPS+slices without VPS or a trailing slice); bounded by [`STARTUP_KEY_HOLD_WINDOW`].
    startup_reorder_since: Option<Instant>,
    fu_buffer: Vec<u8>,
    fu_active: bool,
    asm: Assembler,
    /// Timestamp whose picture may have lost leading packets across a sequence gap (or an orphan FU continuation);
    /// all remaining packets with this timestamp are skipped until a contiguous packet with a new timestamp confirms
    /// the start of a complete picture.
    skip_corrupt_ts: Option<u32>,
    keyframe_wanted: bool,
    /// True once the initial startup keyframe has been resolved (either completed with full params or expired).
    startup_key_resolved: bool,
    pending_startup_key: Option<PendingStartupKey>,
}

impl VideoPipeline {
    fn new() -> Self {
        Self {
            reorder: BTreeMap::new(),
            next_seq: None,
            startup_reorder_since: None,
            fu_buffer: Vec::new(),
            fu_active: false,
            asm: Assembler::default(),
            skip_corrupt_ts: None,
            keyframe_wanted: false,
            startup_key_resolved: false,
            pending_startup_key: None,
        }
    }

    fn reset_fu(&mut self) {
        self.fu_active = false;
        self.fu_buffer.clear();
    }

    fn push(&mut self, seq: u16, timestamp: u32, marker: bool, payload: &[u8], watched: bool) -> Vec<CompletedFrame> {
        self.push_at(seq, timestamp, marker, payload, watched, Instant::now())
    }

    fn push_at(
        &mut self,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        watched: bool,
        now: Instant,
    ) -> Vec<CompletedFrame> {
        let mut out = self.flush_expired(now);
        let next = match self.next_seq {
            Some(n) => n,
            None => {
                // Before the initial sequence number is established, do not lock `next_seq` on a packet that clearly
                // starts mid-picture (trailing slice with `first_slice_segment_in_pic_flag == 0`, an FU continuation
                // fragment, or SPS/PPS without VPS): buffer it for at most `STARTUP_KEY_HOLD_WINDOW` so an out-of-order
                // VPS / first slice / start fragment can still reassemble the complete initial keyframe instead of
                // emitting/ACKing an undecodable picture and dropping the earlier packet.
                if payload_starts_mid_picture(payload) || payload_has_sps_or_pps_without_vps(payload) {
                    if self.reorder.len() >= MAX_REORDER_BUFFER {
                        self.reorder.clear();
                        self.startup_reorder_since = None;
                        self.keyframe_wanted = true;
                    }
                    self.startup_reorder_since.get_or_insert(now);
                    self.reorder.entry(seq).or_insert_with(|| ReorderPacket {
                        timestamp,
                        marker,
                        payload: payload.to_vec(),
                    });
                    return out;
                }
                self.startup_reorder_since = None;
                let mut discarded_vcl = false;
                let mut dropped_payloads = Vec::new();
                self.reorder.retain(|&k, pkt| {
                    let keep = !seq_less_than(k, seq);
                    if !keep {
                        dropped_payloads.push((pkt.timestamp, std::mem::take(&mut pkt.payload)));
                    }
                    keep
                });
                for (dropped_ts, dropped) in dropped_payloads {
                    if !is_param_only_payload(&dropped) {
                        discarded_vcl = true;
                    }
                    if dropped_ts == timestamp && !self.asm.has_valid_params() {
                        self.harvest_param_sets_at(&dropped, dropped_ts);
                    }
                }
                if discarded_vcl {
                    self.keyframe_wanted = true;
                }
                self.next_seq = Some(seq);
                seq
            }
        };
        if seq_less_than(seq, next) {
            // Late arrival before `next`: only parameter sets matching the pending startup keyframe's own timestamp
            // may complete that held keyframe; otherwise harvest missing parameter sets for future keyframes without
            // overwriting already-valid newer codec parameters.
            let matched_pending = if let Some(pending) = self.pending_startup_key.as_mut()
                && timestamp == pending.timestamp
            {
                collect_param_sets_into(&mut pending.params, payload);
                Some(params_complete_and_valid(&pending.params))
            } else {
                None
            };
            if !self.asm.has_valid_params() {
                self.harvest_param_sets_at(payload, timestamp);
            }
            if matched_pending == Some(true) {
                self.try_complete_pending_startup_key(watched, &mut out);
            }
            return out;
        }

        if let Some(pending) = &mut self.pending_startup_key {
            pending.packets_since += 1;
        }

        if seq == next {
            // In-order fast path: depacketize directly from the incoming slice without copying into `reorder`.
            self.next_seq = Some(next.wrapping_add(1));
            self.process_ordered(timestamp, marker, payload, watched, now, &mut out);
            self.drain_in_order(watched, now, &mut out);
            self.expire_startup_if_bounded(now, &mut out);
            return out;
        }

        self.reorder.entry(seq).or_insert_with(|| ReorderPacket { timestamp, marker, payload: payload.to_vec() });
        self.drain_in_order(watched, now, &mut out);

        // Stalled on a lost packet: skip the gap to the earliest buffered packet in modular 16-bit sequence order.
        if self.reorder.len() > MAX_REORDER_BUFFER
            && let Some(next) = self.next_seq
            && let Some(earliest) = self.reorder.keys().copied().min_by_key(|&k| k.wrapping_sub(next))
        {
            let earliest_ts = self.reorder[&earliest].timestamp;
            self.asm.abort_current();
            self.reset_fu();
            // Even if no frame was in progress in `asm`, the missing packet(s) before `earliest` may have carried the
            // leading slice(s) of `earliest_ts`. Skip `earliest_ts` until a contiguous new timestamp confirms a clean
            // picture start.
            self.skip_corrupt_ts = Some(earliest_ts);
            self.keyframe_wanted = true;
            self.next_seq = Some(earliest);
            self.reorder.retain(|&k, _| !seq_less_than(k, earliest));
            self.drain_in_order(watched, now, &mut out);
        }

        self.expire_startup_if_bounded(now, &mut out);
        out
    }

    /// Expires any held parameter-less startup keyframe or pre-sync startup reorder buffer whose hold window has
    /// elapsed without receiving full VPS/SPS/PPS (or the missing leading packet).
    fn flush_expired(&mut self, now: Instant) -> Vec<CompletedFrame> {
        let mut out = Vec::new();
        if self.next_seq.is_none()
            && let Some(since) = self.startup_reorder_since
            && now.saturating_duration_since(since) >= STARTUP_KEY_HOLD_WINDOW
        {
            self.reorder.clear();
            self.startup_reorder_since = None;
            self.keyframe_wanted = true;
        }
        if self
            .pending_startup_key
            .as_ref()
            .is_some_and(|p| now.saturating_duration_since(p.since) >= STARTUP_KEY_HOLD_WINDOW)
        {
            self.expire_pending_startup_key(&mut out);
        }
        out
    }

    fn expire_startup_if_bounded(&mut self, now: Instant, out: &mut Vec<CompletedFrame>) {
        if self.pending_startup_key.as_ref().is_some_and(|p| {
            p.packets_since >= STARTUP_KEY_HOLD_PACKETS
                || now.saturating_duration_since(p.since) >= STARTUP_KEY_HOLD_WINDOW
        }) {
            self.expire_pending_startup_key(out);
        }
    }

    fn expire_pending_startup_key(&mut self, out: &mut Vec<CompletedFrame>) {
        let Some(pending) = self.pending_startup_key.take() else {
            return;
        };
        // Drop the undecodable parameter-less startup keyframe (and any queued unconfigured keyframes) without
        // emitting or ACKing them, and ask the phone for a fresh keyframe.
        self.startup_key_resolved = true;
        self.keyframe_wanted = true;
        for item in pending.trailing {
            match item {
                PendingTrailing::Delta(done) => out.push(done),
                PendingTrailing::UnconfiguredKey { .. } => {
                    self.keyframe_wanted = true;
                }
            }
        }
    }

    fn try_complete_pending_startup_key(&mut self, watched_now: bool, out: &mut Vec<CompletedFrame>) {
        if !self.pending_startup_key.as_ref().is_some_and(|p| params_complete_and_valid(&p.params)) {
            return;
        }
        let Some(pending) = self.pending_startup_key.take() else {
            return;
        };
        if !self.asm.has_valid_params() {
            self.asm.merge_missing_params(&pending.params, pending.timestamp);
        }
        let Some(configured_first) = prepend_params(&pending.params, &pending.data) else {
            self.startup_key_resolved = true;
            self.keyframe_wanted = true;
            return;
        };
        if !hevc_has_parameter_sets(&configured_first) || hevc_codec(&configured_first).is_none() {
            self.startup_key_resolved = true;
            self.keyframe_wanted = true;
            return;
        }
        let frame = if pending.watched || watched_now {
            Some(ScreenFrame { key: true, data: Arc::new(configured_first) })
        } else {
            None
        };
        self.startup_key_resolved = true;
        out.push(CompletedFrame { frame, ack_ts: pending.ack_ts });

        let mut chain_broken = false;
        for item in pending.trailing {
            match item {
                PendingTrailing::Delta(done) => {
                    if !chain_broken {
                        out.push(done);
                    }
                }
                PendingTrailing::UnconfiguredKey { ack_ts, data, watched, has_own_params } => {
                    if !has_own_params
                        && let Some(configured) = prepend_params(&pending.params, &data)
                        && hevc_has_parameter_sets(&configured)
                        && hevc_codec(&configured).is_some()
                    {
                        chain_broken = false;
                        let frame = if watched || watched_now {
                            Some(ScreenFrame { key: true, data: Arc::new(configured) })
                        } else {
                            None
                        };
                        out.push(CompletedFrame { frame, ack_ts });
                    } else {
                        // Follow-up keyframe lacks a verified compatible codec configuration: drop without ACK, skip
                        // deltas depending on it, and request a fresh keyframe.
                        chain_broken = true;
                        self.keyframe_wanted = true;
                    }
                }
            }
        }
    }

    fn drain_in_order(&mut self, watched: bool, now: Instant, out: &mut Vec<CompletedFrame>) {
        while let Some(next) = self.next_seq {
            let Some(pkt) = self.reorder.remove(&next) else {
                break;
            };
            self.next_seq = Some(next.wrapping_add(1));
            self.process_ordered(pkt.timestamp, pkt.marker, &pkt.payload, watched, now, out);
        }
    }

    fn emit_assembled(
        &mut self,
        assembled: Assembled,
        ack_ts: Option<u32>,
        now: Instant,
        out: &mut Vec<CompletedFrame>,
    ) {
        match assembled {
            Assembled::PendingStartupKey { timestamp, data, watched, params } => {
                if self.pending_startup_key.is_some() {
                    self.expire_pending_startup_key(out);
                }
                self.pending_startup_key = Some(PendingStartupKey {
                    timestamp,
                    ack_ts,
                    data,
                    watched,
                    params,
                    since: now,
                    packets_since: 0,
                    trailing: Vec::new(),
                });
            }
            Assembled::UnconfiguredKey { data, watched, has_own_params } => {
                if let Some(pending) = &mut self.pending_startup_key {
                    pending.trailing.push(PendingTrailing::UnconfiguredKey { ack_ts, data, watched, has_own_params });
                } else {
                    self.keyframe_wanted = true;
                }
            }
            Assembled::Ready { frame, key } => {
                if key {
                    self.startup_key_resolved = true;
                    // A fresh complete keyframe supersedes any stale parameter-less startup keyframe and its deltas.
                    self.pending_startup_key = None;
                    out.push(CompletedFrame { frame, ack_ts });
                } else if let Some(pending) = &mut self.pending_startup_key {
                    pending.trailing.push(PendingTrailing::Delta(CompletedFrame { frame, ack_ts }));
                } else {
                    out.push(CompletedFrame { frame, ack_ts });
                }
            }
        }
    }

    fn process_ordered(
        &mut self,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        watched: bool,
        now: Instant,
        out: &mut Vec<CompletedFrame>,
    ) {
        if let Some(corrupt_ts) = self.skip_corrupt_ts {
            if timestamp == corrupt_ts {
                return;
            }
            // Strict sequence continuity across a timestamp boundary confirms a clean new picture start.
            self.skip_corrupt_ts = None;
        }

        if self.asm.timestamp.is_some_and(|t| t != timestamp) {
            let unfinished_fu = self.fu_active;
            self.reset_fu();
            if unfinished_fu {
                // The previous picture's fragment never ended: drop it rather than complete a partial picture.
                self.asm.abort_current();
                self.keyframe_wanted = true;
            }
            let hold_startup = !self.startup_key_resolved && self.pending_startup_key.is_none();
            let queue_unconfigured = self.pending_startup_key.is_some();
            if let Some(a) = self.asm.new_timestamp_for_pipeline(timestamp, watched, hold_startup, queue_unconfigured) {
                self.emit_assembled(a, None, now, out);
            }
        } else {
            self.asm.timestamp = Some(timestamp);
        }

        if !self.depacketize(timestamp, payload) {
            return;
        }
        // Only a parameter-only packet carrying the exact same RTP timestamp as the held startup keyframe may
        // complete that held frame; parameters belonging to a newer keyframe (different timestamp) must never be
        // retroactively applied to the older picture.
        if let Some(pending) = self.pending_startup_key.as_mut()
            && timestamp == pending.timestamp
            && is_param_only_payload(payload)
        {
            collect_param_sets_into(&mut pending.params, payload);
            if params_complete_and_valid(&pending.params) {
                self.try_complete_pending_startup_key(watched, out);
            }
        }

        if marker {
            if self.fu_active {
                // Frame ended mid-FU (missing end fragment): drop partial picture and request a keyframe.
                self.reset_fu();
                self.asm.abort_current();
                self.keyframe_wanted = true;
            } else {
                let hold_startup = !self.startup_key_resolved && self.pending_startup_key.is_none();
                let queue_unconfigured = self.pending_startup_key.is_some();
                if let Some(a) = self.asm.complete_for_pipeline(watched, hold_startup, queue_unconfigured) {
                    self.emit_assembled(a, Some(timestamp), now, out);
                }
            }
        }
        if self.asm.take_dropped() || self.asm.take_keyframe_needed() {
            self.keyframe_wanted = true;
        }
    }

    /// Extracts HEVC parameter-set NAL units (VPS=32, SPS=33, PPS=34) from a late single-NAL or aggregation packet
    /// without altering the ordered VCL assembly state.
    fn harvest_param_sets_at(&mut self, payload: &[u8], timestamp: u32) {
        if payload.len() < HEVC_NAL_HEADER_LEN {
            return;
        }
        match (payload[0] >> 1) & 0x3f {
            32..=34 => self.asm.record_param_nal_at(payload, timestamp),
            NAL_TYPE_AP => {
                for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                    self.asm.record_param_nal_at(nal, timestamp);
                }
            }
            _ => {}
        }
    }

    /// Depacketizes one RFC 7798 HEVC RTP payload into `self.asm`. Returns `false` if this packet revealed a missing
    /// fragment and the whole current timestamp was marked corrupt.
    fn depacketize(&mut self, timestamp: u32, payload: &[u8]) -> bool {
        if payload.len() < HEVC_NAL_HEADER_LEN {
            return true;
        }
        let ntype = (payload[0] >> 1) & 0x3f;
        match ntype {
            NAL_TYPE_AP => {
                if self.fu_active {
                    // An aggregation packet cannot continue an open fragment: the rest of this picture is corrupt.
                    return self.corrupt_timestamp(timestamp);
                }
                self.reset_fu();
                for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                    self.asm.push_nal(nal);
                }
            }
            NAL_TYPE_FU => {
                if payload.len() < HEVC_NAL_HEADER_LEN + 1 {
                    return true;
                }
                let fu_header = payload[2];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                let fu_type = fu_header & 0x3f;
                let frag = &payload[3..];
                if start {
                    if self.fu_active {
                        // A new fragment started before the previous one ended: the picture is incomplete.
                        return self.corrupt_timestamp(timestamp);
                    }
                    let b0 = (payload[0] & 0x81) | (fu_type << 1);
                    let b1 = payload[1];
                    self.fu_buffer.clear();
                    self.fu_buffer.push(b0);
                    self.fu_buffer.push(b1);
                    self.fu_buffer.extend_from_slice(frag);
                    self.fu_active = true;
                } else if self.fu_active {
                    if self.fu_buffer.len() + frag.len() > MAX_FRAME_BYTES {
                        self.reset_fu();
                        self.asm.mark_overflow();
                        self.keyframe_wanted = true;
                        return true;
                    }
                    self.fu_buffer.extend_from_slice(frag);
                } else {
                    // Orphan middle/end fragment without a start fragment: the leading part of this frame is missing.
                    return self.corrupt_timestamp(timestamp);
                }
                if end && self.fu_active {
                    self.fu_active = false;
                    self.asm.push_nal(&self.fu_buffer);
                    self.fu_buffer.clear();
                }
            }
            _ => {
                if self.fu_active {
                    // A NAL unit interrupting an open fragment means the fragment's end was lost: skip the picture.
                    return self.corrupt_timestamp(timestamp);
                }
                self.reset_fu();
                self.asm.push_nal(payload);
            }
        }
        true
    }

    /// Drops the partial picture after a fragment was interrupted, skips the rest of `timestamp` and asks for a
    /// fresh keyframe. Always returns `false` for [`Self::depacketize`].
    fn corrupt_timestamp(&mut self, timestamp: u32) -> bool {
        self.reset_fu();
        self.asm.abort_current();
        self.skip_corrupt_ts = Some(timestamp);
        self.keyframe_wanted = true;
        false
    }

    fn take_keyframe_wanted(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }
}

/// 一帧最多这么大。手机的关键帧几十 KB 到一两 MB；超过就是丢了 marker 又一直是同一个时间戳之类的坏数据
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Stores a single raw HEVC parameter-set NAL (VPS=32, SPS=33, PPS=34) with an Annex-B 4-byte start code.
fn record_param_into(params: &mut [Option<Vec<u8>>; 3], raw_nal: &[u8]) -> Option<usize> {
    let t = raw_nal.first().map(|b| (b >> 1) & 0x3f)?;
    if !(32..=34).contains(&t) {
        return None;
    }
    let idx = usize::from(t - 32);
    let slot = &mut params[idx];
    if slot.as_deref().and_then(|s| s.strip_prefix(&[0, 0, 0, 1])) != Some(raw_nal) {
        let mut annexb = Vec::with_capacity(4 + raw_nal.len());
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(raw_nal);
        *slot = Some(annexb);
    }
    Some(idx)
}

/// Zero-allocation iterator over length-prefixed NAL units inside an RFC 7798 HEVC Aggregation Packet (AP, type 48).
/// Yields `Ok(nal)` for each complete NAL unit and a single terminal `Err(())` if a length prefix extends past the end
/// of `payload`, so strict callers (like [`is_param_only_payload`]) can reject truncated packets while tolerant callers
/// stop at the last complete NAL.
struct ApNals<'a> {
    payload: &'a [u8],
    off: usize,
}

impl<'a> Iterator for ApNals<'a> {
    type Item = std::result::Result<&'a [u8], ()>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.off + 2 > self.payload.len() {
            return None;
        }
        let size = u16::from_be_bytes([self.payload[self.off], self.payload[self.off + 1]]) as usize;
        self.off += 2;
        match self.off.checked_add(size).and_then(|end| self.payload.get(self.off..end)) {
            Some(nal) => {
                self.off += size;
                Some(Ok(nal))
            }
            None => {
                self.off = self.payload.len();
                Some(Err(()))
            }
        }
    }
}

fn ap_nals(payload: &[u8]) -> ApNals<'_> {
    ApNals { payload, off: HEVC_NAL_HEADER_LEN }
}

/// Extracts HEVC parameter-set NAL units (VPS=32, SPS=33, PPS=34) from a single-NAL or aggregation RTP payload into
/// `params`.
fn collect_param_sets_into(params: &mut [Option<Vec<u8>>; 3], payload: &[u8]) {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return;
    }
    match (payload[0] >> 1) & 0x3f {
        32..=34 => {
            let _ = record_param_into(params, payload);
        }
        NAL_TYPE_AP => {
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                let _ = record_param_into(params, nal);
            }
        }
        _ => {}
    }
}

/// Returns `true` when `[VPS, SPS, PPS]` are all present and SPS yields a valid WebCodecs HEVC codec string.
fn params_complete_and_valid(params: &[Option<Vec<u8>>; 3]) -> bool {
    params.iter().all(Option::is_some) && params[1].as_deref().is_some_and(|sps| hevc_codec(sps).is_some())
}

/// Prepends `[VPS, SPS, PPS]` in order before all non-parameter NAL units of `raw_data`.
fn prepend_params(params: &[Option<Vec<u8>>; 3], raw_data: &[u8]) -> Option<Vec<u8>> {
    if !params_complete_and_valid(params) {
        return None;
    }
    let mut v: Vec<u8> = params.iter().flatten().flatten().copied().collect();
    v.extend(
        nal_units(raw_data)
            .into_iter()
            .filter(|n| !matches!(nal_type(n), Some(32..=34)))
            .flat_map(|n| n.iter().copied()),
    );
    Some(v)
}

/// 把解包器吐出的 Annex-B 攒成一帧：帧以 RTP marker 结束（或下一帧的时间戳开始）。记下最近的参数集，补到没带它们
/// 的关键帧前面
#[derive(Default)]
struct Assembler {
    current: Vec<u8>,
    timestamp: Option<u32>,
    /// 最近一次见到的 VPS、SPS、PPS（各自带起始码）
    params: [Option<Vec<u8>>; 3],
    /// RTP timestamp from which each slot in `params` was last recorded.
    param_ts: [Option<u32>; 3],
    /// 这一帧超过了 [`MAX_FRAME_BYTES`]：丢掉，到下一帧再收
    overflow: bool,
    /// 丢过超大的帧，还没告诉调用方（它要请手机补一个关键帧）
    dropped: bool,
    /// A keyframe completed without valid full VPS/SPS/PPS parameter sets: ask the phone for a fresh decodable keyframe.
    need_keyframe: bool,
}

/// Outcome of finishing one frame inside [`Assembler::complete_for_pipeline`].
enum Assembled {
    /// Complete frame ready for broadcast/accounting (`frame` is `None` when `watched` was false).
    /// Keyframes in this variant always carry valid VPS/SPS/PPS configuration.
    Ready { frame: Option<ScreenFrame>, key: bool },
    /// Initial startup IDR keyframe completed before all VPS/SPS/PPS parameter sets arrived; hold briefly so late
    /// startup parameter packets for this exact `timestamp` can complete this same frame.
    PendingStartupKey { timestamp: u32, data: Vec<u8>, watched: bool, params: [Option<Vec<u8>>; 3] },
    /// Follow-up keyframe completed while a startup keyframe is already pending and full parameter sets are still
    /// missing; validated once the pending startup hold resolves.
    UnconfiguredKey { data: Vec<u8>, watched: bool, has_own_params: bool },
}

enum KeyPolicy {
    #[cfg(test)]
    RawTest,
    Pipeline {
        hold_startup: bool,
        queue_unconfigured: bool,
    },
}

impl Assembler {
    fn has_valid_params(&self) -> bool {
        params_complete_and_valid(&self.params)
    }

    fn merge_missing_params(&mut self, src: &[Option<Vec<u8>>; 3], timestamp: u32) {
        for (idx, item) in src.iter().enumerate() {
            if self.params[idx].is_none()
                && let Some(p) = item
            {
                self.params[idx] = Some(p.clone());
                self.param_ts[idx] = Some(timestamp);
            }
        }
    }

    /// Prepends cached `[VPS, SPS, PPS]` in order before all non-parameter NAL units of `raw_data` (used by unit tests
    /// that build synthetic minimal parameter sets).
    #[cfg(test)]
    fn with_prepended_params_unchecked(&self, raw_data: &[u8]) -> Option<Vec<u8>> {
        if !self.params.iter().all(Option::is_some) {
            return None;
        }
        let mut v: Vec<u8> = self.params.iter().flatten().flatten().copied().collect();
        v.extend(
            nal_units(raw_data)
                .into_iter()
                .filter(|n| !matches!(nal_type(n), Some(32..=34)))
                .flat_map(|n| n.iter().copied()),
        );
        Some(v)
    }

    /// Stores a single raw HEVC parameter-set NAL (VPS=32, SPS=33, PPS=34) with an Annex-B 4-byte start code.
    fn record_param_nal_at(&mut self, raw_nal: &[u8], timestamp: u32) {
        if let Some(idx) = record_param_into(&mut self.params, raw_nal) {
            self.param_ts[idx] = Some(timestamp);
        }
    }

    /// 新的时间戳开始了新的一帧：上一帧要是还没随 marker 结束，就在这里结束（返回值同 [`Self::complete`]）
    #[cfg(test)]
    fn new_timestamp(&mut self, ts: u32, watched: bool) -> Option<Option<ScreenFrame>> {
        let done = if self.timestamp.is_some_and(|t| t != ts) { self.complete(watched) } else { None };
        self.timestamp = Some(ts);
        done
    }

    fn new_timestamp_for_pipeline(
        &mut self,
        ts: u32,
        watched: bool,
        hold_incomplete_key: bool,
        queue_unconfigured_key: bool,
    ) -> Option<Assembled> {
        let done = if self.timestamp.is_some_and(|t| t != ts) {
            self.complete_for_pipeline(watched, hold_incomplete_key, queue_unconfigured_key)
        } else {
            None
        };
        self.timestamp = Some(ts);
        done
    }

    #[cfg(test)]
    fn push(&mut self, annexb: &[u8]) {
        if self.overflow {
            return;
        }
        if self.current.len() + annexb.len() > MAX_FRAME_BYTES {
            self.mark_overflow();
            return;
        }
        self.current.extend_from_slice(annexb);
    }

    /// Appends one complete raw HEVC NAL unit with an Annex-B 4-byte start code.
    fn push_nal(&mut self, nal: &[u8]) {
        if nal.len() < HEVC_NAL_HEADER_LEN || self.overflow {
            return;
        }
        if let Some(ts) = self.timestamp {
            self.record_param_nal_at(nal, ts);
        } else {
            let _ = record_param_into(&mut self.params, nal);
        }
        if self.current.len() + 4 + nal.len() > MAX_FRAME_BYTES {
            self.mark_overflow();
            return;
        }
        self.current.extend_from_slice(&[0, 0, 0, 1]);
        self.current.extend_from_slice(nal);
    }

    fn mark_overflow(&mut self) {
        self.current.clear();
        self.overflow = true;
        self.dropped = true;
    }

    /// Discards any incomplete frame currently buffered (e.g. across an RTP packet-loss gap), preserving any parameter
    /// sets already seen in the buffer for subsequent keyframes.
    fn abort_current(&mut self) {
        let ts = self.timestamp;
        for n in nal_units(&self.current) {
            if let Some(t @ 32..=34) = nal_type(n) {
                let idx = usize::from(t - 32);
                let slot = &mut self.params[idx];
                if slot.as_deref() != Some(n) {
                    *slot = Some(n.to_vec());
                }
                if let Some(ts) = ts {
                    self.param_ts[idx] = Some(ts);
                }
            }
        }
        self.current.clear();
        self.overflow = false;
        self.timestamp = None;
    }

    /// 丢过超大的帧吗（问一次就清掉）
    fn take_dropped(&mut self) -> bool {
        std::mem::take(&mut self.dropped)
    }

    /// Returns whether a keyframe completed without full parameter sets (clears the flag).
    fn take_keyframe_needed(&mut self) -> bool {
        std::mem::take(&mut self.need_keyframe)
    }

    /// 攒好的一帧（[`Self::complete`]，有人在看）
    #[cfg(test)]
    fn finish(&mut self) -> Option<ScreenFrame> {
        self.complete(true).flatten()
    }

    /// 结束攒着的一帧。`None`：没有画面数据（只有参数集、AUD，或超大被丢了），参数集留下；`Some(None)`：是一帧，
    /// 但没人看（`watched` 为 false），只记下参数集、不复制不分配（Agent 操作时媒体流开着，常常没人看）；
    /// `Some(Some(帧))`：要发给订阅者的一帧
    #[cfg(test)]
    fn complete(&mut self, watched: bool) -> Option<Option<ScreenFrame>> {
        match self.complete_inner(watched, KeyPolicy::RawTest)? {
            Assembled::Ready { frame, .. } => Some(frame),
            Assembled::PendingStartupKey { .. } | Assembled::UnconfiguredKey { .. } => {
                unreachable!("RawTest never defers keys")
            }
        }
    }

    fn complete_for_pipeline(
        &mut self,
        watched: bool,
        hold_startup: bool,
        queue_unconfigured: bool,
    ) -> Option<Assembled> {
        self.complete_inner(watched, KeyPolicy::Pipeline { hold_startup, queue_unconfigured })
    }

    fn complete_inner(&mut self, watched: bool, policy: KeyPolicy) -> Option<Assembled> {
        if std::mem::take(&mut self.overflow) {
            self.current.clear();
            return None;
        }
        let frame_ts = self.timestamp;
        let mut key = false;
        let mut has = [false; 3];
        let mut frame_params: [Option<Vec<u8>>; 3] = Default::default();
        let mut vcl = false;
        let mut has_first_slice = false;
        for n in nal_units(&self.current) {
            match nal_type(n) {
                Some(t @ 32..=34) => {
                    let idx = usize::from(t - 32);
                    has[idx] = true;
                    frame_params[idx] = Some(n.to_vec());
                    let slot = &mut self.params[idx];
                    if slot.as_deref() != Some(n) {
                        *slot = Some(n.to_vec());
                    }
                    if let Some(ts) = frame_ts {
                        self.param_ts[idx] = Some(ts);
                    }
                }
                Some(t) if t <= 31 => {
                    if !vcl {
                        has_first_slice = is_first_slice_nal(n);
                    }
                    vcl = true;
                    key |= (16..=23).contains(&t);
                }
                _ => {}
            }
        }
        if !vcl {
            // 留着缓冲区的容量，下一帧接着用
            self.current.clear();
            return None;
        }
        if !has_first_slice {
            // Missing the picture's leading slice (ITU-T H.265 §7.3.6.1 `first_slice_segment_in_pic_flag == 0`):
            // drop the incomplete frame without broadcasting or ACKing and request a fresh keyframe.
            self.current.clear();
            self.dropped = true;
            return None;
        }
        match policy {
            #[cfg(test)]
            KeyPolicy::RawTest => {
                if !watched {
                    self.current.clear();
                    return Some(Assembled::Ready { frame: None, key });
                }
                let data = std::mem::take(&mut self.current);
                let data = if key
                    && has != [true; 3]
                    && let Some(prepended) = self.with_prepended_params_unchecked(&data)
                {
                    prepended
                } else {
                    data
                };
                Some(Assembled::Ready { frame: Some(ScreenFrame { key, data: Arc::new(data) }), key })
            }
            KeyPolicy::Pipeline { hold_startup, queue_unconfigured } => {
                if key {
                    let own_complete = has == [true; 3] && params_complete_and_valid(&frame_params);
                    let cache_complete = self.has_valid_params();
                    if !own_complete && !cache_complete {
                        let has_own_params = has.iter().any(|&b| b);
                        if hold_startup {
                            let mut params = frame_params;
                            if let Some(ts) = frame_ts {
                                for (idx, dst) in params.iter_mut().enumerate() {
                                    if dst.is_none() && self.param_ts[idx] == Some(ts) {
                                        *dst = self.params[idx].clone();
                                    }
                                }
                            }
                            let data = std::mem::take(&mut self.current);
                            return Some(Assembled::PendingStartupKey {
                                timestamp: frame_ts.unwrap_or(0),
                                data,
                                watched,
                                params,
                            });
                        }
                        if queue_unconfigured {
                            let data = std::mem::take(&mut self.current);
                            return Some(Assembled::UnconfiguredKey { data, watched, has_own_params });
                        }
                        // Never emit or ACK a keyframe without valid full VPS/SPS/PPS configuration.
                        self.current.clear();
                        self.need_keyframe = true;
                        return None;
                    }
                    if !watched {
                        self.current.clear();
                        return Some(Assembled::Ready { frame: None, key: true });
                    }
                    let data = std::mem::take(&mut self.current);
                    let data = if has == [true; 3] {
                        if !hevc_has_parameter_sets(&data) || hevc_codec(&data).is_none() {
                            self.need_keyframe = true;
                            return None;
                        }
                        data
                    } else if let Some(prepended) = prepend_params(&self.params, &data) {
                        prepended
                    } else {
                        self.need_keyframe = true;
                        return None;
                    };
                    return Some(Assembled::Ready {
                        frame: Some(ScreenFrame { key: true, data: Arc::new(data) }),
                        key: true,
                    });
                }
                if !watched {
                    self.current.clear();
                    return Some(Assembled::Ready { frame: None, key: false });
                }
                let data = std::mem::take(&mut self.current);
                Some(Assembled::Ready { frame: Some(ScreenFrame { key: false, data: Arc::new(data) }), key: false })
            }
        }
    }
}

/// Annex-B 里的各个 NAL（各自带着起始码）
pub(crate) fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(if i > 0 && data[i - 1] == 0 { i - 1 } else { i });
            i += 3;
        } else {
            i += 1;
        }
    }
    starts.iter().enumerate().map(|(k, &s)| &data[s..starts.get(k + 1).copied().unwrap_or(data.len())]).collect()
}

/// Returns the raw NAL unit bytes after an Annex-B 3-byte or 4-byte start code.
fn nal_body(nal: &[u8]) -> Option<&[u8]> {
    if nal.starts_with(&[0, 0, 0, 1]) { Some(&nal[4..]) } else { nal.strip_prefix(&[0, 0, 1]) }
}

/// 一个带起始码的 NAL 的类型（HEVC：首字节的第 2～7 位）
fn nal_type(nal: &[u8]) -> Option<u8> {
    nal_body(nal)?.first().map(|b| (b >> 1) & 0x3f)
}

/// For a raw HEVC VCL NAL unit (`nal_unit_type <= 31`, without Annex-B start code), returns whether ITU-T H.265
/// §7.3.6.1 `first_slice_segment_in_pic_flag` (byte 2 MSB) is set.
#[inline]
fn raw_vcl_is_first_slice(nal: &[u8]) -> bool {
    nal.get(2).is_some_and(|&b| b & 0x80 != 0)
}

/// Like [`raw_vcl_is_first_slice`], for an Annex-B framed NAL unit.
fn is_first_slice_nal(nal: &[u8]) -> bool {
    nal_body(nal).is_some_and(raw_vcl_is_first_slice)
}

/// Returns `true` if an RFC 7798 HEVC RTP payload definitely begins mid-NAL or mid-picture (an FU non-start fragment,
/// or a single VCL slice / AP whose first VCL slice has `first_slice_segment_in_pic_flag == 0`).
fn payload_starts_mid_picture(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        NAL_TYPE_FU => {
            if payload.len() < HEVC_NAL_HEADER_LEN + 1 {
                return true;
            }
            let fu_header = payload[2];
            if fu_header & 0x80 == 0 {
                return true;
            }
            let fu_type = fu_header & 0x3f;
            fu_type <= 31 && payload.get(3).is_some_and(|&b| b & 0x80 == 0)
        }
        NAL_TYPE_AP => {
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                if nal.len() >= HEVC_NAL_HEADER_LEN {
                    let t = (nal[0] >> 1) & 0x3f;
                    if t <= 31 {
                        return !raw_vcl_is_first_slice(nal);
                    }
                }
            }
            false
        }
        t if t <= 31 => !raw_vcl_is_first_slice(payload),
        _ => false,
    }
}

/// Returns `true` if an RFC 7798 HEVC RTP payload carries SPS (33) or PPS (34) without VPS (32).
fn payload_has_sps_or_pps_without_vps(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        33 | 34 => true,
        NAL_TYPE_AP => {
            let mut has_vps = false;
            let mut has_sps_or_pps = false;
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                if nal.len() >= HEVC_NAL_HEADER_LEN {
                    match (nal[0] >> 1) & 0x3f {
                        32 => has_vps = true,
                        33 | 34 => has_sps_or_pps = true,
                        _ => {}
                    }
                }
            }
            has_sps_or_pps && !has_vps
        }
        _ => false,
    }
}

/// Returns `true` if an RFC 7798 HEVC RTP payload contains only parameter-set NAL units (VPS=32, SPS=33, PPS=34) and
/// no picture slice data.
fn is_param_only_payload(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        32..=34 => true,
        NAL_TYPE_AP => {
            let mut count = 0usize;
            for item in ap_nals(payload) {
                let Ok(nal) = item else { return false };
                if nal.len() < HEVC_NAL_HEADER_LEN {
                    return false;
                }
                let t = (nal[0] >> 1) & 0x3f;
                if !(32..=34).contains(&t) {
                    return false;
                }
                count += 1;
            }
            count > 0
        }
        _ => false,
    }
}

/// Returns whether an Annex-B HEVC frame carries all three parameter sets (VPS=32, SPS=33, PPS=34) required for a
/// new decoder to decode the keyframe cleanly.
pub fn hevc_has_parameter_sets(frame: &[u8]) -> bool {
    let mut has = [false; 3];
    for n in nal_units(frame) {
        if let Some(t @ 32..=34) = nal_type(n) {
            has[usize::from(t - 32)] = true;
        }
    }
    has == [true; 3]
}

/// WebCodecs 的 HEVC 编码串（例如 `hvc1.1.6.L150.B0`），从一帧（关键帧，带 SPS）里的 SPS 算出来
pub fn hevc_codec(frame: &[u8]) -> Option<String> {
    let sps = nal_units(frame).into_iter().find(|n| nal_type(n) == Some(33))?;
    let body = if sps.starts_with(&[0, 0, 0, 1]) { &sps[4..] } else { &sps[3..] };
    // 去掉防竞争字节，跳过 2 字节的 NAL 头和 1 字节（vps id、max_sub_layers、temporal_id_nesting）
    let mut raw = Vec::with_capacity(body.len());
    let mut zeros = 0;
    for &b in body.get(2..)? {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        raw.push(b);
    }
    // profile_tier_level：profile_space(2) tier(1) profile_idc(5)，32 位兼容标志，48 位约束标志，level_idc
    let ptl = raw.get(1..13)?;
    let (space, tier, profile) = (ptl[0] >> 6, (ptl[0] >> 5) & 1, ptl[0] & 0x1f);
    let compat = u32::from_be_bytes(ptl[1..5].try_into().ok()?).reverse_bits();
    let constraints: Vec<String> = {
        let c = &ptl[5..11];
        let last = c.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        c[..last].iter().map(|b| format!("{b:X}")).collect()
    };
    let space = ["", "A", "B", "C"][usize::from(space)];
    let mut s = format!("hvc1.{space}{profile}.{compat:X}.{}{}", if tier == 1 { 'H' } else { 'L' }, ptl[11]);
    for c in constraints {
        s.push('.');
        s.push_str(&c);
    }
    Some(s)
}

impl ScreenMediaStream {
    pub async fn stop(mut self) -> bool {
        stop(&mut self.client).await
    }

    pub fn feed(&self) -> Option<ScreenFeed> {
        self.feed.clone()
    }
}

pub(crate) async fn start(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    display_id: i64,
    mode: MediaMode,
) -> Result<ScreenMediaStream> {
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        DeviceError::Idevice(ictl_l10n::trf!("媒体流 {what}：{e}", "media stream {what}: {e}"))
    };

    let mut client = limit(ictl_l10n::text!("连接 displayservice", "connect to displayservice"), STEP, async {
        DisplayServiceClient::connect_rsd(adapter, handshake)
            .await
            .map_err(|e| fail(ictl_l10n::tr!("连接 displayservice", "connect to displayservice"), &e))
    })
    .await?;
    let audio_udp =
        adapter.bind_udp(0).await.map_err(|e| fail(ictl_l10n::tr!("绑定音频 UDP", "bind audio UDP"), &e))?;
    let receiver_ip = adapter.host_ip().to_string();
    let sender_ip = adapter.peer_ip().to_string();

    // 描述本端的 VCCallInfoBlob，取值与上游抓到的、设备接受的 Device Hub 报价一致
    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let session = uuid::Uuid::new_v4();

    // 先起音频流建立屏幕共享会话（audio_only 模式下仅起这一路，不启动手机端 HEVC 编码器）
    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .map_err(|e| fail(ictl_l10n::tr!("音频报价", "audio offer"), &e))?;
    let audio_params = build_start_audio_parameters(
        &receiver_ip,
        audio_udp.local_port(),
        &sender_ip,
        50000,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        session,
    );

    match mode {
        MediaMode::AudioOnly => {
            let started = limit(ictl_l10n::text!("启动音频保活流", "start the audio keepalive stream"), STEP, async {
                client
                    .start_media_stream(audio_params)
                    .await
                    .map_err(|e| fail(ictl_l10n::tr!("启动音频流", "start the audio stream"), &e))
            })
            .await;
            if let Err(e) = started {
                stop(&mut client).await;
                return Err(e);
            }
            Ok(ScreenMediaStream { client, receive: receive_audio_only(audio_udp), feed: None })
        }
        MediaMode::Full { max_bitrate } => {
            let video_udp =
                adapter.bind_udp(0).await.map_err(|e| fail(ictl_l10n::tr!("绑定视频 UDP", "bind video UDP"), &e))?;
            let call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
            let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
            let offer = build_screen_video_offer(&call_id, &call_info, ssrc, max_bitrate)
                .map_err(|e| fail(ictl_l10n::tr!("视频报价", "video offer"), &e))?;
            let params = build_start_video_parameters(
                &receiver_ip,
                video_udp.local_port(),
                &sender_ip,
                50001,
                offer,
                CLIENT_SUPPORTED_FEATURES,
                display_id,
                session,
            );
            let started = limit(ictl_l10n::text!("启动媒体流", "start the media stream"), STEP * 2, async {
                client
                    .start_media_stream(audio_params)
                    .await
                    .map_err(|e| fail(ictl_l10n::tr!("启动音频流", "start the audio stream"), &e))?;
                client
                    .start_media_stream(params)
                    .await
                    .map_err(|e| fail(ictl_l10n::tr!("启动视频流", "start the video stream"), &e))
            })
            .await;
            if let Err(e) = started {
                // 音频流可能已经起来了（包括超时的情况），要停掉：stopAll 连同会话一起结束，否则手机端一直挂着
                stop(&mut client).await;
                return Err(e);
            }

            let (frames, _) = broadcast::channel(FEED_CAPACITY);
            let (keyframe, keyframe_rx) = mpsc::unbounded_channel();
            let feed = ScreenFeed { frames: frames.downgrade(), keyframe };
            Ok(ScreenMediaStream {
                client,
                receive: receive(audio_udp, video_udp, ssrc, frames, keyframe_rx),
                feed: Some(feed),
            })
        }
    }
}

/// What the screen video may use (bit/s), matching idevice's default offer: about 3 Mbit/s while swiping on an
/// iPhone's home screen, 1.9 Mbit/s still (iPhone 15 Pro Max, iOS 27.2.1)
pub const FULL_BITRATE: u32 = DEFAULT_SCREEN_VIDEO_BITRATE;
/// The control page's low-bandwidth mode: about half the traffic (1.4 Mbit/s swiping, 0.8 still) at the same frame
/// rate. A still screen looks the same; while things move, edges show blocks, gone about half a second after
pub const LOW_BANDWIDTH_BITRATE: u32 = 2_000_000;

async fn stop(client: &mut DisplayServiceClient<Box<dyn ReadWrite>>) -> bool {
    match tokio::time::timeout(STEP, client.stop_media_stream()).await {
        Ok(Ok(_)) => return true,
        Ok(Err(e)) => tracing::debug!("stop_media_stream: {e}"),
        Err(_) => tracing::warn!(
            "{}",
            ictl_l10n::log_tr!(
                "停止屏幕媒体流超时，手机上可能还挂着屏幕共享会话",
                "Stopping the screen media stream timed out; a screen sharing session may still be open on the phone"
            )
        ),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_mode_and_foldable_display_fallback() {
        assert!(MediaMode::AudioOnly.is_audio_only());
        assert_eq!(MediaMode::AudioOnly.max_bitrate(), 0);
        let full = MediaMode::Full { max_bitrate: LOW_BANDWIDTH_BITRATE };
        assert!(!full.is_audio_only());
        assert_eq!(full.max_bitrate(), LOW_BANDWIDTH_BITRATE);

        let primary = crate::display::DeviceDisplay {
            id: 1,
            unique_id: "cover".into(),
            active: true,
            primary: true,
            name: None,
            integrated: Some(true),
            points: None,
        };
        let secondary = crate::display::DeviceDisplay {
            id: 2,
            unique_id: "inner".into(),
            active: true,
            primary: false,
            name: None,
            integrated: Some(true),
            points: None,
        };
        let default_id_non_primary = crate::display::DeviceDisplay {
            id: crate::display::DEFAULT_HID_DISPLAY,
            unique_id: "main".into(),
            active: true,
            primary: false,
            name: None,
            integrated: Some(true),
            points: None,
        };

        // Primary / absent / default-id displays keep AudioOnly.
        assert_eq!(effective_media_mode(MediaMode::AudioOnly, None), MediaMode::AudioOnly);
        assert_eq!(effective_media_mode(MediaMode::AudioOnly, Some(&primary)), MediaMode::AudioOnly);
        assert_eq!(effective_media_mode(MediaMode::AudioOnly, Some(&default_id_non_primary)), MediaMode::AudioOnly);

        // Non-primary foldable display (displayId 2) must fall back to Full at FULL_BITRATE.
        assert_eq!(
            effective_media_mode(MediaMode::AudioOnly, Some(&secondary)),
            MediaMode::Full { max_bitrate: FULL_BITRATE }
        );

        // Full mode passes through untouched for any display.
        assert_eq!(effective_media_mode(full, None), full);
        assert_eq!(effective_media_mode(full, Some(&secondary)), full);
    }

    /// 手机按请求补发的关键帧只有 IDR 切片：前面补上开头那一帧带的参数集；没有画面数据的不算一帧
    #[test]
    fn keyframes_get_the_parameter_sets() {
        let (vps, sps, pps) = ([0u8, 0, 0, 1, 0x40, 1, 9], [0u8, 0, 0, 1, 0x42, 1, 8], [0u8, 0, 0, 1, 0x44, 1, 7]);
        let idr = [0u8, 0, 0, 1, 0x28, 1, 0xAA];
        let trail = [0u8, 0, 0, 1, 0x02, 1, 0xBB];
        let mut a = Assembler::default();
        a.push(&[vps.as_slice(), &sps, &pps, &idr].concat());
        let first = a.finish().unwrap();
        assert!(first.key);
        assert_eq!(*first.data, [vps.as_slice(), &sps, &pps, &idr].concat());
        a.push(&trail);
        assert!(!a.finish().unwrap().key);
        a.push(&idr);
        let later = a.finish().unwrap();
        assert_eq!(*later.data, [vps.as_slice(), &sps, &pps, &idr].concat(), "parameter sets added");
        a.push(&[0, 0, 0, 1, 0x46, 1, 0x50]);
        assert!(a.finish().is_none(), "an access unit delimiter alone isn't a frame");
        // a frame without a marker ends when the next timestamp starts
        assert!(a.new_timestamp(1, true).is_none());
        a.push(&trail);
        assert!(a.new_timestamp(2, true).is_some_and(|f| f.is_some()));
    }

    /// Nobody watching: frames are counted (and acknowledged) but not copied; the parameter sets are still kept, so
    /// the first keyframe a new subscriber gets is decodable
    #[test]
    fn unwatched_frames_keep_only_the_parameter_sets() {
        let (vps, sps, pps) = ([0u8, 0, 0, 1, 0x40, 1, 9], [0u8, 0, 0, 1, 0x42, 1, 8], [0u8, 0, 0, 1, 0x44, 1, 7]);
        let idr = [0u8, 0, 0, 1, 0x28, 1, 0xAA];
        let mut a = Assembler::default();
        a.push(&[vps.as_slice(), &sps, &pps, &idr].concat());
        assert!(matches!(a.complete(false), Some(None)), "a frame, not delivered");
        a.push(&[0, 0, 0, 1, 0x46, 1, 0x50]);
        assert!(a.complete(false).is_none(), "no picture data: not a frame either way");
        a.push(&idr);
        let f = a.complete(true).flatten().unwrap();
        assert_eq!(*f.data, [vps.as_slice(), &sps, &pps, &idr].concat());
    }

    /// A frame over the limit is dropped whole (once), the next one comes through
    #[test]
    fn oversized_frames_are_dropped() {
        let idr = [0u8, 0, 0, 1, 0x28, 1, 0xAA];
        let mut a = Assembler::default();
        let big = vec![0xAB; MAX_FRAME_BYTES / 2 + 1];
        a.push(&idr);
        a.push(&big);
        a.push(&big);
        a.push(&idr);
        assert!(a.take_dropped());
        assert!(!a.take_dropped(), "told once");
        assert!(a.finish().is_none());
        a.push(&idr);
        assert_eq!(*a.finish().unwrap().data, idr);
    }

    /// The SPS the iPhone 18 Pro Max (iOS 27.2.1) sends: Main profile, level 5.0
    #[test]
    fn codec_string_from_the_phones_sps() {
        let sps = [
            0u8, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00,
            0x03, 0x00, 0x96, 0xA0, 0x02,
        ];
        assert_eq!(hevc_codec(&sps).as_deref(), Some("hvc1.1.6.L150.B0"));
        assert_eq!(hevc_codec(&[0, 0, 0, 1, 0x28, 1, 0xAA]), None, "no SPS");
    }

    /// Someone holding the feed doesn't keep the channel open: once the media stream stops (its receive task holds
    /// the only sender), subscribers hear `Closed` and new ones get none
    #[tokio::test]
    async fn subscribers_hear_when_the_stream_stops() {
        let (frames, _) = broadcast::channel::<ScreenFrame>(4);
        let (keyframe, _rx) = mpsc::unbounded_channel();
        let feed = ScreenFeed { frames: frames.downgrade(), keyframe };
        let mut sub = feed.subscribe().expect("running");
        drop(frames);
        assert!(matches!(sub.recv().await, Err(broadcast::error::RecvError::Closed)));
        assert!(feed.subscribe().is_none());
    }

    /// Builds an RFC 7798 Aggregation Packet (NAL type 48) from raw HEVC NAL units.
    fn build_ap(nals: &[&[u8]]) -> Vec<u8> {
        let mut ap = vec![0x60u8, 0x01];
        for nal in nals {
            ap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            ap.extend_from_slice(nal);
        }
        ap
    }

    const TEST_VPS: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF];
    const TEST_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96,
        0xA0, 0x02,
    ];
    const TEST_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4];

    /// P2 regression: swapping arrival order across frames (1, 3, 2) must still emit 3 distinct frames and 3 frame ACKs
    /// with their respective timestamps, never merging frames 2 and 3 or dropping frame 3's ACK.
    #[test]
    fn hevc_cross_frame_reordering_keeps_frames_and_acks_separate() {
        // First slices set H.265 `first_slice_segment_in_pic_flag` (byte 2 bit 7 = 0x80).
        let f1 = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]); // complete initial IDR
        let f2 = [0x02u8, 0x01, 0xA2]; // P slice 1
        let f3 = [0x02u8, 0x01, 0xB3]; // P slice 1

        let run = |order: &[(u16, u32, bool, &[u8])]| {
            let mut p = VideoPipeline::new();
            let mut frames = Vec::new();
            let mut acks = Vec::new();
            for &(seq, ts, marker, payload) in order {
                for done in p.push(seq, ts, marker, payload, true) {
                    if let Some(t) = done.ack_ts {
                        acks.push(t);
                    }
                    if let Some(f) = done.frame {
                        frames.push(f);
                    }
                }
            }
            (frames, acks)
        };

        let (in_order_frames, in_order_acks) = run(&[(1, 100, true, &f1), (2, 200, true, &f2), (3, 300, true, &f3)]);
        let (reordered_frames, reordered_acks) = run(&[(1, 100, true, &f1), (3, 300, true, &f3), (2, 200, true, &f2)]);

        assert_eq!(in_order_frames.len(), 3);
        assert_eq!(in_order_acks, vec![100, 200, 300]);
        assert_eq!(reordered_frames.len(), 3, "frames 2 and 3 must not merge");
        assert_eq!(reordered_acks, vec![100, 200, 300], "every frame must be ACKed with its own timestamp");
        for (a, b) in in_order_frames.iter().zip(reordered_frames.iter()) {
            assert_eq!(a.key, b.key);
            assert_eq!(a.data, b.data);
        }
    }

    /// Reordered FU-A fragments of one frame (end fragment with marker=true arriving before start fragment) still
    /// reassemble one complete NAL and emit the frame ACK once the start fragment completes the sequence.
    #[test]
    fn hevc_fragment_reordering_emits_frame_and_ack() {
        // FU header: NAL type 49 => [0x62, 0x01], then FU header [S|E|FuType=1]
        let fu_start = [0x62u8, 0x01, 0x81, 0xAA, 0xBB];
        let fu_end = [0x62u8, 0x01, 0x41, 0xCC, 0xDD];
        let mut p = VideoPipeline::new();
        // Prime cursor with a complete initial IDR frame 0 (first_slice = 1).
        let f0 = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x81]]);
        let r0 = p.push(10, 100, true, &f0, true);
        assert_eq!(r0.len(), 1);
        assert_eq!(r0[0].ack_ts, Some(100));

        // Fragment 2 (seq 12, marker=true) arrives before fragment 1 (seq 11, marker=false).
        assert!(p.push(12, 200, true, &fu_end, true).is_empty());
        let r1 = p.push(11, 200, false, &fu_start, true);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].ack_ts, Some(200));
        let frame = r1[0].frame.as_ref().unwrap();
        // Reassembled NAL (type 1, header [0x02, 0x01]) with payload [0xAA, 0xBB, 0xCC, 0xDD]
        assert!(
            nal_units(&frame.data).iter().any(|n| n.ends_with(&[0x02, 0x01, 0xAA, 0xBB, 0xCC, 0xDD])),
            "unexpected reassembled bytes: {:02X?}",
            frame.data
        );
    }

    /// Out-of-order frames and packet-loss gap skipping preserve order across 16-bit RTP sequence wraparound.
    #[test]
    fn hevc_reordering_and_gap_skip_handle_u16_wraparound() {
        // 1. Out-of-order across 65535 -> 0 boundary.
        let mut p = VideoPipeline::new();
        let mut acks = Vec::new();
        for &(seq, ts, tag) in &[(65534u16, 100u32, 0x81u8), (1, 400, 0x84), (0, 300, 0x83), (65535, 200, 0x82)] {
            for done in p.push(seq, ts, true, &[0x02, 0x01, tag], true) {
                if let Some(t) = done.ack_ts {
                    acks.push(t);
                }
            }
        }
        assert_eq!(acks, vec![100, 200, 300, 400]);
        assert!(p.reorder.is_empty());

        // 2. Gap skip across wraparound: 65534 delivered, 65535 lost, 0..=MAX_REORDER_BUFFER buffered.
        let mut p = VideoPipeline::new();
        assert_eq!(p.push(65534, 10, true, &[0x02, 0x01, 0x81], true).len(), 1);
        let mut out_acks = Vec::new();
        for offset in 0u16..=(MAX_REORDER_BUFFER as u16) {
            let ts = 20 + u32::from(offset);
            for done in p.push(offset, ts, true, &[0x02, 0x01, 0x80 | ((offset & 0x7f) as u8)], true) {
                if let Some(t) = done.ack_ts {
                    out_acks.push(t);
                }
            }
        }
        assert!(p.reorder.is_empty(), "stale packets left after wraparound gap skip");
        assert!(p.take_keyframe_wanted(), "gap skip must request a fresh keyframe");
        // Packet 0 (ts 20) immediately follows the lost 65535 and could have lost leading slices, so it is skipped;
        // emission and ACKs resume at the first contiguous new timestamp (offset 1, ts 21).
        assert_eq!(out_acks.len(), MAX_REORDER_BUFFER);
        assert_eq!(out_acks[0], 21);
        assert_eq!(*out_acks.last().unwrap(), 20 + MAX_REORDER_BUFFER as u32);
    }

    /// P2 regression: when a two-slice frame loses its first slice RTP packet across a sequence gap, the remaining
    /// second slice must NOT be broadcast as a partial picture or ACKed; emission and ACKs must only resume once a
    /// contiguous timestamp transition confirms a clean new picture start.
    #[test]
    fn hevc_lost_first_slice_never_emits_or_acks_partial_frame() {
        let mut p = VideoPipeline::new();
        // Frame 1 (seq 1, ts 100): complete initial keyframe (`first_slice = 1`).
        let f1 = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]);
        let r1 = p.push(1, 100, true, &f1, true);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].ack_ts, Some(100));

        // Frame 2 (ts 200) has two slices: seq 2 (slice 1, marker=false) is LOST; seq 3 (slice 2, `first_slice = 0`,
        // marker=true) arrives.
        assert!(p.push(3, 200, true, &[0x02, 0x01, 0x2E], true).is_empty());

        // Frame 3 (ts 300) is a complete two-slice frame (seq 4 slice 1 `first_slice = 1` + seq 5 slice 2
        // `first_slice = 0`), followed by single-slice frames until the reorder buffer exceeds MAX_REORDER_BUFFER.
        let mut frames = Vec::new();
        let mut acks = Vec::new();
        let mut collect = |res: Vec<CompletedFrame>| {
            for done in res {
                if let Some(t) = done.ack_ts {
                    acks.push(t);
                }
                if let Some(f) = done.frame {
                    frames.push(f);
                }
            }
        };
        collect(p.push(4, 300, false, &[0x02, 0x01, 0xA1], true));
        collect(p.push(5, 300, true, &[0x02, 0x01, 0x22], true));
        for offset in 0u16..(MAX_REORDER_BUFFER as u16 - 2) {
            let seq = 6 + offset;
            let ts = 400 + u32::from(offset) * 100;
            collect(p.push(seq, ts, true, &[0x02, 0x01, 0x80 | ((offset & 0x7f) as u8)], true));
        }
        assert!(p.take_keyframe_wanted(), "gap skip must request a keyframe");
        assert!(!acks.contains(&200), "partial frame (ts 200) must NOT be ACKed: {acks:?}");
        assert!(
            !frames.iter().any(|f| nal_units(&f.data).iter().any(|n| n.ends_with(&[0x02, 0x01, 0x2E]))),
            "partial frame slice 2 must NEVER be broadcast"
        );
        // Frame 3 (ts 300) is contiguous after seq 3 with a new timestamp -> confirmed clean picture start with both slices.
        assert_eq!(acks[0], 300, "resumes at first confirmed clean picture start (ts 300)");
        let f3_nals = nal_units(&frames[0].data);
        assert!(f3_nals.iter().any(|n| n.ends_with(&[0x02, 0x01, 0xA1])), "frame 3 missing slice 1");
        assert!(f3_nals.iter().any(|n| n.ends_with(&[0x02, 0x01, 0x22])), "frame 3 missing slice 2");
        assert_eq!(frames.len(), MAX_REORDER_BUFFER - 1);
        assert_eq!(acks.len(), MAX_REORDER_BUFFER - 1);
    }

    /// P2 regression: when the very first frame of a stream is a two-slice IDR and packet 2 (slice 2, `marker = true`,
    /// `first_slice_segment_in_pic_flag = 0`) arrives before packet 1 (slice 1, `first_slice_segment_in_pic_flag = 1`),
    /// the pipeline must NOT emit or ACK the partial keyframe on packet 2; once packet 1 arrives, both slices assemble
    /// into one complete keyframe and ACK timestamp 200. If packet 1 never arrives, the partial picture is discarded
    /// without ACK and a fresh keyframe is requested.
    #[test]
    fn hevc_startup_reordered_first_keyframe_never_emits_or_acks_partial_slice() {
        // Real H.265 IDR_N_LP (type 20 => header [0x28, 0x01]):
        // slice 1 sets `first_slice_segment_in_pic_flag = 1` (0xAF), slice 2 clears it (0x20).
        let idr_slice1 = [0x28u8, 0x01, 0xAF, 0x11];
        let idr_slice2 = [0x28u8, 0x01, 0x20, 0x22];
        let pkt1_with_params = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &idr_slice1]);

        // 1. Slice 2 (seq 11, marker=true) arrives first, followed by packet 1 (seq 10, params + slice 1).
        let mut p = VideoPipeline::new();
        let r_second = p.push(11, 200, true, &idr_slice2, true);
        assert!(
            r_second.is_empty(),
            "trailing slice at startup must not emit or ACK partial keyframe (got {} entries)",
            r_second.len()
        );
        assert!(!p.take_keyframe_wanted());

        let r_first = p.push(10, 200, false, &pkt1_with_params, true);
        assert_eq!(r_first.len(), 1, "complete two-slice IDR should emit once packet 1 arrives");
        assert_eq!(r_first[0].ack_ts, Some(200));
        let frame = r_first[0].frame.as_ref().expect("keyframe payload");
        assert!(frame.key);
        let nals = nal_units(&frame.data);
        assert_eq!(nals.len(), 5, "must contain VPS, SPS, PPS, slice 1, and slice 2");
        assert!(nals[3].ends_with(&idr_slice1), "fourth NAL must be slice 1");
        assert!(nals[4].ends_with(&idr_slice2), "fifth NAL must be slice 2");

        // 2. Slice 2 (seq 11, ts 200) arrives first, slice 1 (seq 10) is LOST, then frame 2 (seq 12, ts 300) arrives.
        let mut p = VideoPipeline::new();
        assert!(p.push(11, 200, true, &idr_slice2, true).is_empty());
        let r_next = p.push(12, 300, true, &[0x02, 0x01, 0x90, 0x33], true);
        assert_eq!(r_next.len(), 1);
        assert_eq!(r_next[0].ack_ts, Some(300), "only complete frame 2 may be ACKed, never partial ts 200");
        assert!(p.take_keyframe_wanted(), "discarded partial initial keyframe must request a fresh keyframe");

        // 3. Startup FU continuation (end fragment, marker=true) arrives before FU start (`first_slice = 1`),
        //    with parameter packet preceding or arriving alongside.
        let ap_params = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS]);
        let fu_start = [0x62u8, 0x01, 0x94, 0xAF, 0xAA]; // FU start, FuType = 20 (IDR), first_slice = 1
        let fu_end = [0x62u8, 0x01, 0x54, 0xBB, 0xCC]; // FU end, FuType = 20 (IDR)
        let mut p = VideoPipeline::new();
        assert!(p.push(51, 200, true, &fu_end, true).is_empty());
        assert!(p.push(50, 200, false, &fu_start, true).is_empty(), "held until VPS/SPS/PPS arrive");
        let r_fu = p.push(49, 200, false, &ap_params, true);
        assert_eq!(r_fu.len(), 1);
        assert_eq!(r_fu[0].ack_ts, Some(200));
        let f = r_fu[0].frame.as_ref().unwrap();
        assert!(f.key);
        assert!(hevc_has_parameter_sets(&f.data));
        assert!(nal_units(&f.data).iter().any(|n| n.ends_with(&[0x28, 0x01, 0xAF, 0xAA, 0xBB, 0xCC])));
    }

    /// P2/P3 regression: when the initial IDR's VPS/SPS/PPS aggregation packet arrives after slice 1 (either before
    /// slice 2 completes the first frame, or right after slice 2 finishes it), late parameter sets complete the VERY
    /// FIRST keyframe AND all subsequent slice-only IDRs carry full codec configuration (`hevc_has_parameter_sets` and
    /// `hevc_codec` are both valid).
    #[test]
    fn hevc_late_startup_parameter_set_packet_still_yields_decodable_keyframes() {
        let ap_params = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS]);
        let idr_slice1 = [0x28u8, 0x01, 0xAF, 0x11]; // IDR_N_LP, first_slice = 1
        let idr_slice2 = [0x28u8, 0x01, 0x20, 0x22]; // IDR_N_LP, first_slice = 0
        let next_idr = [0x28u8, 0x01, 0xBF, 0x33]; // Follow-up slice-only IDR

        // Case 1 (11, 10, 12): slice 1 arrives before the parameter packet, then params, then slice 2.
        let mut p = VideoPipeline::new();
        assert!(p.push(11, 100, false, &idr_slice1, true).is_empty());
        assert!(p.push(10, 100, false, &ap_params, true).is_empty());
        let first = p.push(12, 100, true, &idr_slice2, true);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].ack_ts, Some(100));
        let f1 = first[0].frame.as_ref().expect("first keyframe");
        assert!(f1.key);
        assert!(hevc_has_parameter_sets(&f1.data));
        assert_eq!(
            hevc_codec(&f1.data).as_deref(),
            Some("hvc1.1.6.L150.B0"),
            "late parameter packet before marker must complete first keyframe config"
        );
        assert!(!p.take_keyframe_wanted(), "decodable keyframe needs no extra keyframe request");

        let second = p.push(13, 200, true, &next_idr, true);
        assert_eq!(second.len(), 1);
        let f2 = second[0].frame.as_ref().expect("follow-up IDR");
        assert!(f2.key);
        assert_eq!(hevc_codec(&f2.data).as_deref(), Some("hvc1.1.6.L150.B0"));

        // Case 2 (11, 12, 10): both slices finish before the parameter packet arrives.
        // The startup hold keeps frame 1 un-ACKed until seq 10 delivers VPS/SPS/PPS, then emits the complete first
        // keyframe immediately AND prepends params to follow-up slice-only IDRs.
        let mut p2 = VideoPipeline::new();
        assert!(p2.push(11, 100, false, &idr_slice1, true).is_empty());
        assert!(p2.push(12, 100, true, &idr_slice2, true).is_empty(), "held pending startup params");
        assert!(!p2.take_keyframe_wanted());

        let first2 = p2.push(10, 100, false, &ap_params, true);
        assert_eq!(first2.len(), 1, "late parameter packet must complete held first keyframe immediately");
        assert_eq!(first2[0].ack_ts, Some(100));
        let f1_held = first2[0].frame.as_ref().expect("completed held first keyframe");
        assert!(f1_held.key);
        assert!(hevc_has_parameter_sets(&f1_held.data));
        assert_eq!(hevc_codec(&f1_held.data).as_deref(), Some("hvc1.1.6.L150.B0"));
        assert!(!p2.take_keyframe_wanted());

        let second2 = p2.push(13, 200, true, &next_idr, true);
        assert_eq!(second2.len(), 1);
        let f2_late = second2[0].frame.as_ref().expect("follow-up IDR after late params");
        assert!(f2_late.key);
        assert_eq!(
            hevc_codec(&f2_late.data).as_deref(),
            Some("hvc1.1.6.L150.B0"),
            "follow-up IDR must inherit late-harvested parameter sets"
        );
    }

    /// P2 regression: when standalone VPS (seq 10) and an AP carrying SPS + PPS + IDR slices (seq 11) arrive swapped
    /// (`[11, 10]`), the receiver must buffer the VPS-less AP instead of ACKing an undecodable frame and then emit a
    /// complete first keyframe carrying VPS + SPS + PPS + slices once VPS arrives.
    #[test]
    fn hevc_swapped_standalone_vps_and_sps_pps_ap_reassembles_complete_first_keyframe() {
        let vps = [0x40u8, 0x01, 0x0C, 0x01, 0xFF];
        let sps = [
            0x42u8, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
            0x96, 0xA0, 0x02,
        ];
        let pps = [0x44u8, 0x01, 0xC1, 0x72, 0xB4];
        let idr_slice1 = [0x28u8, 0x01, 0xAF, 0x11]; // first_slice = 1
        let idr_slice2 = [0x28u8, 0x01, 0x20, 0x22]; // first_slice = 0
        let mut ap_sps_pps_slices = vec![0x60u8, 0x01];
        for nal in [sps.as_slice(), pps.as_slice(), idr_slice1.as_slice(), idr_slice2.as_slice()] {
            ap_sps_pps_slices.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            ap_sps_pps_slices.extend_from_slice(nal);
        }

        // Swapped order [11, 10]: AP(SPS+PPS+slices) arrives before standalone VPS.
        let mut p = VideoPipeline::new();
        assert!(
            p.push(11, 100, true, &ap_sps_pps_slices, true).is_empty(),
            "VPS-less startup AP must be buffered, not emitted or ACKed"
        );
        let frames = p.push(10, 100, false, &vps, true);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].ack_ts, Some(100));
        let f = frames[0].frame.as_ref().expect("complete first keyframe");
        assert!(f.key);
        assert!(hevc_has_parameter_sets(&f.data), "first keyframe must carry VPS, SPS, and PPS");
        assert_eq!(hevc_codec(&f.data).as_deref(), Some("hvc1.1.6.L150.B0"));
        let types: Vec<Option<u8>> = nal_units(&f.data).into_iter().map(nal_type).collect();
        assert_eq!(types, vec![Some(32), Some(33), Some(34), Some(20), Some(20)]);
        assert!(!p.take_keyframe_wanted());

        // If standalone VPS (seq 10) is permanently lost and a delta frame (seq 12) follows, the buffered VPS-less AP
        // is discarded (not emitted/ACKed as a keyframe) and a fresh keyframe is requested.
        let mut p_lost = VideoPipeline::new();
        assert!(p_lost.push(11, 100, true, &ap_sps_pps_slices, true).is_empty());
        let after_gap = p_lost.push(12, 200, true, &[0x02, 0x01, 0x90], true);
        assert!(after_gap.iter().all(|c| c.ack_ts != Some(100)), "undecodable VPS-less frame must never be ACKed");
        assert!(p_lost.take_keyframe_wanted(), "missing VPS must trigger a fresh keyframe request");
    }

    /// P3 regression: exhaustively tests all 130 arrival permutations across four packetization layouts of a two-slice
    /// HEVC keyframe (2 + 2 + 6 + 120 = 130), proving EVERY permutation emits a single decodable first keyframe
    /// carrying VPS + SPS + PPS + slice1 + slice2 with `ack_ts = Some(100)`, and verifies both packet-count and
    /// wall-clock bounds expire a permanently missing parameter packet without ACKing the undecodable IDR.
    #[test]
    fn hevc_all_130_startup_packet_permutations_yield_decodable_first_keyframe_and_bounded_hold_expires() {
        fn permute(n: usize) -> Vec<Vec<usize>> {
            fn rec(cur: &mut Vec<usize>, used: &mut [bool], out: &mut Vec<Vec<usize>>) {
                if cur.len() == used.len() {
                    out.push(cur.clone());
                    return;
                }
                for i in 0..used.len() {
                    if !used[i] {
                        used[i] = true;
                        cur.push(i);
                        rec(cur, used, out);
                        cur.pop();
                        used[i] = false;
                    }
                }
            }
            let mut out = Vec::new();
            rec(&mut Vec::new(), &mut vec![false; n], &mut out);
            out
        }

        type PacketSpec = (u16, bool, Vec<u8>);
        let slice1 = [0x28u8, 0x01, 0xAF, 0x11]; // IDR_N_LP, first_slice = 1
        let slice2 = [0x28u8, 0x01, 0x20, 0x22]; // IDR_N_LP, first_slice = 0
        let layouts: Vec<(&str, Vec<PacketSpec>)> = vec![
            (
                "vps + ap(sps,pps,s1,s2)",
                vec![(10, false, TEST_VPS.to_vec()), (11, true, build_ap(&[TEST_SPS, TEST_PPS, &slice1, &slice2]))],
            ),
            (
                "ap(vps,sps,pps) + ap(s1,s2)",
                vec![(10, false, build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS])), (11, true, build_ap(&[&slice1, &slice2]))],
            ),
            (
                "ap(vps,sps,pps) + s1 + s2",
                vec![
                    (10, false, build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS])),
                    (11, false, slice1.to_vec()),
                    (12, true, slice2.to_vec()),
                ],
            ),
            (
                "vps + sps + pps + s1 + s2",
                vec![
                    (10, false, TEST_VPS.to_vec()),
                    (11, false, TEST_SPS.to_vec()),
                    (12, false, TEST_PPS.to_vec()),
                    (13, false, slice1.to_vec()),
                    (14, true, slice2.to_vec()),
                ],
            ),
        ];

        let mut total_cases = 0usize;
        for (name, pkts) in &layouts {
            for order in permute(pkts.len()) {
                total_cases += 1;
                let mut pipe = VideoPipeline::new();
                let mut emitted = Vec::new();
                for &idx in &order {
                    let (seq, marker, ref payload) = pkts[idx];
                    emitted.extend(pipe.push(seq, 100, marker, payload, true));
                }
                assert_eq!(
                    emitted.len(),
                    1,
                    "layout `{name}` order {order:?} must emit exactly 1 complete first frame, got {}",
                    emitted.len()
                );
                assert_eq!(emitted[0].ack_ts, Some(100), "layout `{name}` order {order:?} must ACK frame 1");
                let f = emitted[0].frame.as_ref().expect("keyframe data");
                assert!(f.key, "layout `{name}` order {order:?} must be keyframe");
                assert!(hevc_has_parameter_sets(&f.data), "layout `{name}` order {order:?} missing VPS/SPS/PPS");
                assert_eq!(
                    hevc_codec(&f.data).as_deref(),
                    Some("hvc1.1.6.L150.B0"),
                    "layout `{name}` order {order:?} invalid codec"
                );
                let nals = nal_units(&f.data);
                let types: Vec<Option<u8>> = nals.iter().map(|n| nal_type(n)).collect();
                assert_eq!(
                    types,
                    vec![Some(32), Some(33), Some(34), Some(20), Some(20)],
                    "layout `{name}` order {order:?} NAL order mismatch"
                );
                assert!(nals[3].ends_with(&slice1), "layout `{name}` order {order:?} slice 1 out of order");
                assert!(nals[4].ends_with(&slice2), "layout `{name}` order {order:?} slice 2 out of order");
            }
        }
        assert_eq!(total_cases, 130);

        // 1. Packet-count bound expiry: parameter packet permanently lost -> after STARTUP_KEY_HOLD_PACKETS deltas,
        //    the undecodable IDR (ts 100) is dropped without ACK and keyframe_wanted becomes true.
        let ap_slices = build_ap(&[&slice1, &slice2]);
        let t0 = Instant::now();
        let mut p_pkt = VideoPipeline::new();
        assert!(p_pkt.push_at(11, 100, true, &ap_slices, true, t0).is_empty());
        let mut acks = Vec::new();
        for i in 0..STARTUP_KEY_HOLD_PACKETS {
            let seq = 12 + i as u16;
            let ts = 200 + (i as u32) * 100;
            for done in p_pkt.push_at(seq, ts, true, &[0x02, 0x01, 0x90], true, t0) {
                if let Some(a) = done.ack_ts {
                    acks.push(a);
                }
            }
        }
        assert!(!acks.contains(&100), "expired parameter-less startup IDR must never be ACKed: {acks:?}");
        assert_eq!(acks.len(), STARTUP_KEY_HOLD_PACKETS, "trailing delta accounting resumes after expiry");
        assert!(p_pkt.take_keyframe_wanted(), "expired startup hold must request a fresh keyframe");

        // 2. Time bound expiry (`flush_expired` on rctl tick): quiet stream after parameter-less IDR expires at
        //    STARTUP_KEY_HOLD_WINDOW without emitting/ACKing ts 100 and triggers a fresh keyframe request.
        let mut p_time = VideoPipeline::new();
        assert!(p_time.push_at(11, 100, true, &ap_slices, true, t0).is_empty());
        assert!(p_time.flush_expired(t0 + STARTUP_KEY_HOLD_WINDOW - Duration::from_millis(1)).is_empty());
        assert!(!p_time.take_keyframe_wanted());
        assert!(p_time.flush_expired(t0 + STARTUP_KEY_HOLD_WINDOW).is_empty());
        assert!(p_time.take_keyframe_wanted(), "time-expired startup hold must request a fresh keyframe");

        // 3. In-order trailing parameter packet (`seq=11` after `seq=10` IDR) also completes the held startup keyframe
        //    immediately without waiting for expiry or another keyframe.
        let mut p_in_order = VideoPipeline::new();
        assert!(p_in_order.push_at(10, 100, true, &ap_slices, true, t0).is_empty());
        let ap_params = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS]);
        let completed = p_in_order.push_at(11, 100, false, &ap_params, true, t0);
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].ack_ts, Some(100));
        let f = completed[0].frame.as_ref().expect("completed startup keyframe");
        assert!(f.key && hevc_has_parameter_sets(&f.data));
    }

    /// P3 regression:
    /// 1. When a parameter-less startup keyframe (ts=100) is followed 20 ms later by a newer complete keyframe carrying
    ///    different codec parameters (ts=200), the pipeline MUST supersede and discard the older frame without ACKing
    ///    ts=100 or retrofitting ts=200's VPS/SPS/PPS onto ts=100.
    /// 2. When two parameter-less keyframes from the same configuration arrive back-to-back followed by a delta frame
    ///    and then the first keyframe's late parameter packet, releasing the startup hold MUST ensure every emitted/ACKed
    ///    keyframe carries complete valid parameter sets (and drop any incompatible or unconfigured keyframe without ACK).
    #[test]
    fn hevc_startup_never_applies_newer_keyframe_params_to_older_held_keyframe_or_emits_unconfigured_trailing_keys() {
        // Distinct valid HEVC parameter set B (Main profile, level 4.0 => `hvc1.1.6.L120.B0`).
        const VPS_B: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xEE];
        const SPS_B: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78,
            0xA0, 0x02,
        ];
        const PPS_B: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB5];

        let idr_a = [0x28u8, 0x01, 0xAF, 0x11]; // Frame 1 (config A), first_slice = 1
        let idr_b = [0x28u8, 0x01, 0xBF, 0x22]; // Frame 2 (config B), first_slice = 1
        let delta_c = [0x02u8, 0x01, 0x90, 0x33]; // Delta frame, first_slice = 1
        let t0 = Instant::now();

        // 1a. Single-packet complete keyframe B (ts=200) arrives 20 ms after parameter-less keyframe A (ts=100).
        let mut p = VideoPipeline::new();
        assert!(p.push_at(10, 100, true, &idr_a, true, t0).is_empty(), "keyframe A held waiting for ts=100 params");
        let full_b = build_ap(&[VPS_B, SPS_B, PPS_B, &idr_b]);
        let emitted = p.push_at(11, 200, true, &full_b, true, t0 + Duration::from_millis(20));
        assert_eq!(emitted.len(), 1, "only the newer complete keyframe B may be emitted, got {}", emitted.len());
        assert_eq!(emitted[0].ack_ts, Some(200), "stale parameter-less ts=100 must NOT be ACKed");
        let fb = emitted[0].frame.as_ref().expect("keyframe B");
        assert!(fb.key && hevc_has_parameter_sets(&fb.data));
        assert_eq!(hevc_codec(&fb.data).as_deref(), Some("hvc1.1.6.L120.B0"));
        assert!(
            !nal_units(&fb.data).iter().any(|n| n.ends_with(&idr_a)),
            "older keyframe A slices must never be emitted with keyframe B parameters"
        );
        assert!(nal_units(&fb.data).iter().any(|n| n.ends_with(&idr_b)));
        assert!(!p.take_keyframe_wanted());

        // 1b. Two-packet complete keyframe B (ts=200 params packet, then ts=200 IDR slice) after keyframe A (ts=100).
        let mut p_split = VideoPipeline::new();
        assert!(p_split.push_at(10, 100, true, &idr_a, true, t0).is_empty());
        let params_b = build_ap(&[VPS_B, SPS_B, PPS_B]);
        assert!(
            p_split.push_at(11, 200, false, &params_b, true, t0 + Duration::from_millis(20)).is_empty(),
            "ts=200 params packet must NOT retroactively complete ts=100 keyframe A"
        );
        let emitted_split = p_split.push_at(12, 200, true, &idr_b, true, t0 + Duration::from_millis(21));
        assert_eq!(emitted_split.len(), 1);
        assert_eq!(emitted_split[0].ack_ts, Some(200));
        let fb_split = emitted_split[0].frame.as_ref().expect("split keyframe B");
        assert_eq!(hevc_codec(&fb_split.data).as_deref(), Some("hvc1.1.6.L120.B0"));
        assert!(!nal_units(&fb_split.data).iter().any(|n| n.ends_with(&idr_a)));

        // 2a. Two parameter-less keyframes from the SAME config + delta arrive before frame 1's late params (ts=100):
        //     both emitted keyframes must carry full VPS/SPS/PPS and valid codec config so daemon forwards all 3 frames.
        let mut p_same = VideoPipeline::new();
        assert!(p_same.push_at(11, 100, true, &idr_a, true, t0).is_empty());
        assert!(p_same.push_at(12, 200, true, &idr_b, true, t0 + Duration::from_millis(10)).is_empty());
        assert!(p_same.push_at(13, 300, true, &delta_c, true, t0 + Duration::from_millis(20)).is_empty());
        let params_a = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS]);
        let flushed = p_same.push_at(10, 100, false, &params_a, true, t0 + Duration::from_millis(25));
        let acks: Vec<Option<u32>> = flushed.iter().map(|c| c.ack_ts).collect();
        assert_eq!(acks, vec![Some(100), Some(200), Some(300)]);
        for idx in [0usize, 1usize] {
            let f = flushed[idx].frame.as_ref().expect("configured keyframe");
            assert!(f.key);
            assert!(hevc_has_parameter_sets(&f.data), "keyframe {idx} missing VPS/SPS/PPS");
            assert_eq!(hevc_codec(&f.data).as_deref(), Some("hvc1.1.6.L150.B0"));
        }
        let f_delta = flushed[2].frame.as_ref().expect("trailing delta");
        assert!(!f_delta.key);
        assert!(!p_same.take_keyframe_wanted());

        // 2b. Second queued keyframe carries partial conflicting own params (SPS_B + PPS_B without VPS) -> must NOT be
        //     emitted or ACKed with frame 1's VPS_A, trailing delta depending on it is skipped, and keyframe_wanted=true.
        let mut p_conflict = VideoPipeline::new();
        assert!(p_conflict.push_at(11, 100, true, &idr_a, true, t0).is_empty());
        let partial_b = build_ap(&[SPS_B, PPS_B, &idr_b]);
        assert!(p_conflict.push_at(12, 200, true, &partial_b, true, t0 + Duration::from_millis(10)).is_empty());
        assert!(p_conflict.push_at(13, 300, true, &delta_c, true, t0 + Duration::from_millis(20)).is_empty());
        let flushed_c = p_conflict.push_at(10, 100, false, &params_a, true, t0 + Duration::from_millis(25));
        assert_eq!(flushed_c.len(), 1, "only verified frame 1 may be emitted: {} entries", flushed_c.len());
        assert_eq!(flushed_c[0].ack_ts, Some(100));
        assert_eq!(hevc_codec(&flushed_c[0].frame.as_ref().unwrap().data).as_deref(), Some("hvc1.1.6.L150.B0"));
        assert!(p_conflict.take_keyframe_wanted(), "dropped incompatible second keyframe must request fresh keyframe");

        // 2c. Expiry when two parameter-less keyframes arrive and params never arrive -> neither keyframe is ACKed.
        let mut p_exp = VideoPipeline::new();
        assert!(p_exp.push_at(11, 100, true, &idr_a, true, t0).is_empty());
        assert!(p_exp.push_at(12, 200, true, &idr_b, true, t0 + Duration::from_millis(10)).is_empty());
        let expired = p_exp.flush_expired(t0 + STARTUP_KEY_HOLD_WINDOW);
        assert!(expired.iter().all(|c| c.ack_ts != Some(100) && c.ack_ts != Some(200)));
        assert!(expired.is_empty(), "neither unconfigured keyframe may be emitted on expiry");
        assert!(p_exp.take_keyframe_wanted());
    }

    /// P3 regression: when the first startup packet carries SPS + PPS + IDR slices without VPS (buffered in `reorder`
    /// while `next_seq` is still `None`) and the stream stalls without further packets, advancing the clock to
    /// `STARTUP_KEY_HOLD_WINDOW` must clear the stale reorder entry and trigger `keyframe_wanted`; if standalone VPS
    /// arrives within the deadline, the complete first keyframe still reassembles with zero extra keyframe requests.
    #[test]
    fn hevc_startup_sps_pps_without_vps_expires_and_requests_keyframe_when_stream_stalls() {
        let slice1 = [0x28u8, 0x01, 0xAF, 0x11];
        let slice2 = [0x28u8, 0x01, 0x20, 0x22];
        let ap_sps_pps_slices = build_ap(&[TEST_SPS, TEST_PPS, &slice1, &slice2]);
        let t0 = Instant::now();

        // 1. Stalled stream (no further packets after SPS+PPS+slices without VPS): expires cleanly at deadline.
        let mut p = VideoPipeline::new();
        assert!(p.push_at(11, 100, true, &ap_sps_pps_slices, true, t0).is_empty());
        assert_eq!(p.reorder.len(), 1);
        assert!(p.flush_expired(t0 + STARTUP_KEY_HOLD_WINDOW - Duration::from_millis(1)).is_empty());
        assert!(!p.take_keyframe_wanted(), "must wait until STARTUP_KEY_HOLD_WINDOW elapses");
        assert_eq!(p.reorder.len(), 1);

        assert!(p.flush_expired(t0 + STARTUP_KEY_HOLD_WINDOW).is_empty());
        assert!(p.reorder.is_empty(), "stale VPS-less startup packet must be cleared on expiry");
        assert!(p.take_keyframe_wanted(), "expired VPS-less startup packet must request a fresh keyframe");

        // Follow-up complete keyframe sent in response to the keyframe request syncs and decodes cleanly.
        let fresh = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &slice1, &slice2]);
        let recovered = p.push_at(20, 200, true, &fresh, true, t0 + Duration::from_millis(200));
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].ack_ts, Some(200));
        let f_rec = recovered[0].frame.as_ref().expect("recovered keyframe");
        assert!(f_rec.key && hevc_has_parameter_sets(&f_rec.data));
        assert_eq!(hevc_codec(&f_rec.data).as_deref(), Some("hvc1.1.6.L150.B0"));

        // 2. Control case: standalone VPS arrives BEFORE the deadline -> complete first keyframe with no extra request.
        let mut p_ok = VideoPipeline::new();
        assert!(p_ok.push_at(11, 100, true, &ap_sps_pps_slices, true, t0).is_empty());
        assert!(p_ok.flush_expired(t0 + Duration::from_millis(100)).is_empty());
        assert!(!p_ok.take_keyframe_wanted());
        let ok_frames = p_ok.push_at(10, 100, false, TEST_VPS, true, t0 + Duration::from_millis(140));
        assert_eq!(ok_frames.len(), 1);
        assert_eq!(ok_frames[0].ack_ts, Some(100));
        let f_ok = ok_frames[0].frame.as_ref().expect("reassembled first keyframe");
        assert!(f_ok.key && hevc_has_parameter_sets(&f_ok.data));
        assert_eq!(hevc_codec(&f_ok.data).as_deref(), Some("hvc1.1.6.L150.B0"));
        let types: Vec<Option<u8>> = nal_units(&f_ok.data).into_iter().map(nal_type).collect();
        assert_eq!(types, vec![Some(32), Some(33), Some(34), Some(20), Some(20)]);
        assert!(!p_ok.take_keyframe_wanted());
    }

    #[test]
    fn ap_nals_handles_complete_empty_and_truncated_packets() {
        // Complete AP yields every NAL unit cleanly.
        let full = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS]);
        let items: Vec<_> = ap_nals(&full).collect();
        assert_eq!(items, vec![Ok(TEST_VPS), Ok(TEST_SPS), Ok(TEST_PPS)]);
        assert!(is_param_only_payload(&full));

        // Header-only AP (no entries) yields empty and is not considered param-only.
        let empty = [NAL_TYPE_AP << 1, 0x01];
        assert!(ap_nals(&empty).next().is_none());
        assert!(!is_param_only_payload(&empty));

        // Truncated second NAL yields the first complete NAL followed by a single terminal Err(()).
        let mut truncated = build_ap(&[TEST_VPS, TEST_SPS]);
        truncated.pop();
        let items: Vec<_> = ap_nals(&truncated).collect();
        assert_eq!(items, vec![Ok(TEST_VPS), Err(())]);
        // Tolerant callers keep the leading complete NAL; strict is_param_only_payload rejects truncation.
        let tolerant: Vec<_> = ap_nals(&truncated).map_while(std::result::Result::ok).collect();
        assert_eq!(tolerant, vec![TEST_VPS]);
        assert!(!is_param_only_payload(&truncated));
    }

    #[test]
    fn hevc_fu_single_packet_start_and_end_reassembles_and_clears_active() {
        let mut p = VideoPipeline::new();
        let init = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]);
        assert_eq!(p.push(1, 100, true, &init, true).len(), 1);
        assert!(!p.take_keyframe_wanted());

        // Single-packet FU with both S=1 and E=1 (FU header = 0x80 | 0x40 | FuType=1 = 0xC1),
        // carrying non-zero LayerId/TID bits ([0x63, 0x15]) to verify RFC 7798 header reconstruction.
        let fu_se = [0x63u8, 0x15, 0xC1, 0x90, 0xAA, 0xBB];
        let out = p.push(2, 200, true, &fu_se, true);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ack_ts, Some(200));
        let frame = out[0].frame.as_ref().expect("single-packet S+E FU must emit a frame");
        assert!(!frame.key);
        assert_eq!(
            nal_units(&frame.data),
            vec![[0, 0, 0, 1, 0x03, 0x15, 0x90, 0xAA, 0xBB].as_slice()],
            "reconstructed NAL must preserve F/LayerId/TID and replace type with FuType"
        );
        assert!(!p.fu_active, "S+E FU must clear fu_active immediately");
        assert!(p.fu_buffer.is_empty(), "S+E FU must clear fu_buffer immediately");
        assert!(!p.take_keyframe_wanted());
    }

    #[test]
    fn hevc_fu_overflow_drops_frame_without_ack_and_recovers_on_next_frame() {
        let mut p = VideoPipeline::new();
        let init = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]);
        assert_eq!(p.push(1, 100, true, &init, true).len(), 1);
        assert!(!p.take_keyframe_wanted());

        // FU start carries half of MAX_FRAME_BYTES (first_slice = 1); continuation pushes total past MAX_FRAME_BYTES.
        let mut fu_start = vec![0x62u8, 0x01, 0x81, 0x90];
        fu_start.resize(3 + MAX_FRAME_BYTES / 2, 0x11);
        assert!(p.push(2, 200, false, &fu_start, true).is_empty());
        assert!(p.fu_active);

        let mut fu_cont = vec![0x62u8, 0x01, 0x01];
        fu_cont.resize(3 + MAX_FRAME_BYTES / 2 + 16, 0x22);
        assert!(p.push(3, 200, false, &fu_cont, true).is_empty());
        assert!(!p.fu_active, "FU overflow must reset fu_active");
        assert!(p.fu_buffer.is_empty(), "FU overflow must clear fu_buffer");
        assert!(p.take_keyframe_wanted(), "FU overflow must request a fresh keyframe");

        // Closing the overflowed timestamp with marker=true must emit nothing and must not ACK ts 200.
        let trailing_on_overflow = p.push(4, 200, true, &[0x02, 0x01, 0x90, 0x33], true);
        assert!(trailing_on_overflow.is_empty(), "overflowed frame must neither emit nor ACK");

        // The next clean frame recovers and ACKs normally.
        let next = p.push(5, 300, true, &[0x02, 0x01, 0x95, 0x44], true);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].ack_ts, Some(300));
        let f = next[0].frame.as_ref().expect("next frame after FU overflow");
        assert_eq!(nal_units(&f.data), vec![[0, 0, 0, 1, 0x02, 0x01, 0x95, 0x44].as_slice()]);
        assert!(!p.take_keyframe_wanted());
    }

    #[test]
    fn hevc_marker_during_active_fu_drops_partial_frame_without_ack_and_requests_keyframe() {
        let mut p = VideoPipeline::new();
        let init = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]);
        assert_eq!(p.push(1, 100, true, &init, true).len(), 1);
        assert!(!p.take_keyframe_wanted());

        // Frame 2 starts with a complete leading slice, followed by an FU whose end fragment never arrives
        // before RTP marker=true closes the frame.
        let slice1 = [0x02u8, 0x01, 0x90, 0x11];
        let fu_start_no_end = [0x62u8, 0x01, 0x81, 0x20, 0x22];
        assert!(p.push(2, 200, false, &slice1, true).is_empty());
        let closed = p.push(3, 200, true, &fu_start_no_end, true);
        assert!(closed.is_empty(), "marker while FU is still active must drop the partial frame without ACK");
        assert!(!p.fu_active, "marker during active FU must reset fu_active");
        assert!(p.fu_buffer.is_empty(), "marker during active FU must clear fu_buffer");
        assert!(p.take_keyframe_wanted(), "marker during active FU must request a fresh keyframe");

        // Follow-up clean frame emits only its own slice without leaking slice1 from aborted ts 200.
        let next = p.push(4, 300, true, &[0x02, 0x01, 0x95, 0x33], true);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].ack_ts, Some(300));
        let f = next[0].frame.as_ref().expect("clean frame after marker-aborted FU");
        assert_eq!(nal_units(&f.data), vec![[0, 0, 0, 1, 0x02, 0x01, 0x95, 0x33].as_slice()]);
        assert!(!p.take_keyframe_wanted());

        // Boundary 1: the next picture starts at a new timestamp while that FU is still open (no marker closed the
        // previous one): the partial picture must not be delivered and a fresh keyframe must be requested.
        let mut p_ts = VideoPipeline::new();
        assert_eq!(p_ts.push(1, 100, true, &init, true).len(), 1);
        assert!(!p_ts.take_keyframe_wanted());
        assert!(p_ts.push(2, 200, false, &slice1, true).is_empty());
        assert!(p_ts.push(3, 200, false, &fu_start_no_end, true).is_empty());
        let next_ts = p_ts.push(4, 300, true, &[0x02, 0x01, 0x95, 0x33], true);
        assert_eq!(next_ts.len(), 1, "the interrupted picture must not be delivered");
        assert_eq!(next_ts[0].ack_ts, Some(300));
        let f_ts = next_ts[0].frame.as_ref().expect("clean frame after a timestamp boundary");
        assert_eq!(
            nal_units(&f_ts.data),
            vec![[0, 0, 0, 1, 0x02, 0x01, 0x95, 0x33].as_slice()],
            "the partial picture must not leak into the next one"
        );
        assert!(!p_ts.fu_active);
        assert!(p_ts.take_keyframe_wanted(), "an open FU cut off by a new timestamp must request a keyframe");

        // Boundary 2: a non-FU NAL with marker=true at the same timestamp shortens the picture instead of ending it.
        let mut p_same = VideoPipeline::new();
        assert_eq!(p_same.push(1, 100, true, &init, true).len(), 1);
        assert!(!p_same.take_keyframe_wanted());
        assert!(p_same.push(2, 200, false, &slice1, true).is_empty());
        assert!(p_same.push(3, 200, false, &fu_start_no_end, true).is_empty());
        let interrupted = p_same.push(4, 200, true, &[0x02, 0x01, 0x95, 0x33], true);
        assert!(interrupted.is_empty(), "a NAL interrupting an open FU must drop the partial picture without ACK");
        assert!(!p_same.fu_active);
        assert_eq!(p_same.skip_corrupt_ts, Some(200), "the rest of the interrupted timestamp must be skipped");
        assert!(p_same.take_keyframe_wanted(), "a NAL interrupting an open FU must request a keyframe");
        assert!(p_same.push(5, 200, true, &[0x02, 0x01, 0xA0, 0xCC], true).is_empty());
        let next_same = p_same.push(6, 300, true, &[0x02, 0x01, 0x95, 0xDD], true);
        assert_eq!(next_same.len(), 1);
        assert_eq!(next_same[0].ack_ts, Some(300));
        let f_same = next_same[0].frame.as_ref().expect("clean frame after the interrupted timestamp");
        assert_eq!(nal_units(&f_same.data), vec![[0, 0, 0, 1, 0x02, 0x01, 0x95, 0xDD].as_slice()]);
        assert!(!p_same.take_keyframe_wanted());
    }

    #[test]
    fn hevc_midstream_orphan_fu_continuation_aborts_frame_skips_timestamp_and_recovers() {
        let mut p = VideoPipeline::new();
        let init = build_ap(&[TEST_VPS, TEST_SPS, TEST_PPS, &[0x28, 0x01, 0x91]]);
        assert_eq!(p.push(1, 100, true, &init, true).len(), 1);
        assert!(!p.take_keyframe_wanted());

        // Frame 2 delivers slice 1, then an orphan FU continuation (S=0, E=0 while !fu_active).
        assert!(p.push(2, 200, false, &[0x02, 0x01, 0x90, 0x11], true).is_empty());
        let orphan = [0x62u8, 0x01, 0x01, 0xAA, 0xBB];
        assert!(p.push(3, 200, false, &orphan, true).is_empty());
        assert_eq!(p.skip_corrupt_ts, Some(200), "orphan FU must mark the entire timestamp corrupt");
        assert!(p.take_keyframe_wanted(), "orphan FU must request a fresh keyframe");

        // Any remaining packet carrying the same corrupt timestamp (even a valid single NAL with marker=true)
        // must be skipped without emitting or ACKing ts 200.
        let late_same_ts = p.push(4, 200, true, &[0x02, 0x01, 0xA0, 0xCC], true);
        assert!(late_same_ts.is_empty(), "remaining packets of corrupt timestamp must not emit or ACK");
        assert_eq!(p.skip_corrupt_ts, Some(200));

        // Contiguous transition to a new timestamp clears skip_corrupt_ts and emits cleanly.
        let next = p.push(5, 300, true, &[0x02, 0x01, 0x95, 0xDD], true);
        assert_eq!(p.skip_corrupt_ts, None);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].ack_ts, Some(300));
        let f = next[0].frame.as_ref().expect("clean frame after orphan FU timestamp");
        assert_eq!(nal_units(&f.data), vec![[0, 0, 0, 1, 0x02, 0x01, 0x95, 0xDD].as_slice()]);
        assert!(!p.take_keyframe_wanted());
    }
}
