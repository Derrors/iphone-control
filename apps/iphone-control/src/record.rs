//! `iphone-control record`: zero-ffmpeg native HEVC screen recording into standard fragmented MP4 (fMP4).
//!
//! Connects to the local daemon's `Request::ScreenStream` (iOS 27+ CoreDevice HEVC stream), parses
//! VPS/SPS/PPS in pure Rust via [`ictl_video::fmp4`], and writes progressive `ftyp` + `moov` +
//! `moof`/`mdat` fragments to disk with `0600` private permissions (`O_NOFOLLOW` on Unix).

use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use ictl_protocol::{self as protocol, ScreenMsg};
use ictl_video::fmp4::{
    Fmp4Error, Fmp4Summary, HevcConfig, HevcFmp4Writer, annexb_to_length_prefixed, extract_hevc_config,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

/// Maximum accepted payload length for a single framed [`ScreenMsg`] (16 MiB), preventing OOM on malformed streams.
pub const MAX_SCREEN_FRAME: usize = 16 * 1024 * 1024;
/// Maximum accepted `--duration` value (365 days in seconds), preventing `Duration` / `Instant` overflow panics.
const MAX_RECORD_DURATION_SECS: f64 = 86_400.0 * 365.0;
/// Bounded wait after the first cold-start keyframe when `ScreenMsg::Info { rotation }` has not arrived yet.
const INITIAL_ROTATION_WAIT: Duration = Duration::from_millis(100);
/// Maximum frames buffered in memory during [`INITIAL_ROTATION_WAIT`] before flushing immediately at 0°.
const MAX_ROTATION_WAIT_FRAMES: usize = 16;

/// Result of a completed [`record_to_file`] capture.
#[derive(Debug, Clone)]
pub struct RecordOutcome {
    pub path: PathBuf,
    pub summary: Fmp4Summary,
    /// `true` when the stream changed HEVC parameter sets (VPS/SPS/PPS) mid-recording and the recorder
    /// flushed all prior frames cleanly so the saved `.mp4` remains valid and playable.
    pub config_changed: bool,
}

/// Entry point for `iphone-control record [--out <FILE>] [--duration <SECS>]`.
pub async fn run(socket: &Path, out: Option<PathBuf>, duration: Option<f64>) -> anyhow::Result<()> {
    let limit = validate_duration(duration)?;
    let path = out.unwrap_or_else(default_output_path);
    // Pre-validate output path before touching the daemon so symlink/dir errors fail fast.
    let _ = crate::diagnose::validate_output_path(&path)?;

    let (stop_tx, stop_rx) = watch::channel(false);
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(windows)]
    let mut term = protocol::ConsoleEnd::new()?;

    let sig_tx = stop_tx.clone();
    let sig_task = tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        let _ = sig_tx.send(true);
    });

    if let Some(d) = limit {
        eprintln!(
            "{}",
            ictl_l10n::trf!(
                "正在录制屏幕 -> {}（最长 {:.1} 秒，按 Ctrl-C 可提前停止）...",
                "Recording screen -> {} (up to {:.1}s; press Ctrl-C to stop early)...",
                path.display(),
                d.as_secs_f64()
            )
        );
    } else {
        eprintln!(
            "{}",
            ictl_l10n::trf!(
                "正在录制屏幕 -> {}（按 Ctrl-C 停止）...",
                "Recording screen -> {} (press Ctrl-C to stop)...",
                path.display()
            )
        );
    }

    let result = record_to_file(socket, &path, limit, stop_rx).await;
    sig_task.abort();
    let outcome = result?;

    if outcome.config_changed {
        eprintln!(
            "{}",
            ictl_l10n::trf!(
                "警告：视频流参数变化（如码率/分辨率切换），已提前干净收尾并保存前 {} 帧完整可播视频",
                "Warning: video stream parameters changed mid-recording (e.g. bitrate/resolution switch); cleanly flushed and saved the first {} playable frames",
                outcome.summary.frames
            )
        );
    }
    println!("{}", format_saved_summary(&outcome));
    Ok(())
}

/// Validates `--duration <SECS>` (must be finite, strictly positive, and within safe timer bounds).
pub(crate) fn validate_duration(duration: Option<f64>) -> anyhow::Result<Option<Duration>> {
    match duration {
        None => Ok(None),
        Some(secs) => {
            if secs.is_finite()
                && secs > 0.0
                && secs <= MAX_RECORD_DURATION_SECS
                && let Ok(d) = Duration::try_from_secs_f64(secs)
                && !d.is_zero()
                && tokio::time::Instant::now().checked_add(d).is_some()
            {
                return Ok(Some(d));
            }
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "无效的录制时长：{secs}（必须是大于 0 且不超过 31536000 秒的有限正数）",
                    "Invalid recording duration: {secs} (must be a positive finite number of seconds, up to 31536000s)"
                )
            );
        }
    }
}

pub(crate) fn default_output_path() -> PathBuf {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    PathBuf::from(format!("iphone-record-{ts}.mp4"))
}

pub(crate) fn format_saved_summary(outcome: &RecordOutcome) -> String {
    let secs = outcome.summary.duration().as_secs_f64();
    let kb = outcome.summary.bytes_written as f64 / 1024.0;
    ictl_l10n::trf!(
        "已保存录屏：{}（{} 帧，{:.1} 秒，{:.1} KB）",
        "Saved recording: {} ({} frames, {:.1}s, {:.1} KB)",
        outcome.path.display(),
        outcome.summary.frames,
        secs,
        kb
    )
}

/// Records the local daemon's `Request::ScreenStream` into an HEVC fMP4 file at `path`.
///
/// Delays creating `path` until the first decodable HEVC keyframe arrives (so unsupported WDA
/// devices or immediate stream errors leave no empty/corrupt file on disk). On cold start when
/// `ScreenMsg::Info { rotation }` has not arrived before the first keyframe, buffers frames for up
/// to 100 ms so a landscape rotation can still populate `tkhd` without dropping any frames.
pub async fn record_to_file(
    socket: &Path,
    path: &Path,
    duration: Option<Duration>,
    mut stop: watch::Receiver<bool>,
) -> anyhow::Result<RecordOutcome> {
    let (dir, _) = crate::diagnose::validate_output_path(path)?;

    let (mut reader, writer_half) = match protocol::open_screen_stream(socket, None, false).await {
        Ok(Ok(s)) => s,
        Ok(Err(msg)) => bail!("{msg}"),
        Err(e) => {
            return Err(anyhow::Error::new(e)).with_context(|| {
                ictl_l10n::trf!(
                    "连不上守护进程（{}）；确认它在运行（iphone-control status）",
                    "Can't reach the daemon ({}); make sure it is running (iphone-control status)",
                    socket.display()
                )
            });
        }
    };

    enum MuxState {
        WaitingKey {
            rotation: Option<u32>,
        },
        WaitingRotation {
            config: HevcConfig,
            buffered: Vec<(Vec<u8>, bool, Instant)>,
            buffered_bytes: usize,
            deadline: tokio::time::Instant,
        },
        Writing {
            writer: HevcFmp4Writer<BufWriter<File>>,
        },
    }

    enum ReplayStop {
        Continue,
        ConfigChanged,
        MuxError(Fmp4Error),
    }

    let mut state = MuxState::WaitingKey { rotation: None };
    let mut msg_reader = ScreenMsgReader::default();
    let mut config_changed = false;
    let mut stream_err: Option<io::Error> = None;
    let mut mux_err: Option<Fmp4Error> = None;

    let mut duration_sleep = duration.map(|d| Box::pin(tokio::time::sleep(d)));

    let open_and_replay = |dir: &Path,
                           path: &Path,
                           config: HevcConfig,
                           rotation: u32,
                           buffered: Vec<(Vec<u8>, bool, Instant)>|
     -> anyhow::Result<(HevcFmp4Writer<BufWriter<File>>, ReplayStop)> {
        if dir != Path::new(".") {
            ictl_fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        }
        let file = open_private_output(path).with_context(|| path.display().to_string())?;
        let mut writer = match HevcFmp4Writer::new(BufWriter::new(file), config, rotation) {
            Ok(w) => w,
            Err(e) => {
                let _ = std::fs::remove_file(path);
                return Err(e.into());
            }
        };
        let mut stop = ReplayStop::Continue;
        for (frame, key, at) in buffered {
            match writer.push_frame(&frame, key, at) {
                Ok(()) | Err(Fmp4Error::EmptySample) => {}
                Err(Fmp4Error::ConfigChanged) => {
                    stop = ReplayStop::ConfigChanged;
                    break;
                }
                Err(e) => {
                    stop = ReplayStop::MuxError(e);
                    break;
                }
            }
        }
        Ok((writer, stop))
    };

    loop {
        if *stop.borrow() {
            break;
        }
        let rot_deadline = match &state {
            MuxState::WaitingRotation { deadline, .. } => Some(*deadline),
            _ => None,
        };

        let msg = tokio::select! {
            biased;
            r = stop.changed() => {
                if r.is_err() || *stop.borrow() {
                    break;
                }
                continue;
            }
            () = async {
                if let Some(sleep) = duration_sleep.as_mut() {
                    sleep.as_mut().await;
                }
            }, if duration_sleep.is_some() => {
                break;
            }
            () = async {
                if let Some(dl) = rot_deadline {
                    tokio::time::sleep_until(dl).await;
                }
            }, if rot_deadline.is_some() => {
                // 100 ms initial rotation wait elapsed -> start writing with 0° and replay all buffered frames.
                if let MuxState::WaitingRotation { config, buffered, .. } =
                    std::mem::replace(&mut state, MuxState::WaitingKey { rotation: Some(0) })
                {
                    let (writer, replay_stop) = open_and_replay(&dir, path, config, 0, buffered)?;
                    state = MuxState::Writing { writer };
                    match replay_stop {
                        ReplayStop::Continue => {}
                        ReplayStop::ConfigChanged => {
                            config_changed = true;
                            break;
                        }
                        ReplayStop::MuxError(e) => {
                            mux_err = Some(e);
                            break;
                        }
                    }
                }
                continue;
            }
            res = msg_reader.next_msg(&mut reader) => match res {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        };

        let (kind, body) = msg;
        if kind == ScreenMsg::Info as u8 {
            if let Some(rot) = parse_rotation_info(&body) {
                match std::mem::replace(&mut state, MuxState::WaitingKey { rotation: Some(rot) }) {
                    MuxState::WaitingKey { .. } => {
                        state = MuxState::WaitingKey { rotation: Some(rot) };
                    }
                    MuxState::WaitingRotation { config, buffered, .. } => {
                        let (writer, replay_stop) = open_and_replay(&dir, path, config, rot, buffered)?;
                        state = MuxState::Writing { writer };
                        match replay_stop {
                            ReplayStop::Continue => {}
                            ReplayStop::ConfigChanged => {
                                config_changed = true;
                                break;
                            }
                            ReplayStop::MuxError(e) => {
                                mux_err = Some(e);
                                break;
                            }
                        }
                    }
                    MuxState::Writing { writer } => {
                        // Track header `tkhd` is already written; keep recording uninterrupted.
                        state = MuxState::Writing { writer };
                    }
                }
            }
        } else if kind == ScreenMsg::Key as u8 {
            let now = Instant::now();
            match &mut state {
                MuxState::WaitingKey { rotation } => {
                    let Ok(config) = extract_hevc_config(&body) else {
                        continue;
                    };
                    if annexb_to_length_prefixed(&body).is_err() {
                        continue;
                    }
                    if let Some(rot) = *rotation {
                        let (writer, replay_stop) = open_and_replay(&dir, path, config, rot, vec![(body, true, now)])?;
                        state = MuxState::Writing { writer };
                        match replay_stop {
                            ReplayStop::Continue => {}
                            ReplayStop::ConfigChanged => {
                                config_changed = true;
                                break;
                            }
                            ReplayStop::MuxError(e) => {
                                mux_err = Some(e);
                                break;
                            }
                        }
                    } else {
                        let len = body.len();
                        state = MuxState::WaitingRotation {
                            config,
                            buffered: vec![(body, true, now)],
                            buffered_bytes: len,
                            deadline: tokio::time::Instant::now() + INITIAL_ROTATION_WAIT,
                        };
                    }
                }
                MuxState::WaitingRotation { buffered, buffered_bytes, .. } => {
                    *buffered_bytes = buffered_bytes.saturating_add(body.len());
                    buffered.push((body, true, now));
                    let full = buffered.len() >= MAX_ROTATION_WAIT_FRAMES || *buffered_bytes >= MAX_SCREEN_FRAME;
                    if full
                        && let MuxState::WaitingRotation { config, buffered, .. } =
                            std::mem::replace(&mut state, MuxState::WaitingKey { rotation: Some(0) })
                    {
                        let (writer, replay_stop) = open_and_replay(&dir, path, config, 0, buffered)?;
                        state = MuxState::Writing { writer };
                        match replay_stop {
                            ReplayStop::Continue => {}
                            ReplayStop::ConfigChanged => {
                                config_changed = true;
                                break;
                            }
                            ReplayStop::MuxError(e) => {
                                mux_err = Some(e);
                                break;
                            }
                        }
                    }
                }
                MuxState::Writing { writer } => match writer.push_frame(&body, true, now) {
                    Ok(()) | Err(Fmp4Error::EmptySample) => {}
                    Err(Fmp4Error::ConfigChanged) => {
                        config_changed = true;
                        break;
                    }
                    Err(e) => {
                        mux_err = Some(e);
                        break;
                    }
                },
            }
        } else if kind == ScreenMsg::Delta as u8 {
            let now = Instant::now();
            match &mut state {
                MuxState::WaitingKey { .. } => {}
                MuxState::WaitingRotation { buffered, buffered_bytes, .. } => {
                    *buffered_bytes = buffered_bytes.saturating_add(body.len());
                    buffered.push((body, false, now));
                    let full = buffered.len() >= MAX_ROTATION_WAIT_FRAMES || *buffered_bytes >= MAX_SCREEN_FRAME;
                    if full
                        && let MuxState::WaitingRotation { config, buffered, .. } =
                            std::mem::replace(&mut state, MuxState::WaitingKey { rotation: Some(0) })
                    {
                        let (writer, replay_stop) = open_and_replay(&dir, path, config, 0, buffered)?;
                        state = MuxState::Writing { writer };
                        match replay_stop {
                            ReplayStop::Continue => {}
                            ReplayStop::ConfigChanged => {
                                config_changed = true;
                                break;
                            }
                            ReplayStop::MuxError(e) => {
                                mux_err = Some(e);
                                break;
                            }
                        }
                    }
                }
                MuxState::Writing { writer } => match writer.push_frame(&body, false, now) {
                    Ok(()) | Err(Fmp4Error::EmptySample) => {}
                    Err(Fmp4Error::ConfigChanged) => {
                        config_changed = true;
                        break;
                    }
                    Err(e) => {
                        mux_err = Some(e);
                        break;
                    }
                },
            }
        }
    }

    // Drop daemon socket early so the daemon decrements `screen_viewers` immediately while we flush to disk.
    drop((reader, writer_half));

    // If stop/EOF arrived while still inside the 100 ms cold-start rotation wait, flush buffered frames at 0°.
    if let MuxState::WaitingRotation { config, buffered, .. } = state {
        let (writer, replay_stop) = open_and_replay(&dir, path, config, 0, buffered)?;
        state = MuxState::Writing { writer };
        match replay_stop {
            ReplayStop::Continue => {}
            ReplayStop::ConfigChanged => config_changed = true,
            ReplayStop::MuxError(e) => {
                if mux_err.is_none() {
                    mux_err = Some(e);
                }
            }
        }
    }

    match state {
        MuxState::WaitingKey { .. } | MuxState::WaitingRotation { .. } => {
            if let Some(err) = stream_err {
                return Err(anyhow::Error::new(err)).with_context(|| {
                    ictl_l10n::tr!(
                        "读取屏幕流失败，未生成录屏文件",
                        "Failed reading screen stream; no recording written"
                    )
                });
            }
            bail!(
                "{}",
                ictl_l10n::tr!(
                    "未收到任何有效关键帧，未生成录屏文件",
                    "No valid HEVC keyframe received; no recording file written"
                )
            );
        }
        MuxState::Writing { mut writer } => {
            // Always flush any valid prior buffered frames + BufWriter + sync_all before returning (including on
            // mid-stream mux/stream errors), and drop the File handle before unlinking any 0-fragment shell file.
            let flush_err = if config_changed { None } else { writer.flush_all_pending().err() };
            let (summary, io_err) = {
                let (mut bw, summary) = writer.into_inner();
                let mut io_err = bw.flush().err();
                match bw.into_inner() {
                    Ok(file) => {
                        if let Err(e) = file.sync_all()
                            && io_err.is_none()
                        {
                            io_err = Some(e);
                        }
                    }
                    Err(e) => {
                        if io_err.is_none() {
                            io_err = Some(e.into_error());
                        }
                    }
                }
                (summary, io_err)
            };

            let first_err: Option<anyhow::Error> = mux_err
                .or(flush_err)
                .map(anyhow::Error::new)
                .or_else(|| io_err.map(anyhow::Error::new))
                .or_else(|| stream_err.map(anyhow::Error::new));

            if summary.frames == 0 || summary.fragments == 0 {
                let _ = std::fs::remove_file(path);
                if let Some(err) = first_err {
                    return Err(err).with_context(|| {
                        ictl_l10n::tr!(
                            "录屏失败且未写入完整分片，已清理空录屏文件",
                            "Recording failed before writing a complete fragment; removed empty recording file"
                        )
                    });
                }
                bail!(
                    "{}",
                    ictl_l10n::tr!(
                        "未写入任何有效帧，已清理空录屏文件",
                        "No valid frames written; removed empty recording file"
                    )
                );
            }
            if let Some(err) = first_err {
                return Err(err).with_context(|| {
                    ictl_l10n::trf!(
                        "录屏中途出错（已尽可能刷出前 {} 帧至 {}）",
                        "Recording error (flushed {} prior frames to {})",
                        summary.frames,
                        path.display()
                    )
                });
            }
            Ok(RecordOutcome { path: path.to_path_buf(), summary, config_changed })
        }
    }
}

fn parse_rotation_info(body: &[u8]) -> Option<u32> {
    let val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let rot = val.get("rotation")?.as_u64()?;
    u32::try_from(rot).ok()
}

/// Cancellation-safe incremental reader for `[kind: 1B][len: 4B BE][body]` screen stream messages.
///
/// Preserves partial header/body bytes across `tokio::select!` cancellations (such as the 100 ms
/// cold-start `INITIAL_ROTATION_WAIT` timer firing mid-frame) so the stream never loses framing.
#[derive(Default)]
struct ScreenMsgReader {
    hdr: [u8; 5],
    hdr_read: usize,
    body: Vec<u8>,
    body_read: usize,
    body_len: Option<usize>,
}

impl ScreenMsgReader {
    async fn next_msg<R: AsyncRead + Unpin>(&mut self, stream: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
        while self.hdr_read < self.hdr.len() {
            let n = stream.read(&mut self.hdr[self.hdr_read..]).await?;
            if n == 0 {
                return if self.hdr_read == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated screen stream header"))
                };
            }
            self.hdr_read += n;
        }
        let len = match self.body_len {
            Some(l) => l,
            None => {
                let l = u32::from_be_bytes([self.hdr[1], self.hdr[2], self.hdr[3], self.hdr[4]]) as usize;
                if l > MAX_SCREEN_FRAME {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("screen stream frame length {l} exceeds {MAX_SCREEN_FRAME} byte limit"),
                    ));
                }
                self.body = vec![0u8; l];
                self.body_read = 0;
                self.body_len = Some(l);
                l
            }
        };
        while self.body_read < len {
            let n = stream.read(&mut self.body[self.body_read..len]).await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated screen stream frame body"));
            }
            self.body_read += n;
        }
        let kind = self.hdr[0];
        let body = std::mem::take(&mut self.body);
        self.hdr_read = 0;
        self.body_read = 0;
        self.body_len = None;
        Ok(Some((kind, body)))
    }
}

/// Opens `path` as a fresh private regular file. An existing file there is removed first and a new inode created
/// (`create_new`): a FIFO can't block the runtime thread, a hard link's other name is left as it is, and nothing
/// already on disk is truncated or chmodded
#[cfg(unix)]
fn open_private_output(path: &Path) -> io::Result<File> {
    use ictl_fs::unixfs::{OpenOptionsExt as _, PermissionsExt as _, open_no_follow};

    remove_existing_output(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600);
    let file = open_no_follow(&mut opts, 0, path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_private_output(path: &Path) -> io::Result<File> {
    remove_existing_output(path)?;
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

/// Clears the way for a new output file: a file already at `path` goes (a fresh inode is made afterwards), anything
/// that isn't a regular file is refused (a FIFO without a reader would block the open for ever)
fn remove_existing_output(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to write to symlink {}", path.display()),
        )),
        Ok(meta) if meta.is_dir() => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is a directory", path.display())))
        }
        Ok(meta) if !meta.is_file() => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a regular file", path.display())))
        }
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    fn synthetic_hevc_sps(coded_w: u32, coded_h: u32) -> Vec<u8> {
        struct Bw {
            bytes: Vec<u8>,
            cur: u8,
            used: u8,
        }
        impl Bw {
            fn bit(&mut self, b: u8) {
                self.cur = (self.cur << 1) | (b & 1);
                self.used += 1;
                if self.used == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.used = 0;
                }
            }
            fn bits(&mut self, v: u32, n: usize) {
                for i in (0..n).rev() {
                    self.bit(((v >> i) & 1) as u8);
                }
            }
            fn ue(&mut self, v: u32) {
                let code = u64::from(v) + 1;
                let bits = (64 - code.leading_zeros()) as usize;
                for _ in 0..(bits - 1) {
                    self.bit(0);
                }
                for i in (0..bits).rev() {
                    self.bit(((code >> i) & 1) as u8);
                }
            }
            fn finish(mut self) -> Vec<u8> {
                self.bit(1);
                while self.used != 0 {
                    self.bit(0);
                }
                let mut out = Vec::new();
                let mut zeros = 0usize;
                for b in self.bytes {
                    if zeros >= 2 && b <= 3 {
                        out.push(0x03);
                        zeros = 0;
                    }
                    out.push(b);
                    zeros = if b == 0 { zeros + 1 } else { 0 };
                }
                out
            }
        }
        let mut bw = Bw { bytes: Vec::new(), cur: 0, used: 0 };
        bw.bits(0, 4);
        bw.bits(0, 3);
        bw.bit(1);
        for b in [0x01u8, 0x60, 0, 0, 0, 0xB0, 0, 0, 0, 0, 0, 150] {
            bw.bits(u32::from(b), 8);
        }
        bw.ue(0);
        bw.ue(1);
        bw.ue(coded_w);
        bw.ue(coded_h);
        bw.bit(0);
        bw.ue(0);
        bw.ue(0);
        let mut nal = vec![33 << 1, 0x01];
        nal.extend_from_slice(&bw.finish());
        nal
    }

    fn keyframe(coded_w: u32, coded_h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0, 0, 0, 1, 32 << 1, 0x01, 0x0c, 0x01]);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&synthetic_hevc_sps(coded_w, coded_h));
        out.extend_from_slice(&[0, 0, 0, 1, 34 << 1, 0x01, 0xc1, 0x73]);
        out.extend_from_slice(&[0, 0, 0, 1, 19 << 1, 0x01, 0xaa, 0xbb, 0xcc]);
        out
    }

    fn deltaframe() -> Vec<u8> {
        vec![0, 0, 0, 1, 1 << 1, 0x01, 0x11, 0x22, 0x33]
    }

    /// Reads the `tkhd` 3×3 matrix (9 big-endian `u32`s) from an fMP4 byte buffer.
    fn extract_tkhd_matrix(mp4: &[u8]) -> [u32; 9] {
        let pos = mp4.windows(4).position(|w| w == b"tkhd").expect("tkhd box present");
        // tkhd v0 layout from `b"tkhd"`: 4B kind + 4B ver/flags + 20B (times/id/res/dur) + 8B res + 8B (layer/alt/vol/res) = 44B
        let m_start = pos + 44;
        let mut m = [0u32; 9];
        for (i, slot) in m.iter_mut().enumerate() {
            *slot = u32::from_be_bytes(mp4[m_start + i * 4..m_start + (i + 1) * 4].try_into().unwrap());
        }
        m
    }

    #[test]
    fn validate_duration_rejects_non_positive_and_non_finite() {
        assert!(validate_duration(None).unwrap().is_none());
        assert_eq!(validate_duration(Some(2.5)).unwrap(), Some(Duration::from_millis(2500)));
        assert_eq!(validate_duration(Some(MAX_RECORD_DURATION_SECS)).unwrap(), Some(Duration::from_secs(86_400 * 365)));
        for bad in [
            0.0,
            -1.0,
            1e-300,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_RECORD_DURATION_SECS + 1.0,
            1e18,
            1e30,
            1e300,
            f64::MAX,
        ] {
            assert!(validate_duration(Some(bad)).is_err(), "must reject {bad}");
        }
    }

    #[tokio::test]
    async fn record_to_file_handles_cold_rotation_wait_config_change_lazy_create_and_oversized_frame() {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();

        // 1. Cold-start rotation Info arriving 30ms AFTER first Key (within 100ms buffer) -> tkhd gets 90° CW & zero dropped frames!
        let sock1 = dir.path().join("s1.sock");
        let l1 = protocol::ipc::Listener::bind(&sock1).unwrap();
        let out1 = dir.path().join("cold_rot.mp4");
        let srv1 = tokio::spawn(async move {
            let (mut peer, _) = l1.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
            peer.write_all(&ScreenMsg::Key.frame(&keyframe(320, 640))).await.unwrap();
            peer.write_all(&ScreenMsg::Delta.frame(&deltaframe())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            peer.write_all(&ScreenMsg::Info.frame(br#"{"rotation":90}"#)).await.unwrap();
            peer.write_all(&ScreenMsg::Delta.frame(&deltaframe())).await.unwrap();
            peer.shutdown().await.unwrap();
        });
        let (_tx1, rx1) = watch::channel(false);
        let res1 = record_to_file(&sock1, &out1, None, rx1).await.unwrap();
        srv1.await.unwrap();
        assert_eq!(res1.summary.frames, 3, "zero frames dropped during 100ms cold-start rotation wait");
        assert!(!res1.config_changed);
        let bytes1 = std::fs::read(&out1).unwrap();
        assert_eq!(
            extract_tkhd_matrix(&bytes1),
            ictl_video::fmp4::rotation_matrix(90, 320, 640),
            "late cold-start Info within 100ms must populate 90° CW tkhd matrix"
        );
        #[cfg(unix)]
        {
            use ictl_fs::unixfs::PermissionsExt as _;
            let mode = std::fs::metadata(&out1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "recording file must be private 0600");
        }

        // 2. Mid-stream SPS/resolution change flushes prior frames cleanly and returns Ok with config_changed=true.
        let sock2 = dir.path().join("s2.sock");
        let l2 = protocol::ipc::Listener::bind(&sock2).unwrap();
        let out2 = dir.path().join("cfg_change.mp4");
        let srv2 = tokio::spawn(async move {
            let (mut peer, _) = l2.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
            peer.write_all(&ScreenMsg::Info.frame(br#"{"rotation":0}"#)).await.unwrap();
            peer.write_all(&ScreenMsg::Key.frame(&keyframe(320, 640))).await.unwrap();
            peer.write_all(&ScreenMsg::Delta.frame(&deltaframe())).await.unwrap();
            // Different resolution keyframe triggers ConfigChanged.
            peer.write_all(&ScreenMsg::Key.frame(&keyframe(640, 960))).await.unwrap();
            peer.shutdown().await.unwrap();
        });
        let (_tx2, rx2) = watch::channel(false);
        let res2 = record_to_file(&sock2, &out2, None, rx2).await.unwrap();
        srv2.await.unwrap();
        assert!(res2.config_changed);
        assert_eq!(res2.summary.frames, 2, "must cleanly flush all prior frames before ConfigChanged");
        assert!(out2.exists());

        // 3. Unsupported daemon error (WDA iOS <= 26) leaves ZERO file on disk.
        let sock3 = dir.path().join("s3.sock");
        let l3 = protocol::ipc::Listener::bind(&sock3).unwrap();
        let out3 = dir.path().join("should_not_exist.mp4");
        let srv3 = tokio::spawn(async move {
            let (mut peer, _) = l3.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply =
                serde_json::to_string(&protocol::Response::error("The screen media stream needs iOS 27 or later"))
                    .unwrap()
                    + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
        });
        let (_tx3, rx3) = watch::channel(false);
        assert!(record_to_file(&sock3, &out3, None, rx3).await.is_err());
        srv3.await.unwrap();
        assert!(!out3.exists(), "failed/unsupported stream must never leave an empty .mp4 file");

        // 4. Oversized frame length (> MAX_SCREEN_FRAME) is rejected cleanly without OOM or creating a file.
        let sock4 = dir.path().join("s4.sock");
        let l4 = protocol::ipc::Listener::bind(&sock4).unwrap();
        let out4 = dir.path().join("oversized.mp4");
        let srv4 = tokio::spawn(async move {
            let (mut peer, _) = l4.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
            let mut bad_hdr = [0u8; 5];
            bad_hdr[0] = ScreenMsg::Key as u8;
            bad_hdr[1..5].copy_from_slice(&((MAX_SCREEN_FRAME as u32) + 1).to_be_bytes());
            peer.write_all(&bad_hdr).await.unwrap();
        });
        let (_tx4, rx4) = watch::channel(false);
        let err4 = record_to_file(&sock4, &out4, None, rx4).await.unwrap_err();
        srv4.await.unwrap();
        assert!(format!("{err4:#}").contains("exceeds"), "expected frame size cap error, got: {err4:#}");
        assert!(!out4.exists());

        // 5. External stop signal flushes buffered frames cleanly (matching `task run --record` teardown).
        let sock5 = dir.path().join("s5.sock");
        let l5 = protocol::ipc::Listener::bind(&sock5).unwrap();
        let out5 = dir.path().join("stopped.mp4");
        let (tx5, rx5) = watch::channel(false);
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let srv5 = tokio::spawn(async move {
            let (mut peer, _) = l5.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
            peer.write_all(&ScreenMsg::Key.frame(&keyframe(320, 640))).await.unwrap();
            peer.write_all(&ScreenMsg::Delta.frame(&deltaframe())).await.unwrap();
            let _ = sent_tx.send(());
            // Keep connection open until client closes upon stop signal.
            let mut sink = [0u8; 16];
            let _ = peer.read(&mut sink).await;
        });
        let rec5 = tokio::spawn({
            let sock5 = sock5.clone();
            let out5 = out5.clone();
            async move { record_to_file(&sock5, &out5, None, rx5).await }
        });
        sent_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx5.send(true).unwrap();
        let res5 = tokio::time::timeout(Duration::from_secs(3), rec5).await.unwrap().unwrap().unwrap();
        srv5.await.unwrap();
        assert_eq!(
            res5.summary.frames, 2,
            "stop signal inside 100ms rotation window must still flush all buffered frames"
        );
        assert!(std::fs::metadata(&out5).unwrap().len() > 100);

        // 6. Symlink output path is rejected upfront without modifying target.
        #[cfg(unix)]
        {
            let target = dir.path().join("victim.txt");
            std::fs::write(&target, b"keep-me").unwrap();
            let link = dir.path().join("link.mp4");
            ictl_fs::unixfs::symlink(&target, &link).unwrap();
            let (_tx6, rx6) = watch::channel(false);
            assert!(record_to_file(&sock1, &link, None, rx6).await.is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
        }

        // 7. Cancellation safety: a delta frame split across the 100 ms `INITIAL_ROTATION_WAIT` timeout must NOT lose
        //    framing when `rot_deadline` fires mid-read.
        let sock7 = dir.path().join("s7.sock");
        let l7 = protocol::ipc::Listener::bind(&sock7).unwrap();
        let out7 = dir.path().join("split_across_timeout.mp4");
        let srv7 = tokio::spawn(async move {
            let (mut peer, _) = l7.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
            peer.write_all(reply.as_bytes()).await.unwrap();
            peer.write_all(&ScreenMsg::Key.frame(&keyframe(320, 640))).await.unwrap();
            // Send only the first 7 bytes (header + 2 body bytes) of the delta frame, wait 140 ms so `rot_deadline`
            // fires mid-read, then send the rest of the delta frame + one more delta frame.
            let split_frame = ScreenMsg::Delta.frame(&deltaframe());
            peer.write_all(&split_frame[..7]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(140)).await;
            peer.write_all(&split_frame[7..]).await.unwrap();
            peer.write_all(&ScreenMsg::Delta.frame(&deltaframe())).await.unwrap();
            peer.shutdown().await.unwrap();
        });
        let (_tx7, rx7) = watch::channel(false);
        let res7 = record_to_file(&sock7, &out7, None, rx7).await.unwrap();
        srv7.await.unwrap();
        assert_eq!(
            res7.summary.frames, 3,
            "partial frame split across 100ms rotation timer must reassemble cleanly without desync"
        );

        // 8. Must-Fix #2: mid-stream `push_frame` error (corrupt keyframe missing PPS) after 1 valid frame (< 1s,
        //    so 0 fragments written yet) MUST flush the prior buffered frame + BufWriter + sync_all into a complete
        //    playable `ftyp`+`moov`+`moof`+`mdat` fMP4 instead of leaving an unplayable 0-fragment shell!
        //    Verify BOTH in `MuxState::Writing` (warm rotation) AND inside `open_and_replay` (cold-start buffer).
        let bad_keyframe_missing_pps = {
            let mut out = Vec::new();
            out.extend_from_slice(&[0, 0, 0, 1, 32 << 1, 0x01, 0x0c, 0x01]); // VPS
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&synthetic_hevc_sps(320, 640)); // SPS
            // PPS deliberately omitted -> triggers Fmp4Error::InvalidParameterSet("missing PPS")
            out.extend_from_slice(&[0, 0, 0, 1, 19 << 1, 0x01, 0xaa, 0xbb, 0xcc]);
            out
        };
        for (tag, send_early_info) in [("writing", true), ("replay", false)] {
            let sock8 = dir.path().join(format!("s8_{tag}.sock"));
            let l8 = protocol::ipc::Listener::bind(&sock8).unwrap();
            let out8 = dir.path().join(format!("mux_err_{tag}.mp4"));
            let bad = bad_keyframe_missing_pps.clone();
            let srv8 = tokio::spawn(async move {
                let (mut peer, _) = l8.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let reply = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";
                peer.write_all(reply.as_bytes()).await.unwrap();
                if send_early_info {
                    peer.write_all(&ScreenMsg::Info.frame(br#"{"rotation":0}"#)).await.unwrap();
                }
                peer.write_all(&ScreenMsg::Key.frame(&keyframe(320, 640))).await.unwrap();
                peer.write_all(&ScreenMsg::Key.frame(&bad)).await.unwrap();
                peer.shutdown().await.unwrap();
            });
            let (_tx8, rx8) = watch::channel(false);
            let err8 = record_to_file(&sock8, &out8, None, rx8).await.unwrap_err();
            srv8.await.unwrap();
            let msg8 = format!("{err8:#}");
            assert!(msg8.contains("PPS"), "{tag}: expected underlying PPS error, got: {msg8}");
            assert!(
                msg8.contains("1 帧") || msg8.contains("1 prior frame"),
                "{tag}: expected flushed prior frame count in error context, got: {msg8}"
            );
            let bytes8 = std::fs::read(&out8).unwrap();
            let mut pos = 0usize;
            let mut kinds = Vec::new();
            while pos + 8 <= bytes8.len() {
                let sz = u32::from_be_bytes(bytes8[pos..pos + 4].try_into().unwrap()) as usize;
                assert!(sz >= 8 && pos + sz <= bytes8.len(), "{tag}: malformed box at {pos}");
                kinds.push(&bytes8[pos + 4..pos + 8]);
                pos += sz;
            }
            assert_eq!(pos, bytes8.len(), "{tag}: truncated trailing bytes");
            assert_eq!(
                kinds,
                vec![b"ftyp".as_slice(), b"moov", b"moof", b"mdat"],
                "{tag}: mid-stream push_frame error must flush prior buffered frame as playable moof+mdat"
            );
        }
    }

    /// g5.8: an output that isn't a regular file (a FIFO with no reader) is refused before anything opens it, so the
    /// runtime thread never blocks on it; a file already at the path is replaced by a fresh private one instead of
    /// being truncated and chmodded in place (a hard link's other name keeps its bytes and its mode)
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_and_a_hard_link_output_never_block_or_change_the_original() {
        use std::os::unix::fs::FileTypeExt as _;

        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();

        use ictl_fs::unixfs::PermissionsExt as _;
        let fifo = dir.path().join("out.fifo");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: `c` is a NUL-terminated path that outlives this call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo: {}", io::Error::last_os_error());
        let started = Instant::now();
        let err = open_private_output(&fifo).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(started.elapsed() < Duration::from_secs(2), "opening a FIFO must not block");
        let (_tx, rx) = watch::channel(false);
        let err = record_to_file(&dir.path().join("no-daemon.sock"), &fifo, None, rx).await.unwrap_err();
        assert!(format!("{err:#}").contains("out.fifo"), "{err:#}");
        assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(), "the FIFO is left as it was");

        // 2. A hard link: the original keeps its bytes and its mode; the recording gets its own 0600 file.
        let original = dir.path().join("original.txt");
        std::fs::write(&original, b"keep-me").unwrap();
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("rec.mp4");
        std::fs::hard_link(&original, &link).unwrap();
        drop(open_private_output(&link).unwrap());
        assert_eq!(std::fs::read(&original).unwrap(), b"keep-me", "the other name keeps its bytes");
        assert_eq!(std::fs::metadata(&original).unwrap().permissions().mode() & 0o777, 0o644, "and its mode");
        assert_eq!(std::fs::metadata(&link).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
