//! The encoder: an ffmpeg process per picture connection (on macOS first VideoToolbox inside this program, see
//! `vt.rs`), picked from what this machine has, hardware first.
//!
//! ffmpeg runs as a separate program, not linked in: the builds that Linux distributions and Windows package managers
//! ship have the hardware encoders, and x264 being GPL doesn't reach this MIT program. Without ffmpeg the page keeps
//! MJPEG (on macOS the native encoder needs no ffmpeg).
//!
//! Candidates in order ([`candidates`]): VideoToolbox in this program (macOS), NVENC (NVIDIA; Linux and Windows,
//! first with the JPEG decoded by the GPU too, then decoded by ffmpeg on the CPU), VAAPI on each render node
//! (Linux AMD, Intel; GPU JPEG decode first, then CPU), QSV (Intel; Linux and Windows), V4L2 M2M (Linux ARM boards),
//! VideoToolbox through ffmpeg (macOS, the fallback for the native one), x264 (software). The first one that encodes
//! a test frame is used; one that fails on the real frames is dropped for the next ([`Encoders::give_up`]).
//!
//! Held frames: ffmpeg keeps the newest frame until the next one arrives (one frame with VAAPI on an AMD 780M:
//! the `mpjpeg` input and the decoder wait for more). The phone's repeated frames are dropped before ffmpeg, so on a
//! screen that stopped changing the last change would wait, up to forever. During motion each incoming frame already
//! pushes the previous one out; only once no newer frame arrives within [`KICK_DELAY`] is the last frame written
//! `kicks` more times to flush it out (each copy encodes to about 100 bytes). Trade-off (see `docs/decisions.md` D21):
//! skipping immediate kicks eliminates `kicks` duplicate JPEG decodes and H.264 encodes per frame during motion, at
//! the cost of ~1 frame (29–40 ms at WDA's ~25–34 fps) of extra end-to-end motion latency because frame N waits for
//! frame N+1 rather than an immediate duplicate copy to push it out of ffmpeg's pipeline. `kicks` is measured when an
//! encoder is picked: frames written minus frames out once the output has settled ([`Encoders::calibrate`]).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ictl_protocol::env::get as env;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::flv::{self, Packet};
use super::mjpeg;
use super::process::{PipedFfmpeg, drain_stderr, format_errors};

/// Default quantizer: about x264's crf 19, which looks the same as the source in normal use (see the docs)
pub const DEFAULT_QP: u8 = 20;
/// A page in low-bandwidth mode: about half the bit rate of `DEFAULT_QP` (it doubles every 6 steps down); a higher
/// `IPHONE_CONTROL_VIEWER_QP` stays
pub const LOW_BANDWIDTH_QP: u8 = 26;
/// A keyframe every this many frames. Frames only flow while the screen changes, and a page that falls behind gets a
/// keyframe by restarting the encoder, so keyframes are rarely needed and cost about as much as 40 other frames
pub const GOP_FRAMES: u32 = 600;
/// Keyframe interval for shared HEVC -> H.264 transcoding so joining or lagging tabs recover on a keyframe quickly
/// without restarting ffmpeg for sibling tabs
pub const HEVC_GOP_FRAMES: u32 = 120;
/// Maximum long-edge pixels when downscaling HEVC -> H.264 (low-bandwidth mode or CPU x264)
const HEVC_DOWNSCALE_MAX: u32 = 1280;
/// Cache file name inside the shared data directory for probed encoder settings
const ENCODER_CACHE_FILE: &str = "video-encoder.json";
const ENCODER_CACHE_SCHEMA: u32 = 1;
/// More copies than this would mean the measurement went wrong; the copies cost little, so it is only a cap
const MAX_KICKS: usize = 4;
/// Idle grace before sending duplicate `kicks` copies of the last MJPEG frame. WDA streams at ~25–34 fps (29–40 ms
/// per frame), so waiting 50 ms skips all kick copies during continuous motion while flushing a newly still screen
/// promptly — trading ~1 frame (29–40 ms) of extra end-to-end motion latency to eliminate `kicks` duplicate JPEG
/// decodes and H.264 encodes per frame (`docs/decisions.md` D21).
const KICK_DELAY: Duration = Duration::from_millis(50);
/// Size of the test frame (any size the real frames could have; small enough to be quick)
const SAMPLE: (u32, u32) = (480, 1040);
/// How long picking one encoder may take, start-up of the GPU included
const CALIBRATE_FOR: Duration = Duration::from_secs(8);
/// Cooldown before newly created HEVC transcoding hubs retry the macOS ffmpeg `VideoToolbox` stand-in after repeated
/// failures forced fallback to `x264`, so a transient GPU/sleep hiccup does not pin future sessions to software x264
/// forever (already-degraded running hubs stay on `x264` until all their tabs close and a new hub is created).
pub(crate) const STAND_IN_COOLDOWN: Duration = Duration::from_secs(300);
/// Cooldown before newly created HEVC transcoding hubs retry GPU HEVC decoding after repeated short-lived crashes
/// forced fallback to CPU HEVC decoding, so machines whose GPU/driver cannot hardware-decode the phone's HEVC stream
/// do not repeat `TRIES` startup crashes on every new tab/hub.
pub(crate) const HW_DECODE_COOLDOWN: Duration = Duration::from_secs(300);
/// PCI vendor ID for AMD GPUs (Mesa VAAPI), where GPU-side `crop` metadata + `scale_vaapi` has been verified
/// bit-exact and zero-copy for full-resolution HEVC -> H.264 transcoding.
const AMD_PCI_VENDOR: &str = "0x1002";

/// What `IPHONE_CONTROL_VIEWER_CODEC` accepts besides `auto` and `mjpeg`
pub const IDS: [&str; 6] = ["nvenc", "vaapi", "qsv", "v4l2m2m", "videotoolbox", "x264"];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// NVIDIA; `hw_jpeg`: the JPEG is decoded by the GPU too
    Nvenc { hw_jpeg: bool },
    /// VAAPI on this render node (AMD, Intel)
    Vaapi { node: PathBuf, hw_jpeg: bool },
    /// Intel Quick Sync
    Qsv,
    /// The video encoder of ARM boards (Raspberry Pi 4 and the like)
    V4l2m2m,
    /// macOS, VideoToolbox called by this program (`vt.rs`): no ffmpeg needed
    Native,
    /// macOS, VideoToolbox through ffmpeg
    VideoToolbox,
    /// Software
    X264,
}

impl Kind {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Nvenc { .. } => "nvenc",
            Self::Vaapi { .. } => "vaapi",
            Self::Qsv => "qsv",
            Self::V4l2m2m => "v4l2m2m",
            Self::Native | Self::VideoToolbox => "videotoolbox",
            Self::X264 => "x264",
        }
    }

    /// Short name, shown on the page
    pub fn label(&self) -> &'static str {
        match self {
            Self::Nvenc { .. } => "NVENC",
            Self::Vaapi { .. } => "VAAPI",
            Self::Qsv => "QSV",
            Self::V4l2m2m => "V4L2",
            Self::Native | Self::VideoToolbox => "VideoToolbox",
            Self::X264 => "x264",
        }
    }

    /// The longer description for the terminal
    /// Runs in an ffmpeg process (everything but [`Kind::Native`])
    pub fn needs_ffmpeg(&self) -> bool {
        !matches!(self, Self::Native)
    }

    /// Whether this encoder's backend can also decode the phone's HEVC stream on the GPU before H.264 encoding
    pub fn supports_hw_hevc_decode(&self) -> bool {
        matches!(self, Self::Nvenc { .. } | Self::Vaapi { .. } | Self::Qsv | Self::VideoToolbox)
    }

    pub fn describe(&self) -> String {
        let jpeg = |hw: bool| {
            if hw {
                ictl_l10n::tr!("JPEG 也由显卡解码", "JPEG decoded by the GPU too")
            } else {
                ictl_l10n::tr!("JPEG 由 CPU 解码", "JPEG decoded on the CPU")
            }
        };
        match self {
            Self::Nvenc { hw_jpeg } => {
                ictl_l10n::trf!("NVENC 硬件编码({})", "NVENC hardware encoding ({})", jpeg(*hw_jpeg))
            }
            Self::Vaapi { node, hw_jpeg } => ictl_l10n::trf!(
                "VAAPI 硬件编码({},{})",
                "VAAPI hardware encoding ({}, {})",
                node.display(),
                jpeg(*hw_jpeg)
            ),
            Self::Qsv => ictl_l10n::tr!("Intel QSV 硬件编码", "Intel QSV hardware encoding").into(),
            Self::V4l2m2m => ictl_l10n::tr!("V4L2 M2M 硬件编码", "V4L2 M2M hardware encoding").into(),
            Self::Native => ictl_l10n::tr!(
                "VideoToolbox 硬件编码(本程序直接调用,JPEG 也由硬件解码)",
                "VideoToolbox hardware encoding (called directly, JPEG decoded by the hardware too)"
            )
            .into(),
            Self::VideoToolbox => {
                ictl_l10n::tr!("VideoToolbox 硬件编码(经 ffmpeg)", "VideoToolbox hardware encoding (through ffmpeg)")
                    .into()
            }
            Self::X264 => ictl_l10n::tr!("x264 软件编码(占 CPU)", "x264 software encoding (uses the CPU)").into(),
        }
    }
}

/// Candidate H.264 encoders probed on Windows, best first: NVIDIA NVENC (GPU JPEG decode first, then CPU JPEG
/// decode), Intel Quick Sync (`h264_qsv`), and software `x264` last.
fn windows_candidates() -> Vec<Kind> {
    vec![Kind::Nvenc { hw_jpeg: true }, Kind::Nvenc { hw_jpeg: false }, Kind::Qsv, Kind::X264]
}

/// The encoders worth trying on this machine, best first
pub fn candidates() -> Vec<Kind> {
    if cfg!(windows) {
        windows_candidates()
    } else {
        let mut v = Vec::new();
        if cfg!(target_os = "macos") {
            v.extend([Kind::Native, Kind::VideoToolbox]);
        }
        if cfg!(target_os = "linux") {
            if Path::new("/dev/nvidiactl").exists() {
                v.extend([Kind::Nvenc { hw_jpeg: true }, Kind::Nvenc { hw_jpeg: false }]);
            }
            let nodes = render_nodes();
            for n in &nodes {
                v.push(Kind::Vaapi { node: n.clone(), hw_jpeg: true });
                v.push(Kind::Vaapi { node: n.clone(), hw_jpeg: false });
            }
            if nodes.iter().any(|n| gpu_vendor(n).as_deref() == Some("0x8086")) {
                v.push(Kind::Qsv);
            }
            if cfg!(any(target_arch = "aarch64", target_arch = "arm"))
                && std::fs::read_dir("/dev")
                    .is_ok_and(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("video")))
            {
                v.push(Kind::V4l2m2m);
            }
        }
        v.push(Kind::X264);
        v
    }
}

fn render_nodes() -> Vec<PathBuf> {
    let Ok(d) = std::fs::read_dir("/dev/dri") else { return Vec::new() };
    let mut v: Vec<PathBuf> = d
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
        .collect();
    v.sort();
    v
}

/// PCI vendor of a render node's GPU (`0x8086` Intel, `0x1002` AMD, `0x10de` NVIDIA)
fn gpu_vendor(node: &Path) -> Option<String> {
    let name = node.file_name()?.to_string_lossy().into_owned();
    std::fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor")).ok().map(|s| s.trim().to_owned())
}

/// Bit rate for the encoders that only take one: 4 Mbit/s at qp 20, doubling every 6 steps down (as qp does)
fn bitrate(qp: u8) -> String {
    let kbps = 4000.0 * 2f64.powf((f64::from(DEFAULT_QP) - f64::from(qp)) / 6.0);
    format!("{}k", kbps.round() as u64)
}

/// Common ffmpeg global flags shared by both MJPEG-to-H.264 and HEVC-to-H.264 pipelines.
fn common_prefix_args() -> Vec<String> {
    strings(&["-hide_banner", "-loglevel", "error", "-nostats", "-probesize", "32", "-analyzeduration", "0"])
}

/// Shared H.264 encoder codec flags for `kind`, kept in one place so MJPEG and HEVC pipelines never drift.
fn encoder_codec_args(kind: &Kind, qp: u8, old: bool) -> Vec<String> {
    let qp_s = qp.to_string();
    match kind {
        Kind::Nvenc { .. } => strings(&[
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-tune",
            "ll",
            "-rc",
            "constqp",
            "-qp",
            &qp_s,
            "-delay",
            "0",
            "-zerolatency",
            "1",
        ]),
        Kind::Vaapi { .. } => {
            let mut codec = strings(&["-c:v", "h264_vaapi", "-rc_mode", "CQP", "-qp", &qp_s]);
            // the default keeps several frames in flight (about 200 ms on an AMD 780M); the option is from ffmpeg 5
            if !old {
                codec.extend(strings(&["-async_depth", "1"]));
            }
            codec
        }
        Kind::Qsv => strings(&["-c:v", "h264_qsv", "-global_quality", &qp_s, "-look_ahead", "0", "-async_depth", "1"]),
        Kind::V4l2m2m => strings(&["-c:v", "h264_v4l2m2m", "-b:v", &bitrate(qp)]),
        // `Native` never runs through ffmpeg; sharing VideoToolbox's flags keeps the match exhaustive
        Kind::Native | Kind::VideoToolbox => {
            strings(&["-c:v", "h264_videotoolbox", "-realtime", "1", "-b:v", &bitrate(qp)])
        }
        // crf one below the quantizer gives about the same size and quality as the hardware encoders at that qp
        Kind::X264 => strings(&[
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-crf",
            &qp.saturating_sub(1).to_string(),
        ]),
    }
}

/// Shared low-latency FLV muxer tail writing to `pipe:1`.
fn flv_output_args(gop: u32) -> Vec<String> {
    strings(&[
        "-bf",
        "0",
        "-g",
        &gop.to_string(),
        "-f",
        "flv",
        "-flvflags",
        "no_duration_filesize",
        "-flush_packets",
        "1",
        "pipe:1",
    ])
}

/// The full ffmpeg command line (without the program) for frames of `w`×`h`. `old`: ffmpeg before 5.1
pub fn args(kind: &Kind, w: u32, h: u32, qp: u8, old: bool) -> Vec<String> {
    // 4:2:0 needs even sizes (an odd one comes from a phone whose screen has one, or WDA scaling): stretched by at
    // most one pixel
    let (w, h) = (w + (w & 1), h + (h & 1));
    let sw_scale = format!("scale={w}:{h},format=nv12");
    let (input, filter): (Vec<String>, String) = match kind {
        Kind::Nvenc { hw_jpeg } => (
            if *hw_jpeg { strings(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]) } else { Vec::new() },
            if *hw_jpeg { format!("scale_cuda={w}:{h}:format=nv12") } else { sw_scale },
        ),
        Kind::Vaapi { node, hw_jpeg } => {
            let node = node.to_string_lossy().into_owned();
            if *hw_jpeg {
                (
                    strings(&["-hwaccel", "vaapi", "-hwaccel_device", &node, "-hwaccel_output_format", "vaapi"]),
                    format!("scale_vaapi=w={w}:h={h}:format=nv12"),
                )
            } else {
                (strings(&["-vaapi_device", &node]), format!("{sw_scale},hwupload"))
            }
        }
        Kind::Qsv | Kind::V4l2m2m | Kind::Native | Kind::VideoToolbox => (Vec::new(), sw_scale),
        Kind::X264 => (Vec::new(), format!("scale={w}:{h}")),
    };
    let mut a = common_prefix_args();
    a.extend(strings(&["-fflags", "nobuffer"]));
    a.extend(input);
    a.extend(strings(&[
        "-f",
        "mpjpeg",
        "-i",
        "pipe:0",
        if old { "-vsync" } else { "-fps_mode" },
        "passthrough",
        "-an",
    ]));
    a.extend(strings(&["-vf", &filter]));
    a.extend(encoder_codec_args(kind, qp, old));
    if matches!(kind, Kind::X264) {
        a.extend(strings(&["-pix_fmt", "yuv420p"]));
    }
    a.extend(flv_output_args(GOP_FRAMES));
    a
}

/// Builds the ffmpeg command line (without the program) that turns the phone's own HEVC video (Annex-B on stdin, the
/// framebuffer padded to multiples of 16, portrait or, on some iPads, landscape) into H.264 in FLV with `kind`, for a
/// page that can't decode HEVC while WDA's MJPEG isn't there ([`super::transcode`]). `points`: the screen in
/// points, portrait; the padding is cut off by it (1328×2896 → 1290×2796 for 430×932 at ×3). Supports explicit GPU HEVC
/// decoding (`hw_decode`) and optional resolution downscaling (`downscale`: max long edge 1280 px, even dimensions) for
/// low-bandwidth or software x264 transcoding; on verified AMD Mesa VAAPI (`0x1002`) with modern ffmpeg (`!old`),
/// full-resolution GPU decode stays zero-copy on VAAPI surfaces (`-hwaccel_output_format vaapi` with `crop` metadata +
/// `scale_vaapi`), whereas non-AMD GPUs, downscaling, and older ffmpeg keep the CPU filter + `hwupload` path. Frame
/// rate is passed through without `fps=30`, because `vf_fps` buffers at least one frame waiting for the next timestamp
/// and upsamples raw HEVC input lacking VUI timing from ffmpeg's default 25 fps to 30 fps. `None` for the native
/// encoder, which takes JPEG only.
pub fn hevc_args_with(
    kind: &Kind,
    points: Option<(f64, f64)>,
    qp: u8,
    old: bool,
    hw_decode: bool,
    downscale: bool,
) -> Option<Vec<String>> {
    let vaapi_vendor = match kind {
        Kind::Vaapi { node, .. } if hw_decode && !downscale && !old => gpu_vendor(node),
        _ => None,
    };
    hevc_args_for_vendor(kind, points, qp, old, hw_decode, downscale, vaapi_vendor.as_deref())
}

fn hevc_args_for_vendor(
    kind: &Kind,
    points: Option<(f64, f64)>,
    qp: u8,
    old: bool,
    hw_decode: bool,
    downscale: bool,
    vaapi_vendor: Option<&str>,
) -> Option<Vec<String>> {
    // the padding off, to even sizes (4:2:0); the scale is the padded width over the width in points, rounded
    let crop_dims = points.filter(|(w, h)| *w > 1.0 && *h > 1.0).map(|(w, h)| {
        let (pw, ph) = (w.min(h).round(), w.max(h).round());
        // an iPad may scan out a landscape framebuffer: the sides swap with it
        let cw = format!("2*floor(min(iw,if(gt(iw,ih),{ph},{pw})*round(min(iw,ih)/{pw}))/2)");
        let ch = format!("2*floor(min(ih,if(gt(iw,ih),{pw},{ph})*round(min(iw,ih)/{pw}))/2)");
        (cw, ch)
    });
    let crop = crop_dims.as_ref().map(|(cw, ch)| format!("crop=w='{cw}':h='{ch}':x=0:y=0,")).unwrap_or_default();
    let scale = if downscale {
        format!(
            "scale=w='if(gt(max(iw,ih),{m}),max(2,2*round(iw*{m}/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),{m}),max(2,2*round(ih*{m}/max(iw,ih)/2)),ih)',",
            m = HEVC_DOWNSCALE_MAX
        )
    } else {
        String::new()
    };
    let pre = format!("{crop}{scale}");
    let (input, filter): (Vec<String>, String) = match kind {
        Kind::Native => return None,
        Kind::Nvenc { .. } => {
            (if hw_decode { strings(&["-hwaccel", "cuda"]) } else { Vec::new() }, format!("{pre}format=nv12"))
        }
        Kind::Vaapi { node, .. } => {
            let node_s = node.to_string_lossy().into_owned();
            // AMD Mesa VAAPI zero-copy full-resolution path: `crop` writes hardware crop metadata without changing
            // surface link dimensions, so `scale_vaapi` takes the same target expressions to materialize the cropped
            // NV12 surface in VRAM without a PCIe download/upload round-trip.
            if hw_decode && !downscale && !old && vaapi_vendor.is_some_and(|v| v.eq_ignore_ascii_case(AMD_PCI_VENDOR)) {
                let input = vec![
                    "-init_hw_device".into(),
                    format!("vaapi=va:{node_s}"),
                    "-filter_hw_device".into(),
                    "va".into(),
                    "-hwaccel".into(),
                    "vaapi".into(),
                    "-hwaccel_device".into(),
                    "va".into(),
                    "-hwaccel_output_format".into(),
                    "vaapi".into(),
                ];
                let filter = match &crop_dims {
                    Some((cw, ch)) => {
                        format!("crop=w='{cw}':h='{ch}':x=0:y=0,scale_vaapi=w='{cw}':h='{ch}':format=nv12")
                    }
                    None => "scale_vaapi=format=nv12".to_owned(),
                };
                (input, filter)
            } else {
                let input = if hw_decode {
                    vec![
                        "-init_hw_device".into(),
                        format!("vaapi=va:{node_s}"),
                        "-filter_hw_device".into(),
                        "va".into(),
                        "-hwaccel".into(),
                        "vaapi".into(),
                        "-hwaccel_device".into(),
                        "va".into(),
                    ]
                } else {
                    strings(&["-vaapi_device", &node_s])
                };
                (input, format!("{pre}format=nv12,hwupload"))
            }
        }
        Kind::Qsv => (if hw_decode { strings(&["-hwaccel", "qsv"]) } else { Vec::new() }, format!("{pre}format=nv12")),
        Kind::V4l2m2m => (Vec::new(), format!("{pre}format=nv12")),
        Kind::VideoToolbox => {
            (if hw_decode { strings(&["-hwaccel", "videotoolbox"]) } else { Vec::new() }, format!("{pre}format=nv12"))
        }
        Kind::X264 => (Vec::new(), format!("{pre}format=yuv420p")),
    };
    let mut a = common_prefix_args();
    // no `-fflags nobuffer` (as the JPEG input has): with it the HEVC input loses its start, and every frame
    // after it misses its references
    a.extend(strings(&["-flags", "low_delay"]));
    a.extend(input);
    a.extend(strings(&["-f", "hevc", "-i", "pipe:0", if old { "-vsync" } else { "-fps_mode" }, "passthrough", "-an"]));
    a.extend(strings(&["-vf", filter.trim_end_matches(',')]));
    a.extend(encoder_codec_args(kind, qp, old));
    a.extend(flv_output_args(HEVC_GOP_FRAMES));
    Some(a)
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// `IPHONE_CONTROL_VIEWER_QP`: 1 (best, largest) to 51 (worst, smallest); anything else is the default
pub fn qp_from(v: Option<&str>) -> u8 {
    v.and_then(|v| v.parse::<u8>().ok()).filter(|q| (1..=51).contains(q)).unwrap_or(DEFAULT_QP)
}

/// Whether `ffmpeg -version`'s first line names a version before 5.1 (no `-fps_mode`). Builds from git
/// (`N-…`) and anything that doesn't parse count as new
pub fn is_old(version_line: &str) -> bool {
    let Some(v) = version_line.split_whitespace().nth(2) else { return false };
    let v = v.trim_start_matches('n');
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    let (Some(Ok(major)), minor) = (parts.next().map(str::parse::<u32>), parts.next()) else { return false };
    let minor = minor.and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    (major, minor) < (5, 1)
}

/// The one in use and how many copies follow each frame
#[derive(Debug, Clone, Copy)]
struct Current {
    index: usize,
    kicks: usize,
    /// The native encoder runs in software (a VM without the media engine)
    software: bool,
}

/// Fingerprint of host GPU/driver + ffmpeg version + viewer codec/QP settings used to validate `video-encoder.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CacheKey {
    schema: u32,
    codec_env: String,
    qp: u8,
    ffmpeg_path: Option<String>,
    ffmpeg_version: Option<String>,
    devices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CachedEncoder {
    key: CacheKey,
    kind: Kind,
    kicks: usize,
    software: bool,
}

/// Deduplicated candidate IDs included in Windows's `video-encoder.json` fingerprint so machines upgrading from
/// older versions (which only cached `["windows:<arch>"]` with `Kind::X264`) automatically invalidate the stale
/// cache entry and re-probe NVENC/QSV.
fn candidate_fingerprint(list: &[Kind]) -> String {
    let mut ids = Vec::new();
    for k in list {
        let id = k.id();
        if ids.last() != Some(&id) {
            ids.push(id);
        }
    }
    format!("candidates:{}", ids.join(","))
}

fn non_linux_cache_devices(os: &str, arch: &str) -> Vec<String> {
    let mut devs = vec![format!("{os}:{arch}")];
    if os == "windows" {
        devs.push(candidate_fingerprint(&windows_candidates()));
    }
    devs
}

fn cache_devices() -> Vec<String> {
    if cfg!(target_os = "linux") {
        let mut devs = Vec::new();
        if let Ok(rel) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            let rel = rel.trim();
            if !rel.is_empty() {
                devs.push(format!("kernel:{rel}"));
            }
        }
        if Path::new("/dev/nvidiactl").exists() {
            devs.push("nvidia".into());
        }
        for node in render_nodes() {
            let name = node.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let vendor = gpu_vendor(&node).unwrap_or_default();
            let device = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/device"))
                .ok()
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            devs.push(format!("dri:{name}:{vendor}:{device}"));
        }
        devs
    } else {
        non_linux_cache_devices(std::env::consts::OS, std::env::consts::ARCH)
    }
}

fn load_encoder_cache(path: &Path, expected: &CacheKey) -> Option<CachedEncoder> {
    let raw = std::fs::read(path).ok()?;
    let cached: CachedEncoder = serde_json::from_slice(&raw).ok()?;
    (cached.key == *expected && cached.kicks <= MAX_KICKS).then_some(cached)
}

fn save_encoder_cache(path: &Path, entry: &CachedEncoder) {
    if let Ok(bytes) = serde_json::to_vec(entry)
        && let Err(e) = ictl_fs::write_atomic_path(path, &bytes, 0o600)
    {
        tracing::debug!("saving video encoder cache {} failed: {e}", path.display());
    }
}

/// The encoders of this machine and the one in use, shared by every picture connection
pub struct Encoders {
    /// `None`: only the native encoder (macOS without ffmpeg)
    ffmpeg: Option<PathBuf>,
    qp: u8,
    old: bool,
    list: Vec<Kind>,
    /// A test frame (generated lazily on first calibration so cached startups spawn zero extra ffmpeg processes)
    sample: tokio::sync::OnceCell<Arc<Vec<u8>>>,
    /// Optional disk cache (`<shared>/video-encoder.json`) and its fingerprint key, invalidated/updated on `give_up`
    cache: Option<(PathBuf, CacheKey)>,
    current: Mutex<Option<Current>>,
    /// Timestamp when the macOS ffmpeg `VideoToolbox` stand-in for HEVC transcoding last failed; shared across
    /// connections so new tabs use `x264` until [`STAND_IN_COOLDOWN`] elapses without disturbing `Kind::Native`
    /// for WDA MJPEG encoding.
    stand_in_failed_at: Mutex<Option<Instant>>,
    /// Encoder index (`None` for the macOS `VideoToolbox` stand-in) and timestamp when GPU HEVC decoding last failed
    /// repeatedly; shared across hubs so new tabs/hubs skip GPU HEVC decode for [`HW_DECODE_COOLDOWN`] instead of
    /// repeating `TRIES` startup crashes on every connection.
    hw_decode_failed_at: Mutex<Option<(Option<usize>, Instant)>>,
    /// Only one picks at a time (picking starts processes and takes a second or two)
    picking: tokio::sync::Mutex<()>,
}

/// How to turn the phone's HEVC into H.264 ([`Encoders::hevc_command_for`])
pub struct HevcCommand {
    pub ffmpeg: PathBuf,
    pub args: Vec<String>,
    pub label: &'static str,
    /// The encoder in use, when it is the one ffmpeg runs here (its index, for [`Encoders::give_up`])
    pub encoder: Option<usize>,
    /// True when ffmpeg `VideoToolbox` is standing in for [`Kind::Native`] on HEVC input
    /// (failures degrade via [`Encoders::give_up_stand_in`] instead of giving up `Kind::Native`).
    pub stand_in: bool,
    /// What it was made for, to make the next encoder's ([`Encoders::hevc_command_for`]): the screen in points, the
    /// quantizer, low-bandwidth flag, and whether GPU HEVC decode is currently enabled
    pub points: Option<(f64, f64)>,
    pub qp: u8,
    pub low: bool,
    pub hw_decode: bool,
}

impl Encoders {
    /// Finds and checks an encoder without reading or writing a disk cache.
    pub async fn detect() -> Result<Arc<Self>, String> {
        Self::detect_cached(None).await
    }

    /// Finds and checks an encoder, reusing `<cache_dir>/video-encoder.json` when the host GPU/driver, ffmpeg version,
    /// and codec/QP settings match. `Err`: why the page keeps MJPEG (no ffmpeg, none works, or turned off).
    pub async fn detect_cached(cache_dir: Option<&Path>) -> Result<Arc<Self>, String> {
        let want = env(ictl_protocol::env::VIEWER_CODEC).map(|v| v.to_ascii_lowercase());
        let codec_env = want.as_deref().unwrap_or("auto").to_owned();
        let want = want.as_deref().filter(|v| *v != "auto");
        if want == Some("mjpeg") {
            return Err(ictl_l10n::tr!("IPHONE_CONTROL_VIEWER_CODEC=mjpeg", "IPHONE_CONTROL_VIEWER_CODEC=mjpeg").into());
        }
        // only the phone's own video (`super::device`), MJPEG where it can't be used
        if want == Some("device") {
            return Err(
                ictl_l10n::tr!("IPHONE_CONTROL_VIEWER_CODEC=device", "IPHONE_CONTROL_VIEWER_CODEC=device").into()
            );
        }
        let mut list = candidates();
        if let Some(w) = want {
            if !IDS.contains(&w) {
                return Err(ictl_l10n::trf!(
                    "IPHONE_CONTROL_VIEWER_CODEC={w} 不认识,可以是 auto、device、mjpeg、{}",
                    "IPHONE_CONTROL_VIEWER_CODEC={w} isn't known; it can be auto, device, mjpeg, {}",
                    IDS.join("、")
                ));
            }
            list.retain(|k| k.id() == w);
            if list.is_empty() {
                return Err(ictl_l10n::trf!(
                    "IPHONE_CONTROL_VIEWER_CODEC={w},但这台机器上没有它",
                    "IPHONE_CONTROL_VIEWER_CODEC={w}, but this machine doesn't have it"
                ));
            }
        }
        let mut found = None;
        for p in ictl_protocol::ffmpeg_paths() {
            if let Some(v) = version_line(&p).await {
                found = Some((p, v));
                break;
            }
        }
        let (ffmpeg, ffmpeg_version, old) = match found {
            Some((p, v)) => {
                let old = is_old(&v);
                (Some(p), Some(v), old)
            }
            None => {
                list.retain(|k| !k.needs_ffmpeg());
                (None, None, false)
            }
        };
        if list.is_empty() {
            return Err(ictl_l10n::tr!(
                "没找到 ffmpeg;装上它画面改用 H.264,流量约为现在的 1/15",
                "ffmpeg not found; with it installed the picture uses H.264 at about 1/15 of the traffic"
            )
            .to_owned());
        }
        let qp = qp_from(env(ictl_protocol::env::VIEWER_QP).as_deref());
        let cache = cache_dir.map(|dir| {
            let key = CacheKey {
                schema: ENCODER_CACHE_SCHEMA,
                codec_env,
                qp,
                ffmpeg_path: ffmpeg.as_ref().map(|p| p.to_string_lossy().into_owned()),
                ffmpeg_version,
                devices: cache_devices(),
            };
            (dir.join(ENCODER_CACHE_FILE), key)
        });
        Self::init_with_cache(ffmpeg, qp, old, list, cache).await
    }

    /// Initializes `Encoders` from an optional disk cache, probing `list` from index 0 on cache miss or mismatch.
    async fn init_with_cache(
        ffmpeg: Option<PathBuf>,
        qp: u8,
        old: bool,
        list: Vec<Kind>,
        cache: Option<(PathBuf, CacheKey)>,
    ) -> Result<Arc<Self>, String> {
        let cached_current = cache.as_ref().and_then(|(path, key)| {
            let entry = load_encoder_cache(path, key)?;
            let index = list.iter().position(|k| k == &entry.kind)?;
            tracing::debug!(
                "picture encoder cache hit: {} ({} copies after each frame)",
                list[index].id(),
                entry.kicks
            );
            Some(Current { index, kicks: entry.kicks, software: entry.software })
        });
        let e = Arc::new(Self {
            ffmpeg,
            qp,
            old,
            list,
            sample: tokio::sync::OnceCell::new(),
            cache,
            current: Mutex::new(cached_current),
            stand_in_failed_at: Mutex::new(None),
            hw_decode_failed_at: Mutex::new(None),
            picking: tokio::sync::Mutex::new(()),
        });
        if cached_current.is_none() {
            e.pick_from(0).await?;
        }
        Ok(e)
    }

    /// Only the native encoder, as on a Mac without ffmpeg: it encodes WDA's JPEG, but can't transcode HEVC
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn native_only() -> Arc<Self> {
        Arc::new(Self {
            ffmpeg: None,
            qp: 20,
            old: false,
            list: vec![Kind::Native],
            sample: tokio::sync::OnceCell::new(),
            cache: None,
            current: Mutex::new(Some(Current { index: 0, kicks: 0, software: false })),
            stand_in_failed_at: Mutex::new(None),
            hw_decode_failed_at: Mutex::new(None),
            picking: tokio::sync::Mutex::new(()),
        })
    }

    /// Test-only encoder with a placeholder ffmpeg path so hub/command unit tests run without `ffmpeg` on PATH.
    #[cfg(test)]
    pub(crate) fn dummy_x264_for_test() -> Arc<Self> {
        Arc::new(Self {
            ffmpeg: Some(PathBuf::from("ffmpeg")),
            qp: 20,
            old: false,
            list: vec![Kind::X264],
            sample: tokio::sync::OnceCell::new(),
            cache: None,
            current: Mutex::new(Some(Current { index: 0, kicks: 0, software: true })),
            stand_in_failed_at: Mutex::new(None),
            hw_decode_failed_at: Mutex::new(None),
            picking: tokio::sync::Mutex::new(()),
        })
    }

    /// Test-only macOS-style encoder list (`Native`, `VideoToolbox`, optional `X264`) with a placeholder ffmpeg path
    /// and selectable active `current_index` so HEVC stand-in degradation, concurrent hub fallback, cooldown recovery,
    /// and MJPEG-driven encoder shifts are verified deterministically on all platforms.
    #[cfg(test)]
    pub(crate) fn dummy_macos_for_test(allow_x264: bool, current_index: usize) -> Arc<Self> {
        let mut list = vec![Kind::Native, Kind::VideoToolbox];
        if allow_x264 {
            list.push(Kind::X264);
        }
        assert!(current_index < list.len());
        let software = matches!(list[current_index], Kind::X264);
        Arc::new(Self {
            ffmpeg: Some(PathBuf::from("ffmpeg")),
            qp: 20,
            old: false,
            list,
            sample: tokio::sync::OnceCell::new(),
            cache: None,
            current: Mutex::new(Some(Current { index: current_index, kicks: 0, software })),
            stand_in_failed_at: Mutex::new(None),
            hw_decode_failed_at: Mutex::new(None),
            picking: tokio::sync::Mutex::new(()),
        })
    }

    /// Test-only Linux-style encoder list (`Vaapi`, `Qsv`, `X264`) with a caller-supplied `ffmpeg` path and render
    /// node so GPU HEVC decode cooldown, encoder scoping, and real-process fallback restarts are verified
    /// deterministically without probing host hardware.
    #[cfg(test)]
    pub(crate) fn dummy_vaapi_for_test(ffmpeg: PathBuf, node: PathBuf, current_index: usize) -> Arc<Self> {
        let list = vec![Kind::Vaapi { node, hw_jpeg: true }, Kind::Qsv, Kind::X264];
        assert!(current_index < list.len());
        let software = matches!(list[current_index], Kind::X264);
        Arc::new(Self {
            ffmpeg: Some(ffmpeg),
            qp: 20,
            old: false,
            list,
            sample: tokio::sync::OnceCell::new(),
            cache: None,
            current: Mutex::new(Some(Current { index: current_index, kicks: 0, software })),
            stand_in_failed_at: Mutex::new(None),
            hw_decode_failed_at: Mutex::new(None),
            picking: tokio::sync::Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_current_for_test(&self, index: usize) {
        assert!(index < self.list.len());
        let software = matches!(self.list[index], Kind::X264);
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = Some(Current { index, kicks: 0, software });
    }

    async fn sample_frame(&self) -> Result<Arc<Vec<u8>>, String> {
        self.sample
            .get_or_try_init(|| async {
                let bytes = match &self.ffmpeg {
                    Some(f) => sample_jpeg(f).await?,
                    None => native_sample().await?,
                };
                Ok(Arc::new(bytes))
            })
            .await
            .cloned()
    }

    fn current(&self) -> Option<Current> {
        *self.current.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The encoder in use (for the page), `None` once none is left
    pub fn label(&self) -> Option<&'static str> {
        self.current().map(|c| self.list[c.index].label())
    }

    /// The encoder in use and its settings (for the terminal)
    pub fn describe(&self) -> String {
        match self.current() {
            Some(c) if c.software => ictl_l10n::trf!(
                "{},qp {}(这台机器上是软件编码)",
                "{}, qp {} (encoding in software on this machine)",
                self.list[c.index].describe(),
                self.qp
            ),
            Some(c) => ictl_l10n::trf!("{},qp {}", "{}, qp {}", self.list[c.index].describe(), self.qp),
            None => ictl_l10n::tr!("没有可用的编码器", "no working encoder").into(),
        }
    }

    /// Starts an encoder session for frames of `w`×`h`
    /// A session at quantizer `qp` ([`Self::qp`], or more for a page in low-bandwidth mode)
    pub fn start(&self, w: u32, h: u32, qp: u8) -> Result<Session, String> {
        let c = self.current().ok_or_else(|| ictl_l10n::tr!("没有可用的编码器", "no working encoder").to_owned())?;
        self.session(&self.list[c.index], (w, h), qp, c.kicks, c.index, None)
    }

    /// ffmpeg and its command line for transcoding the phone's own HEVC video with the encoder in use
    /// (`hevc_args_with`), with explicit `low` bandwidth mode (enables resolution downscale) and `hw_decode` preference
    /// (automatically cleared for backends without GPU HEVC decode); the native encoder (JPEG only) is replaced by
    /// VideoToolbox through ffmpeg, or `x264` while the VideoToolbox stand-in is in cooldown after failures.
    /// `Err` without ffmpeg or a working encoder.
    pub fn hevc_command_for(
        &self,
        points: Option<(f64, f64)>,
        qp: u8,
        low: bool,
        hw_decode: bool,
    ) -> Result<HevcCommand, String> {
        self.hevc_command_for_at(points, qp, low, hw_decode, Instant::now())
    }

    fn stand_in_degraded_at(&self, now: Instant) -> bool {
        let mut slot = self.stand_in_failed_at.lock().unwrap_or_else(|p| p.into_inner());
        let Some(failed_at) = *slot else { return false };
        if now.saturating_duration_since(failed_at) >= STAND_IN_COOLDOWN {
            *slot = None;
            return false;
        }
        true
    }

    fn hw_decode_degraded_at(&self, encoder: Option<usize>, now: Instant) -> bool {
        let mut slot = self.hw_decode_failed_at.lock().unwrap_or_else(|p| p.into_inner());
        let Some((failed_encoder, failed_at)) = *slot else { return false };
        if now.saturating_duration_since(failed_at) >= HW_DECODE_COOLDOWN {
            *slot = None;
            return false;
        }
        failed_encoder == encoder
    }

    /// Whether the active encoder is currently [`Kind::Native`] (where HEVC uses ffmpeg `VideoToolbox` as a stand-in).
    pub(crate) fn is_native_current(&self) -> bool {
        self.current().is_some_and(|c| matches!(self.list[c.index], Kind::Native))
    }

    /// Records that GPU HEVC decoding failed repeatedly on `encoder` (`None` for the macOS ffmpeg `VideoToolbox`
    /// stand-in, `Some(index)` for an indexed encoder), so newly created HEVC hubs skip GPU HEVC decode for
    /// [`HW_DECODE_COOLDOWN`] instead of repeating `TRIES` startup crashes on every connection. Concurrent hubs
    /// failing within cooldown do not extend the cooldown window or log duplicate warnings, and stale failures for an
    /// encoder that is no longer active are ignored.
    pub(crate) fn give_up_hw_decode(&self, encoder: Option<usize>) {
        self.give_up_hw_decode_at(encoder, Instant::now());
    }

    fn give_up_hw_decode_at(&self, encoder: Option<usize>, now: Instant) {
        let current_encoder = match self.current() {
            Some(c) if matches!(self.list[c.index], Kind::Native) => None,
            Some(c) => Some(c.index),
            None => return,
        };
        if encoder != current_encoder {
            return;
        }
        let kind = match encoder {
            Some(i) => &self.list[i],
            None => &Kind::VideoToolbox,
        };
        if !kind.supports_hw_hevc_decode() {
            return;
        }
        let mut slot = self.hw_decode_failed_at.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some_and(|(enc, at)| enc == encoder && now.saturating_duration_since(at) < HW_DECODE_COOLDOWN) {
            return;
        }
        *slot = Some((encoder, now));
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "HEVC 转码的 {} 硬件解码失败，暂时改用 CPU 解码",
                "HEVC GPU decoding via {} failed; temporarily falling back to CPU decoding",
                kind.label()
            )
        );
    }

    /// Records that the macOS ffmpeg `VideoToolbox` stand-in failed on HEVC input, degrading newly created HEVC hubs
    /// (and any concurrent stand-in hub that also fails) to `x264` for [`STAND_IN_COOLDOWN`] without disturbing
    /// `Kind::Native` for WDA MJPEG encoding. Returns `true` when `x264` fallback is active (including when another
    /// hub already triggered degradation within the cooldown window, without re-warning or refreshing the timestamp).
    pub(crate) fn give_up_stand_in(&self) -> bool {
        self.give_up_stand_in_at(Instant::now())
    }

    fn give_up_stand_in_at(&self, now: Instant) -> bool {
        let Some(c) = self.current() else { return false };
        if !matches!(self.list[c.index], Kind::Native) || !self.list.contains(&Kind::X264) {
            return false;
        }
        let mut slot = self.stand_in_failed_at.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some_and(|at| now.saturating_duration_since(at) < STAND_IN_COOLDOWN) {
            // Another hub/connection already degraded the stand-in within cooldown: report success so this caller
            // moves to x264 too, without spamming warnings or extending the cooldown window.
            return true;
        }
        *slot = Some(now);
        tracing::warn!(
            "{}",
            ictl_l10n::log_tr!(
                "HEVC 转码的 ffmpeg VideoToolbox 编码失败，暂时降级到 x264 软件编码",
                "HEVC transcoding via ffmpeg VideoToolbox failed; temporarily falling back to x264 software encoding"
            )
        );
        true
    }

    fn hevc_command_for_at(
        &self,
        points: Option<(f64, f64)>,
        qp: u8,
        low: bool,
        hw_decode: bool,
        now: Instant,
    ) -> Result<HevcCommand, String> {
        let c = self.current().ok_or_else(|| ictl_l10n::tr!("没有可用的编码器", "no working encoder").to_owned())?;
        let ffmpeg = self.ffmpeg.clone().ok_or_else(|| {
            ictl_l10n::tr!("没有 ffmpeg,转不了手机的 HEVC 画面", "no ffmpeg to transcode the phone's HEVC picture")
                .to_owned()
        })?;
        let (kind, stand_in, encoder) = match &self.list[c.index] {
            Kind::Native if self.stand_in_degraded_at(now) && self.list.contains(&Kind::X264) => {
                (&Kind::X264, false, None)
            }
            Kind::Native => (&Kind::VideoToolbox, true, None),
            k => (k, false, Some(c.index)),
        };
        let hw_decode = hw_decode && kind.supports_hw_hevc_decode() && !self.hw_decode_degraded_at(encoder, now);
        let downscale = low || matches!(kind, Kind::X264);
        let args =
            hevc_args_with(kind, points, qp, self.old, hw_decode, downscale).ok_or("no encoder for HEVC input")?;
        // the encoder in use, unless ffmpeg stands in for `Kind::Native` (which takes JPEG only): stand-in failures
        // degrade HEVC transcoding via [`Self::give_up_stand_in`] without disabling `Kind::Native` for WDA MJPEG
        Ok(HevcCommand { ffmpeg, args, label: kind.label(), encoder, stand_in, points, qp, low, hw_decode })
    }

    /// The quantizer set for the picture (`IPHONE_CONTROL_VIEWER_QP`)
    pub fn qp(&self) -> u8 {
        self.qp
    }

    /// A session of `kind` for frames of `(w, h)`; `info`: told how the native encoder was set up
    fn session(
        &self,
        kind: &Kind,
        (w, h): (u32, u32),
        qp: u8,
        kicks: usize,
        index: usize,
        info: Option<tokio::sync::oneshot::Sender<NativeInfo>>,
    ) -> Result<Session, String> {
        let inner = match kind {
            #[cfg(target_os = "macos")]
            Kind::Native => Inner::Native(super::vt::Session::start(w, h, qp, kicks, info)),
            #[cfg(not(target_os = "macos"))]
            Kind::Native => {
                let _ = info;
                return Err("VideoToolbox is only on macOS".into());
            }
            k => {
                let ffmpeg = self.ffmpeg.as_deref().ok_or_else(|| "no ffmpeg".to_owned())?;
                Inner::Process(Box::new(Process::spawn(ffmpeg, &args(k, w, h, qp, self.old), kicks)?))
            }
        };
        Ok(Session { size: (w, h), index, inner })
    }

    /// The encoder at `index` failed on real frames: use the next one that works. False when none is left
    pub async fn give_up(&self, index: usize) -> bool {
        let _one = self.picking.lock().await;
        match self.current() {
            // another connection moved on already
            Some(c) if c.index != index => return true,
            None => return false,
            Some(_) => {}
        }
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "画面编码器 {} 处理真实画面失败,换下一个",
                "Picture encoder {} failed on the real frames, trying the next one",
                self.list[index].describe()
            )
        );
        self.pick_inner(index + 1).await.is_ok()
    }

    async fn pick_from(&self, start: usize) -> Result<(), String> {
        let _one = self.picking.lock().await;
        self.pick_inner(start).await
    }

    async fn pick_inner(&self, start: usize) -> Result<(), String> {
        let mut last = String::new();
        for i in start..self.list.len() {
            match self.calibrate(&self.list[i]).await {
                Ok((kicks, software)) => {
                    tracing::debug!("picture encoder {}: {} copies after each frame", self.list[i].id(), kicks);
                    *self.current.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(Current { index: i, kicks, software });
                    *self.hw_decode_failed_at.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    if let Some((path, key)) = &self.cache {
                        let entry = CachedEncoder { key: key.clone(), kind: self.list[i].clone(), kicks, software };
                        save_encoder_cache(path, &entry);
                    }
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!("picture encoder {} doesn't work: {e}", self.list[i].id());
                    last = format!("{}: {e}", self.list[i].label());
                }
            }
        }
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.hw_decode_failed_at.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some((path, _)) = &self.cache {
            let _ = std::fs::remove_file(path);
        }
        Err(ictl_l10n::trf!("没有能用的 H.264 编码器({last})", "No working H.264 encoder ({last})"))
    }

    /// Checks that `kind` encodes, and measures how many frames it holds back (see the module docs): the test
    /// frame is written until a frame comes out, then, once nothing more comes, written minus out is what stays held.
    /// Also whether the native encoder runs in software
    async fn calibrate(&self, kind: &Kind) -> Result<(usize, bool), String> {
        let sample = self.sample_frame().await?;
        let (w, h) = SAMPLE;
        let (info_tx, info) = tokio::sync::oneshot::channel();
        let mut s = self.session(kind, (w, h), self.qp, 0, 0, Some(info_tx))?;
        let deadline = Instant::now() + CALIBRATE_FOR;
        let mut out = 0;
        while out == 0 {
            if Instant::now() > deadline {
                return Err(ictl_l10n::tr!("测试帧编码超时", "timed out encoding a test frame").into());
            }
            s.push(sample.clone());
            // the writer sends it before the next round (it is small), so every push is one frame written
            out += s.frames_within(Duration::from_millis(300)).await?;
        }
        out += s.frames_within(Duration::from_millis(500)).await?;
        let written = s.written();
        let software = matches!(info.await, Ok(i) if in_software(&i));
        Ok((written.saturating_sub(out).min(MAX_KICKS), software))
    }
}

#[cfg(target_os = "macos")]
type NativeInfo = super::vt::Info;
/// No native encoder here, so never a report from one
#[cfg(not(target_os = "macos"))]
enum NativeInfo {}

/// The native encoder runs in software (no media engine, e.g. in a VM)
#[cfg(target_os = "macos")]
fn in_software(i: &NativeInfo) -> bool {
    !i.hardware
}
#[cfg(not(target_os = "macos"))]
fn in_software(i: &NativeInfo) -> bool {
    match *i {}
}

/// The test frame without ffmpeg: from VideoToolbox's JPEG encoder (macOS)
async fn native_sample() -> Result<Vec<u8>, String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(|| super::vt::sample_jpeg(SAMPLE.0, SAMPLE.1, 0))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| ictl_l10n::trf!("生成测试帧失败:{e}", "Making a test frame failed: {e}"))
    }
    #[cfg(not(target_os = "macos"))]
    Err("no ffmpeg".into())
}

/// `ffmpeg -version`'s first line; `None` when it doesn't run
async fn version_line(ffmpeg: &Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(ffmpeg).arg("-version").stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().to_owned())
}

/// A 4:2:0 JPEG like the phone's, drawn by ffmpeg's test source
async fn sample_jpeg(ffmpeg: &Path) -> Result<Vec<u8>, String> {
    let size = format!("testsrc2=s={}x{}", SAMPLE.0, SAMPLE.1);
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &size, "-frames:v", "1"])
            .args(["-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v", "5", "-f", "mjpeg", "pipe:1"])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| ictl_l10n::tr!("ffmpeg 生成测试帧超时", "ffmpeg timed out making a test frame").to_owned())?
    .map_err(|e| e.to_string())?;
    if !out.status.success() || mjpeg::jpeg_size(&out.stdout).is_none() {
        return Err(ictl_l10n::trf!(
            "ffmpeg 生成测试帧失败:{}",
            "ffmpeg failed to make a test frame: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// One encoder session for frames of one size: an ffmpeg process, or the native encoder's thread
pub struct Session {
    /// The frames' size (the JPEG's, before rounding to even)
    pub size: (u32, u32),
    /// Which encoder ([`Encoders::give_up`])
    pub index: usize,
    inner: Inner,
}

enum Inner {
    Process(Box<Process>),
    #[cfg(target_os = "macos")]
    Native(super::vt::Session),
}

impl Session {
    /// Encode this frame next (replaces one not yet written)
    pub fn push(&self, jpeg: Arc<Vec<u8>>) {
        match &self.inner {
            Inner::Process(p) => p.push(jpeg),
            #[cfg(target_os = "macos")]
            Inner::Native(n) => n.push(jpeg),
        }
    }

    /// Encode this frame next and flush any encoder hold copies (`kicks`) immediately without waiting [`KICK_DELAY`].
    /// Used when catching up after flow-control throttling so a slow link does not sit idle for `KICK_DELAY` or let
    /// another frame arrive before `Flow::sent` accounts for this one.
    pub fn push_flush(&self, jpeg: Arc<Vec<u8>>) {
        match &self.inner {
            Inner::Process(p) => p.push_flush(jpeg),
            #[cfg(target_os = "macos")]
            Inner::Native(n) => n.push(jpeg),
        }
    }

    /// The next packet; `None` when the encoder ended. Cancel-safe
    pub async fn next(&mut self) -> Option<Result<Packet, String>> {
        match &mut self.inner {
            Inner::Process(p) => p.next().await,
            #[cfg(target_os = "macos")]
            Inner::Native(n) => n.next().await,
        }
    }

    /// Frames given to the encoder so far, copies included
    fn written(&self) -> usize {
        match &self.inner {
            Inner::Process(p) => p.written(),
            #[cfg(target_os = "macos")]
            Inner::Native(n) => n.written(),
        }
    }

    /// Why the encoder ended
    pub fn error(&self) -> String {
        match &self.inner {
            Inner::Process(p) => p.error(),
            #[cfg(target_os = "macos")]
            Inner::Native(n) => n.error(),
        }
    }

    /// Frames that come out within `d`; an error when the encoder fails or ends
    async fn frames_within(&mut self, d: Duration) -> Result<usize, String> {
        let until = tokio::time::Instant::now() + d;
        let mut n = 0;
        loop {
            match tokio::time::timeout_at(until, self.next()).await {
                Err(_) => return Ok(n),
                Ok(Some(Ok(Packet::Frame { .. }))) => n += 1,
                Ok(Some(Ok(Packet::Config(_)))) => {}
                Ok(Some(Err(e))) => return Err(e),
                Ok(None) => return Err(self.error()),
            }
        }
    }
}

/// One `ffmpeg` process writing FLV H.264 packets to stdout, parameterized by its stdin writer.
///
/// Shared by both the MJPEG-to-H.264 encoder ([`Process`]) and the HEVC-to-H.264 transcoder
/// (`super::transcode`), so subprocess lifecycle, FLV parsing, stderr draining, and drop cleanup live
/// in a single place.
pub(crate) struct FlvProcess {
    out: mpsc::Receiver<Result<Packet, String>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    tasks: Vec<JoinHandle<()>>,
    _child: Child,
}

impl Drop for FlvProcess {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl FlvProcess {
    pub(crate) fn spawn<W>(
        ffmpeg: &Path,
        args: &[String],
        log_prefix: &'static str,
        keep_errors: usize,
        start_writer: impl FnOnce(ChildStdin) -> (W, JoinHandle<()>),
    ) -> Result<(Self, W), String> {
        let PipedFfmpeg { child, stdin, mut stdout, stderr } = PipedFfmpeg::spawn(ffmpeg, args)?;
        let (writer_handle, writer) = start_writer(stdin);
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
        let logger = tokio::spawn(drain_stderr(stderr, log_prefix, errors.clone(), keep_errors));
        Ok((Self { out, errors, tasks: vec![writer, reader, logger], _child: child }, writer_handle))
    }

    pub(crate) async fn next(&mut self) -> Option<Result<Packet, String>> {
        self.out.recv().await
    }

    pub(crate) fn error(&self, fallback: &str) -> String {
        format_errors(&self.errors, fallback)
    }
}

/// One ffmpeg process encoding MJPEG frames of one size
struct Process {
    input: watch::Sender<Option<QueuedFrame>>,
    written: Arc<AtomicUsize>,
    flv: FlvProcess,
}

#[derive(Clone)]
struct QueuedFrame {
    jpeg: Arc<Vec<u8>>,
    flush_now: bool,
}

type MjpegWriterHandle = (watch::Sender<Option<QueuedFrame>>, Arc<AtomicUsize>);

/// Spawns the MJPEG stdin writer task. Writes each incoming frame once immediately, then delays duplicate
/// `kicks` copies until `kick_delay` elapses without a newer frame so active motion avoids redundant JPEG decode
/// and H.264 encode work (at the cost of ~1 frame of motion latency; see `docs/decisions.md` D21) while still
/// flushing the final frame when the screen becomes still. Frames pushed with `flush_now` (slow-link catch-up)
/// write their `kicks` copies immediately instead of waiting `kick_delay`.
fn spawn_mjpeg_writer<W: tokio::io::AsyncWrite + Unpin + Send + 'static>(
    mut stdin: W,
    kicks: usize,
    kick_delay: Duration,
) -> (MjpegWriterHandle, JoinHandle<()>) {
    let (input, mut rx) = watch::channel::<Option<QueuedFrame>>(None);
    let written = Arc::new(AtomicUsize::new(0));
    let w = written.clone();
    // the newest frame wins: if ffmpeg falls behind, frames in between are skipped rather than queued
    let writer = tokio::spawn(async move {
        let mut pending: Option<Vec<u8>> = None;
        loop {
            if let Some(ref part) = pending {
                match tokio::time::timeout(kick_delay, rx.changed()).await {
                    Ok(Ok(())) => {
                        // A newer frame arrived within `kick_delay` and will push the previous one out on its own.
                        pending = None;
                    }
                    Ok(Err(_)) => return,
                    Err(_) => {
                        let mut sent = 0usize;
                        for _ in 0..kicks {
                            if rx.has_changed().unwrap_or(false) {
                                break;
                            }
                            if stdin.write_all(part).await.is_err() {
                                return;
                            }
                            sent += 1;
                        }
                        if sent > 0 {
                            if stdin.flush().await.is_err() {
                                return;
                            }
                            w.fetch_add(sent, Ordering::Relaxed);
                        }
                        pending = None;
                        continue;
                    }
                }
            } else if rx.changed().await.is_err() {
                return;
            }

            let Some(QueuedFrame { jpeg, flush_now }) = rx.borrow_and_update().clone() else { continue };
            let part = mjpeg::part(&jpeg);
            if stdin.write_all(&part).await.is_err() {
                return;
            }
            let mut sent = 1usize;
            if kicks > 0 && flush_now {
                for _ in 0..kicks {
                    if rx.has_changed().unwrap_or(false) {
                        break;
                    }
                    if stdin.write_all(&part).await.is_err() {
                        return;
                    }
                    sent += 1;
                }
            }
            if stdin.flush().await.is_err() {
                return;
            }
            w.fetch_add(sent, Ordering::Relaxed);
            if kicks > 0 && !flush_now {
                pending = Some(part);
            }
        }
    });
    ((input, written), writer)
}

impl Process {
    fn spawn(ffmpeg: &Path, args: &[String], kicks: usize) -> Result<Self, String> {
        let (flv, (input, written)) =
            FlvProcess::spawn(ffmpeg, args, "ffmpeg", 3, |stdin| spawn_mjpeg_writer(stdin, kicks, KICK_DELAY))?;
        Ok(Self { input, written, flv })
    }

    fn push(&self, jpeg: Arc<Vec<u8>>) {
        self.input.send_replace(Some(QueuedFrame { jpeg, flush_now: false }));
    }

    fn push_flush(&self, jpeg: Arc<Vec<u8>>) {
        self.input.send_replace(Some(QueuedFrame { jpeg, flush_now: true }));
    }

    async fn next(&mut self) -> Option<Result<Packet, String>> {
        self.flv.next().await
    }

    fn written(&self) -> usize {
        self.written.load(Ordering::Relaxed)
    }

    /// What ffmpeg said before it ended
    fn error(&self) -> String {
        self.flv.error(ictl_l10n::tr!("ffmpeg 退出了", "ffmpeg exited"))
    }
}

/// Logs `reason` and skips a real-ffmpeg integration test by default, or panics when `ICTL_TEST_REQUIRE_FFMPEG=1`
/// (set in Linux CI so real-ffmpeg tests cannot silently skip).
#[cfg(test)]
pub(crate) fn skip_or_fail_ffmpeg(reason: impl std::fmt::Display) {
    if std::env::var_os("ICTL_TEST_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
        panic!("ICTL_TEST_REQUIRE_FFMPEG=1: {reason}");
    }
    eprintln!("{reason}, skipped");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The phone's HEVC in, its padding cut off by the screen's points, H.264 in FLV out; none for the native encoder
    #[test]
    fn hevc_is_transcoded_with_the_padding_cut_off() {
        let a = hevc_args_with(&Kind::X264, Some((932.0, 430.0)), 20, false, false, false).unwrap();
        let at = |flag: &str| a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str());
        assert_eq!(at("-f"), Some("hevc"), "the input");
        assert!(!a.iter().any(|x| x == "nobuffer"), "the HEVC input would lose its start");
        assert_eq!(at("-i"), Some("pipe:0"));
        // turned (landscape points) or not, the crop is portrait: 430 wide at the padded width's scale
        let vf = at("-vf").unwrap();
        assert!(
            vf.starts_with("crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)'"),
            "{vf}"
        );
        assert!(vf.ends_with("format=yuv420p"), "{vf}");
        assert_eq!(a.last().map(String::as_str), Some("pipe:1"));
        assert!(a.windows(2).any(|w| w == ["-f", "flv"]));
        // without the screen's size: no crop
        let vf = hevc_args_with(&Kind::Qsv, None, 20, false, false, false).unwrap();
        assert!(vf.iter().any(|x| x == "format=nv12"));
        let vaapi = hevc_args_with(
            &Kind::Vaapi { node: "/dev/dri/renderD128".into(), hw_jpeg: true },
            None,
            20,
            false,
            false,
            false,
        )
        .unwrap();
        assert!(vaapi.windows(2).any(|w| w == ["-vaapi_device", "/dev/dri/renderD128"]));
        assert!(vaapi.iter().any(|x| x == "format=nv12,hwupload"));
        assert!(hevc_args_with(&Kind::Native, None, 20, false, false, false).is_none(), "JPEG in only");
        for k in [Kind::Nvenc { hw_jpeg: false }, Kind::V4l2m2m, Kind::VideoToolbox] {
            assert!(
                hevc_args_with(&k, Some((430.0, 932.0)), 20, true, false, false).unwrap().iter().any(|x| x == "-vsync"),
                "old ffmpeg"
            );
        }
    }

    #[test]
    fn versions_before_5_1_are_old() {
        assert!(is_old("ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright (c) 2000-2021 the FFmpeg developers"));
        assert!(is_old("ffmpeg version 5.0.1 Copyright"));
        assert!(!is_old("ffmpeg version 5.1.6-0+deb12u1 Copyright"));
        assert!(!is_old("ffmpeg version 8.1.1-mediasrv Copyright (c) 2000-2026 the FFmpeg developers"));
        assert!(!is_old("ffmpeg version n7.1 Copyright"));
        assert!(!is_old("ffmpeg version N-118302-g1234abcd Copyright"));
        assert!(!is_old(""));
    }

    #[test]
    fn qp_is_checked() {
        assert_eq!(qp_from(None), 20);
        assert_eq!(qp_from(Some("24")), 24);
        assert_eq!(qp_from(Some("0")), 20);
        assert_eq!(qp_from(Some("52")), 20);
        assert_eq!(qp_from(Some("high")), 20);
        assert_eq!(bitrate(20), "4000k");
        assert_eq!(bitrate(26), "2000k");
    }

    /// The VAAPI line as measured on an AMD 780M: GPU JPEG decoding, size rounded to even, one frame in flight,
    /// FLV out with every packet flushed
    #[test]
    fn vaapi_arguments() {
        let k = Kind::Vaapi { node: "/dev/dri/renderD128".into(), hw_jpeg: true };
        let a = args(&k, 968, 2097, 20, false).join(" ");
        assert!(
            a.contains(
                "-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi -f mpjpeg -i pipe:0"
            ),
            "{a}"
        );
        assert!(a.contains("-fps_mode passthrough"), "{a}");
        assert!(
            a.contains("-vf scale_vaapi=w=968:h=2098:format=nv12 -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1"),
            "{a}"
        );
        assert!(a.ends_with("-bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1"), "{a}");
        let old = args(&k, 968, 2097, 20, true).join(" ");
        assert!(old.contains("-vsync passthrough") && !old.contains("async_depth"), "{old}");
        let sw =
            args(&Kind::Vaapi { node: "/dev/dri/renderD128".into(), hw_jpeg: false }, 2097, 968, 20, false).join(" ");
        assert!(
            sw.contains("-vaapi_device /dev/dri/renderD128 -f mpjpeg")
                && sw.contains("scale=2098:968,format=nv12,hwupload"),
            "{sw}"
        );
    }

    #[test]
    fn x264_uses_crf_one_below() {
        let a = args(&Kind::X264, 968, 2097, 20, false).join(" ");
        assert!(a.contains("-c:v libx264 -preset veryfast -tune zerolatency -crf 19"), "{a}");
    }

    #[test]
    fn software_is_always_last() {
        assert_eq!(candidates().last(), Some(&Kind::X264));
    }

    /// On macOS the encoder inside this program comes first and ffmpeg's VideoToolbox stays as its fallback; both
    /// answer to IPHONE_CONTROL_VIEWER_CODEC=videotoolbox
    #[test]
    fn native_videotoolbox_comes_first_on_macos() {
        let c = candidates();
        if cfg!(target_os = "macos") {
            assert_eq!(&c[..2], [Kind::Native, Kind::VideoToolbox]);
            assert!(!c[0].needs_ffmpeg() && c[1].needs_ffmpeg());
            assert_eq!(c[0].id(), c[1].id());
        } else {
            assert!(!c.contains(&Kind::Native));
        }
    }

    /// End to end with this machine's ffmpeg, when there is one: an encoder is picked and a frame comes out with
    /// its decoder configuration
    #[tokio::test]
    async fn encodes_with_the_local_ffmpeg() {
        if version_line(Path::new("ffmpeg")).await.is_none() && !cfg!(target_os = "macos") {
            skip_or_fail_ffmpeg("no ffmpeg here");
            return;
        }
        let e = match Encoders::detect().await {
            Ok(e) => e,
            Err(m) => {
                skip_or_fail_ffmpeg(format!("no H.264 encoder here ({m})"));
                return;
            }
        };
        let mut s = e.start(SAMPLE.0, SAMPLE.1, e.qp()).unwrap();
        s.push(e.sample_frame().await.unwrap());
        let mut config = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, s.next()).await.expect("a frame within 10 s") {
                Some(Ok(Packet::Config(c))) => config = Some(c),
                Some(Ok(Packet::Frame { key, .. })) => {
                    assert!(key, "the first frame is a keyframe");
                    break;
                }
                other => panic!("{other:?} ({})", s.error()),
            }
        }
        assert!(flv::codec_string(&config.expect("config before the frame")).unwrap().starts_with("avc1."));
    }

    #[test]
    fn hevc_hw_decode_and_downscale_flags() {
        let va = Kind::Vaapi { node: "/dev/dri/renderD128".into(), hw_jpeg: true };
        let hw = hevc_args_with(&va, Some((430.0, 932.0)), 26, false, true, true).unwrap().join(" ");
        assert!(hw.contains("-init_hw_device vaapi=va:/dev/dri/renderD128"), "{hw}");
        assert!(hw.contains("-hwaccel vaapi -hwaccel_device va"), "{hw}");
        assert!(hw.contains("scale=w="), "{hw}");
        assert!(hw.contains(",format=nv12,hwupload"), "{hw}");
        assert!(!hw.contains("fps="), "{hw}");
        assert!(hw.contains("-g 120"), "{hw}");

        let nv = hevc_args_with(&Kind::Nvenc { hw_jpeg: true }, None, 20, false, true, false).unwrap().join(" ");
        assert!(nv.contains("-hwaccel cuda"), "{nv}");
        assert!(!nv.contains("fps="), "{nv}");

        let sw = hevc_args_with(&Kind::X264, Some((430.0, 932.0)), 20, false, true, true).unwrap().join(" ");
        assert!(!sw.contains("-hwaccel"), "{sw}");
        assert!(sw.contains("scale=w="), "{sw}");
        assert!(sw.contains(",format=yuv420p"), "{sw}");
        assert!(!sw.contains("fps="), "{sw}");
    }

    #[test]
    fn encoder_cache_roundtrip_and_key_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENCODER_CACHE_FILE);
        let key = CacheKey {
            schema: ENCODER_CACHE_SCHEMA,
            codec_env: "auto".into(),
            qp: 20,
            ffmpeg_path: Some("/usr/bin/ffmpeg".into()),
            ffmpeg_version: Some("ffmpeg version 7.1".into()),
            devices: vec!["dri:renderD128:0x1002:0x15bf".into()],
        };
        let entry = CachedEncoder {
            key: key.clone(),
            kind: Kind::Vaapi { node: "/dev/dri/renderD128".into(), hw_jpeg: true },
            kicks: 1,
            software: false,
        };
        save_encoder_cache(&path, &entry);
        assert_eq!(load_encoder_cache(&path, &key), Some(entry));
        let mut other = key.clone();
        other.ffmpeg_version = Some("ffmpeg version 8.0".into());
        assert_eq!(load_encoder_cache(&path, &other), None);
        let mut other_dev = key;
        other_dev.devices = vec!["dri:renderD128:0x8086:0x1234".into()];
        assert_eq!(load_encoder_cache(&path, &other_dev), None);
    }

    #[test]
    fn stand_in_failure_degrades_to_x264_across_connections_and_recovers_after_cooldown() {
        let enc = Encoders::dummy_macos_for_test(true, 0);
        let t0 = Instant::now();

        let cmd0 = enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0).unwrap();
        assert_eq!(cmd0.label, "VideoToolbox");
        assert!(cmd0.stand_in);
        assert!(cmd0.hw_decode);
        assert_eq!(cmd0.encoder, None);

        // First stand-in give-up degrades to x264 and shares that state with subsequent connections,
        // while keeping `Kind::Native` active for WDA MJPEG encoding.
        assert!(enc.give_up_stand_in_at(t0));
        // A concurrent hub calling give_up_stand_in during cooldown must also get `true` (switch to x264 instead of
        // terminating its stream), WITHOUT refreshing the cooldown timestamp.
        assert!(
            enc.give_up_stand_in_at(t0 + Duration::from_secs(10)),
            "concurrent hub within cooldown must still succeed to switch to x264"
        );
        assert_eq!(enc.label(), Some("VideoToolbox"), "Kind::Native for WDA MJPEG must stay untouched");

        let cmd_during = enc
            .hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0 + STAND_IN_COOLDOWN - Duration::from_secs(1))
            .unwrap();
        assert_eq!(cmd_during.label, "x264");
        assert!(!cmd_during.stand_in);
        assert!(!cmd_during.hw_decode);
        assert_eq!(cmd_during.encoder, None);

        // Once STAND_IN_COOLDOWN elapses from the ORIGINAL `t0` (not refreshed by the t0+10s call), a newly created
        // hub retries the VideoToolbox stand-in.
        let cmd_after = enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0 + STAND_IN_COOLDOWN).unwrap();
        assert_eq!(cmd_after.label, "VideoToolbox");
        assert!(cmd_after.stand_in);
        assert!(cmd_after.hw_decode);

        // Explicit codec lists that exclude x264 must not silently fall back to x264.
        let vt_only = Encoders::dummy_macos_for_test(false, 0);
        assert!(!vt_only.give_up_stand_in_at(t0));
        let cmd_vt = vt_only.hevc_command_for_at(None, 20, false, true, t0).unwrap();
        assert_eq!(cmd_vt.label, "VideoToolbox");
        assert!(cmd_vt.stand_in);
    }

    #[test]
    fn vaapi_hevc_zero_copy_gating_covers_vendor_downscale_old_and_points() {
        let va = Kind::Vaapi { node: PathBuf::from("/dev/dri/renderD128"), hw_jpeg: true };
        let pts = Some((932.0, 430.0));

        // 1. AMD Mesa (0x1002), modern ffmpeg (!old), full resolution (!downscale), hw_decode=true, with points:
        //    zero-copy VAAPI surfaces with `crop` metadata + matching `scale_vaapi` target dimensions, no `hwupload`.
        let amd_pts = hevc_args_for_vendor(&va, pts, 20, false, true, false, Some("0x1002")).unwrap();
        let exp_amd_pts: Vec<String> = "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -init_hw_device vaapi=va:/dev/dri/renderD128 -filter_hw_device va -hwaccel vaapi -hwaccel_device va -hwaccel_output_format vaapi -f hevc -i pipe:0 -fps_mode passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale_vaapi=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':format=nv12 -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert_eq!(amd_pts, exp_amd_pts);

        // 2. AMD Mesa (case-insensitive 0X1002) without points (or degenerate <= 1.0 points): `scale_vaapi=format=nv12`.
        let exp_amd_none: Vec<String> = "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -init_hw_device vaapi=va:/dev/dri/renderD128 -filter_hw_device va -hwaccel vaapi -hwaccel_device va -hwaccel_output_format vaapi -f hevc -i pipe:0 -fps_mode passthrough -an -vf scale_vaapi=format=nv12 -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert_eq!(hevc_args_for_vendor(&va, None, 20, false, true, false, Some("0X1002")).unwrap(), exp_amd_none);
        assert_eq!(
            hevc_args_for_vendor(&va, Some((1.0, 932.0)), 20, false, true, false, Some("0x1002")).unwrap(),
            exp_amd_none
        );

        // 3. Non-AMD or unknown vendors must keep the CPU crop + `format=nv12,hwupload` path without
        //    `-hwaccel_output_format vaapi` (Intel drivers may silently ignore VAAPI crop metadata).
        for vendor in [Some("0x8086"), Some("0x10de"), None] {
            let a = hevc_args_for_vendor(&va, pts, 20, false, true, false, vendor).unwrap().join(" ");
            assert!(a.contains("-hwaccel vaapi -hwaccel_device va -f hevc"), "vendor={vendor:?}: {a}");
            assert!(!a.contains("-hwaccel_output_format"), "vendor={vendor:?}: {a}");
            assert!(!a.contains("scale_vaapi"), "vendor={vendor:?}: {a}");
            assert!(a.contains(",format=nv12,hwupload"), "vendor={vendor:?}: {a}");
        }

        // 4. Downscale (low-bandwidth) on AMD keeps CPU crop+scale+hwupload (scale_vaapi inflates bitrate ~+69%).
        let amd_low = hevc_args_for_vendor(&va, pts, 26, false, true, true, Some("0x1002")).unwrap().join(" ");
        assert!(!amd_low.contains("-hwaccel_output_format"), "{amd_low}");
        assert!(!amd_low.contains("scale_vaapi"), "{amd_low}");
        assert!(amd_low.contains("scale=w="), "{amd_low}");
        assert!(amd_low.contains(",format=nv12,hwupload"), "{amd_low}");

        // 5. Old ffmpeg (< 5.1) on AMD keeps the conservative CPU path.
        let amd_old = hevc_args_for_vendor(&va, pts, 20, true, true, false, Some("0x1002")).unwrap().join(" ");
        assert!(!amd_old.contains("-hwaccel_output_format"), "{amd_old}");
        assert!(!amd_old.contains("scale_vaapi"), "{amd_old}");
        assert!(amd_old.contains("-vsync passthrough"), "{amd_old}");
        assert!(amd_old.contains(",format=nv12,hwupload"), "{amd_old}");

        // 6. CPU HEVC decode fallback (`hw_decode = false`) on AMD drops `-hwaccel` and uses `-vaapi_device` + `hwupload`.
        let amd_cpu = hevc_args_for_vendor(&va, pts, 20, false, false, false, Some("0x1002")).unwrap().join(" ");
        assert!(!amd_cpu.contains("-hwaccel"), "{amd_cpu}");
        assert!(!amd_cpu.contains("scale_vaapi"), "{amd_cpu}");
        assert!(amd_cpu.contains("-vaapi_device /dev/dri/renderD128"), "{amd_cpu}");
        assert!(amd_cpu.contains(",format=nv12,hwupload"), "{amd_cpu}");

        // 7. Public `hevc_args_with` reads `gpu_vendor(node)`: a nonexistent render node yields `None` -> CPU path,
        //    and every present host render node matches `hevc_args_for_vendor(..., gpu_vendor(node))`.
        let missing = Kind::Vaapi { node: PathBuf::from("/dev/dri/renderD999"), hw_jpeg: true };
        let got_missing = hevc_args_with(&missing, pts, 20, false, true, false).unwrap().join(" ");
        assert!(!got_missing.contains("-hwaccel_output_format"), "{got_missing}");
        assert!(!got_missing.contains("scale_vaapi"), "{got_missing}");
        assert!(got_missing.contains(",format=nv12,hwupload"), "{got_missing}");
        for node in render_nodes() {
            let k = Kind::Vaapi { node: node.clone(), hw_jpeg: true };
            let vendor = gpu_vendor(&node);
            assert_eq!(
                hevc_args_with(&k, pts, 20, false, true, false),
                hevc_args_for_vendor(&k, pts, 20, false, true, false, vendor.as_deref()),
                "hevc_args_with must delegate vendor lookup for {}",
                node.display()
            );
        }
    }

    #[test]
    fn hw_decode_failure_cooldown_shares_across_connections_scopes_by_encoder_and_expires() {
        let enc = Encoders::dummy_vaapi_for_test(PathBuf::from("ffmpeg"), PathBuf::from("/dev/dri/renderD999"), 0);
        let t0 = Instant::now();

        let cmd0 = enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0).unwrap();
        assert_eq!(cmd0.label, "VAAPI");
        assert_eq!(cmd0.encoder, Some(0));
        assert!(cmd0.hw_decode);
        assert!(cmd0.args.windows(2).any(|w| w == ["-hwaccel", "vaapi"]));

        // Recording a failure on the active VAAPI encoder degrades subsequent hubs to CPU HEVC decode.
        enc.give_up_hw_decode_at(Some(0), t0);
        // Concurrent hub failing within cooldown must NOT extend the cooldown timestamp.
        enc.give_up_hw_decode_at(Some(0), t0 + Duration::from_secs(10));
        // Stale/wrong encoder index must be ignored while `current` is index 0.
        enc.give_up_hw_decode_at(Some(1), t0 + Duration::from_secs(15));

        let cmd_during = enc
            .hevc_command_for_at(
                Some((430.0, 932.0)),
                20,
                false,
                true,
                t0 + HW_DECODE_COOLDOWN - Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(cmd_during.label, "VAAPI");
        assert_eq!(cmd_during.encoder, Some(0));
        assert!(!cmd_during.hw_decode, "new hub within HW_DECODE_COOLDOWN must skip GPU HEVC decode");
        assert!(!cmd_during.args.iter().any(|a| a == "-hwaccel"));

        // Exact boundary from original `t0` (NOT refreshed by `t0 + 10s`) restores GPU HEVC decode and clears the slot.
        let cmd_after =
            enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0 + HW_DECODE_COOLDOWN).unwrap();
        assert_eq!(cmd_after.label, "VAAPI");
        assert!(cmd_after.hw_decode, "cooldown must expire at original t0 + HW_DECODE_COOLDOWN");
        assert!(cmd_after.args.windows(2).any(|w| w == ["-hwaccel", "vaapi"]));
        assert!(enc.hw_decode_failed_at.lock().unwrap().is_none(), "expired cooldown must clear hw_decode_failed_at");

        // Scoping by encoder: failure recorded on index 0 (VAAPI) must NOT poison index 1 (QSV), and a stale call
        // from index 0 after moving to index 1 must not clobber QSV's own cooldown.
        let t1 = t0 + HW_DECODE_COOLDOWN;
        enc.give_up_hw_decode_at(Some(0), t1);
        enc.set_current_for_test(1);
        let qsv_fresh =
            enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t1 + Duration::from_secs(5)).unwrap();
        assert_eq!(qsv_fresh.label, "QSV");
        assert_eq!(qsv_fresh.encoder, Some(1));
        assert!(qsv_fresh.hw_decode, "VAAPI hw_decode failure must not poison QSV");

        enc.give_up_hw_decode_at(Some(1), t1 + Duration::from_secs(10));
        enc.give_up_hw_decode_at(Some(0), t1 + Duration::from_secs(20)); // stale: must be ignored
        let qsv_degraded =
            enc.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t1 + Duration::from_secs(25)).unwrap();
        assert_eq!(qsv_degraded.label, "QSV");
        assert!(!qsv_degraded.hw_decode, "QSV's own hw_decode cooldown must remain active");

        // macOS VideoToolbox stand-in (`encoder == None`) also remembers hw_decode failures across connections.
        let mac = Encoders::dummy_macos_for_test(true, 0);
        mac.give_up_hw_decode_at(None, t0);
        let mac_during = mac
            .hevc_command_for_at(
                Some((430.0, 932.0)),
                20,
                false,
                true,
                t0 + HW_DECODE_COOLDOWN - Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(mac_during.label, "VideoToolbox");
        assert!(mac_during.stand_in && !mac_during.hw_decode);
        let mac_after =
            mac.hevc_command_for_at(Some((430.0, 932.0)), 20, false, true, t0 + HW_DECODE_COOLDOWN).unwrap();
        assert!(mac_after.stand_in && mac_after.hw_decode);
    }

    #[test]
    fn mjpeg_args_snapshots_cover_all_kinds_and_versions() {
        let vaapi_node = PathBuf::from("/dev/dri/renderD128");
        let cases: &[(Kind, bool, &str)] = &[
            (
                Kind::Nvenc { hw_jpeg: true },
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -hwaccel cuda -hwaccel_output_format cuda -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale_cuda=968:2098:format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 20 -delay 0 -zerolatency 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Nvenc { hw_jpeg: true },
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -hwaccel cuda -hwaccel_output_format cuda -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale_cuda=968:2098:format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 20 -delay 0 -zerolatency 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Nvenc { hw_jpeg: false },
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 20 -delay 0 -zerolatency 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Nvenc { hw_jpeg: false },
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 20 -delay 0 -zerolatency 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Vaapi { node: vaapi_node.clone(), hw_jpeg: true },
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale_vaapi=w=968:h=2098:format=nv12 -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Vaapi { node: vaapi_node.clone(), hw_jpeg: true },
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale_vaapi=w=968:h=2098:format=nv12 -c:v h264_vaapi -rc_mode CQP -qp 20 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Vaapi { node: vaapi_node.clone(), hw_jpeg: false },
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -vaapi_device /dev/dri/renderD128 -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12,hwupload -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Vaapi { node: vaapi_node, hw_jpeg: false },
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -vaapi_device /dev/dri/renderD128 -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12,hwupload -c:v h264_vaapi -rc_mode CQP -qp 20 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Qsv,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_qsv -global_quality 20 -look_ahead 0 -async_depth 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Qsv,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_qsv -global_quality 20 -look_ahead 0 -async_depth 1 -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::V4l2m2m,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_v4l2m2m -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::V4l2m2m,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_v4l2m2m -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Native,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::Native,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::VideoToolbox,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::VideoToolbox,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098,format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 4000k -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::X264,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -fps_mode passthrough -an -vf scale=968:2098 -c:v libx264 -preset veryfast -tune zerolatency -crf 19 -pix_fmt yuv420p -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            (
                Kind::X264,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -fflags nobuffer -f mpjpeg -i pipe:0 -vsync passthrough -an -vf scale=968:2098 -c:v libx264 -preset veryfast -tune zerolatency -crf 19 -pix_fmt yuv420p -bf 0 -g 600 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
        ];
        for (kind, old, expected) in cases {
            let got = args(kind, 968, 2097, 20, *old);
            let exp: Vec<String> = expected.split_whitespace().map(str::to_owned).collect();
            assert_eq!(got, exp, "args mismatch for kind={kind:?} old={old}");
        }
    }

    #[test]
    fn hevc_args_snapshots_cover_all_kinds_and_options() {
        assert!(hevc_args_with(&Kind::Native, None, 20, false, false, false).is_none());
        assert!(hevc_args_with(&Kind::Native, Some((430.0, 932.0)), 26, true, true, true).is_none());

        struct HevcCase {
            kind: Kind,
            points: Option<(f64, f64)>,
            qp: u8,
            old: bool,
            hw_decode: bool,
            downscale: bool,
            expected: &'static str,
        }
        let case = |kind, points, qp, old, hw_decode, downscale, expected| HevcCase {
            kind,
            points,
            qp,
            old,
            hw_decode,
            downscale,
            expected,
        };
        let va = Kind::Vaapi { node: PathBuf::from("/dev/dri/renderD128"), hw_jpeg: true };
        let pts = Some((932.0, 430.0));
        let cases = [
            case(
                Kind::Nvenc { hw_jpeg: true },
                None,
                20,
                false,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 20 -delay 0 -zerolatency 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::Nvenc { hw_jpeg: false },
                pts,
                26,
                true,
                true,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -hwaccel cuda -f hevc -i pipe:0 -vsync passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale=w='if(gt(max(iw,ih),1280),max(2,2*round(iw*1280/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),1280),max(2,2*round(ih*1280/max(iw,ih)/2)),ih)',format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc constqp -qp 26 -delay 0 -zerolatency 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                va.clone(),
                None,
                20,
                false,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -vaapi_device /dev/dri/renderD128 -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=nv12,hwupload -c:v h264_vaapi -rc_mode CQP -qp 20 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                va.clone(),
                pts,
                26,
                false,
                true,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -init_hw_device vaapi=va:/dev/dri/renderD128 -filter_hw_device va -hwaccel vaapi -hwaccel_device va -f hevc -i pipe:0 -fps_mode passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale=w='if(gt(max(iw,ih),1280),max(2,2*round(iw*1280/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),1280),max(2,2*round(ih*1280/max(iw,ih)/2)),ih)',format=nv12,hwupload -c:v h264_vaapi -rc_mode CQP -qp 26 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                va,
                None,
                20,
                true,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -vaapi_device /dev/dri/renderD128 -f hevc -i pipe:0 -vsync passthrough -an -vf format=nv12,hwupload -c:v h264_vaapi -rc_mode CQP -qp 20 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::Qsv,
                None,
                20,
                false,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=nv12 -c:v h264_qsv -global_quality 20 -look_ahead 0 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::Qsv,
                pts,
                20,
                true,
                true,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -hwaccel qsv -f hevc -i pipe:0 -vsync passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,format=nv12 -c:v h264_qsv -global_quality 20 -look_ahead 0 -async_depth 1 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::V4l2m2m,
                None,
                20,
                false,
                true,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=nv12 -c:v h264_v4l2m2m -b:v 4000k -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::V4l2m2m,
                pts,
                26,
                true,
                false,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -vsync passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale=w='if(gt(max(iw,ih),1280),max(2,2*round(iw*1280/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),1280),max(2,2*round(ih*1280/max(iw,ih)/2)),ih)',format=nv12 -c:v h264_v4l2m2m -b:v 2000k -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::VideoToolbox,
                None,
                20,
                false,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 4000k -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::VideoToolbox,
                pts,
                26,
                true,
                true,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -hwaccel videotoolbox -f hevc -i pipe:0 -vsync passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale=w='if(gt(max(iw,ih),1280),max(2,2*round(iw*1280/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),1280),max(2,2*round(ih*1280/max(iw,ih)/2)),ih)',format=nv12 -c:v h264_videotoolbox -realtime 1 -b:v 2000k -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::X264,
                None,
                20,
                false,
                false,
                false,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -fps_mode passthrough -an -vf format=yuv420p -c:v libx264 -preset veryfast -tune zerolatency -crf 19 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
            case(
                Kind::X264,
                pts,
                26,
                true,
                true,
                true,
                "-hide_banner -loglevel error -nostats -probesize 32 -analyzeduration 0 -flags low_delay -f hevc -i pipe:0 -vsync passthrough -an -vf crop=w='2*floor(min(iw,if(gt(iw,ih),932,430)*round(min(iw,ih)/430))/2)':h='2*floor(min(ih,if(gt(iw,ih),430,932)*round(min(iw,ih)/430))/2)':x=0:y=0,scale=w='if(gt(max(iw,ih),1280),max(2,2*round(iw*1280/max(iw,ih)/2)),iw)':h='if(gt(max(iw,ih),1280),max(2,2*round(ih*1280/max(iw,ih)/2)),ih)',format=yuv420p -c:v libx264 -preset veryfast -tune zerolatency -crf 25 -bf 0 -g 120 -f flv -flvflags no_duration_filesize -flush_packets 1 pipe:1",
            ),
        ];
        for c in &cases {
            let got = hevc_args_with(&c.kind, c.points, c.qp, c.old, c.hw_decode, c.downscale).unwrap();
            let exp: Vec<String> = c.expected.split_whitespace().map(str::to_owned).collect();
            assert_eq!(
                got, exp,
                "hevc_args_with mismatch for kind={:?} points={:?} qp={} old={} hw_decode={} downscale={}",
                c.kind, c.points, c.qp, c.old, c.hw_decode, c.downscale
            );
        }
    }

    #[tokio::test]
    async fn mjpeg_writer_skips_kicks_during_motion_and_flushes_on_idle() {
        let (mut pipe_r, pipe_w) = tokio::io::duplex(64 * 1024);
        let ((input, written), writer) = spawn_mjpeg_writer(pipe_w, 2, Duration::from_millis(60));

        // Drain pipe on a background task so writes never block.
        let reader = tokio::spawn(async move {
            let mut all = Vec::new();
            let _ = pipe_r.read_to_end(&mut all).await;
            all
        });

        let frames: Vec<Arc<Vec<u8>>> = (1u8..=4).map(|i| Arc::new(vec![0xff, 0xd8, i, 0xff, 0xd9])).collect();
        for f in &frames {
            input.send_replace(Some(QueuedFrame { jpeg: f.clone(), flush_now: false }));
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        // All 4 frames arrived faster than `kick_delay`, so zero kick copies should have been sent yet.
        assert_eq!(written.load(Ordering::Relaxed), 4, "active motion must skip duplicate kick copies");

        // Once motion stops past `kick_delay`, the 2 kick copies of the final frame flush out.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(written.load(Ordering::Relaxed), 6, "idle screen must flush final frame with kicks");

        drop(input);
        writer.await.unwrap();
        let bytes = reader.await.unwrap();
        let mut expected = Vec::new();
        for f in &frames {
            expected.extend_from_slice(&mjpeg::part(f));
        }
        let last_part = mjpeg::part(frames.last().unwrap());
        expected.extend_from_slice(&last_part);
        expected.extend_from_slice(&last_part);
        assert_eq!(bytes, expected);

        // With `kicks == 0` (calibration path), no kicks are ever added even after idle.
        let (mut pipe_r0, pipe_w0) = tokio::io::duplex(4096);
        let ((input0, written0), writer0) = spawn_mjpeg_writer(pipe_w0, 0, Duration::from_millis(20));
        input0.send_replace(Some(QueuedFrame { jpeg: frames[0].clone(), flush_now: false }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(written0.load(Ordering::Relaxed), 1);
        drop(input0);
        writer0.await.unwrap();
        let mut out0 = Vec::new();
        pipe_r0.read_to_end(&mut out0).await.unwrap();
        assert_eq!(out0, mjpeg::part(&frames[0]));
    }

    #[tokio::test]
    async fn mjpeg_writer_flush_now_sends_kicks_immediately() {
        let (mut pipe_r, pipe_w) = tokio::io::duplex(64 * 1024);
        // Short enough to wait past `kick_delay` at the end and verify `flush_now` does not schedule extra kicks,
        // long enough to observe that normal push holds kicks and `flush_now` writes before `kick_delay`.
        let ((input, written), writer) = spawn_mjpeg_writer(pipe_w, 2, Duration::from_millis(80));
        let reader = tokio::spawn(async move {
            let mut all = Vec::new();
            let _ = pipe_r.read_to_end(&mut all).await;
            all
        });

        let f1 = Arc::new(vec![0xff, 0xd8, 1, 0xff, 0xd9]);
        let f2 = Arc::new(vec![0xff, 0xd8, 2, 0xff, 0xd9]);

        // Normal push holds kicks for kick_delay: only 1 copy goes out before 80 ms.
        input.send_replace(Some(QueuedFrame { jpeg: f1.clone(), flush_now: false }));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(written.load(Ordering::Relaxed), 1, "normal push must wait kick_delay before sending kicks");

        // Catch-up push_flush sends the frame plus all `kicks` copies well before `kick_delay` (80 ms).
        let flush_start = Instant::now();
        input.send_replace(Some(QueuedFrame { jpeg: f2.clone(), flush_now: true }));
        for _ in 0..20 {
            if written.load(Ordering::Relaxed) == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(written.load(Ordering::Relaxed), 4, "flush_now must write 1 + kicks copies immediately");
        assert!(flush_start.elapsed() < Duration::from_millis(60), "flush_now must not wait for kick_delay");

        // Waiting past `kick_delay` must not trigger duplicate delayed kicks for the already-flushed frame.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(written.load(Ordering::Relaxed), 4, "flush_now must not leave pending delayed kicks");

        drop(input);
        writer.await.unwrap();
        let bytes = reader.await.unwrap();
        let mut expected = mjpeg::part(&f1);
        for _ in 0..3 {
            expected.extend_from_slice(&mjpeg::part(&f2));
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn windows_candidates_probe_nvenc_and_qsv_before_x264() {
        let c = windows_candidates();
        assert_eq!(c, vec![Kind::Nvenc { hw_jpeg: true }, Kind::Nvenc { hw_jpeg: false }, Kind::Qsv, Kind::X264]);
        assert_eq!(c.last(), Some(&Kind::X264));
        assert!(c.iter().all(Kind::needs_ffmpeg));
        assert!(c[0].supports_hw_hevc_decode() && c[1].supports_hw_hevc_decode() && c[2].supports_hw_hevc_decode());
        assert!(!c[3].supports_hw_hevc_decode());

        let filter = |id: &str| c.iter().filter(|k| k.id() == id).cloned().collect::<Vec<_>>();
        assert_eq!(filter("nvenc"), vec![Kind::Nvenc { hw_jpeg: true }, Kind::Nvenc { hw_jpeg: false }]);
        assert_eq!(filter("qsv"), vec![Kind::Qsv]);
        assert_eq!(filter("x264"), vec![Kind::X264]);
        for unsupported in ["vaapi", "v4l2m2m", "videotoolbox"] {
            assert!(filter(unsupported).is_empty(), "{unsupported} must not appear in Windows candidates");
        }

        if cfg!(windows) {
            assert_eq!(candidates(), c);
            assert_eq!(cache_devices(), non_linux_cache_devices("windows", std::env::consts::ARCH));
        }
    }

    #[test]
    fn windows_encoder_args_have_no_linux_device_nodes() {
        let assert_portable = |argv: &[String], ctx: &str| {
            for arg in argv {
                assert!(
                    !arg.contains("/dev/") && !arg.contains("vaapi") && !arg.contains("v4l2"),
                    "{ctx}: unexpected Linux-only ffmpeg arg {arg:?} in {argv:?}"
                );
            }
        };

        for kind in windows_candidates() {
            for old in [false, true] {
                let mjpeg = args(&kind, 968, 2097, DEFAULT_QP, old);
                assert_portable(&mjpeg, &format!("mjpeg kind={kind:?} old={old}"));
                let joined = mjpeg.join(" ");
                match &kind {
                    Kind::Nvenc { hw_jpeg: true } => {
                        assert!(joined.contains("-hwaccel cuda -hwaccel_output_format cuda"), "{joined}");
                        assert!(joined.contains("scale_cuda=968:2098:format=nv12"), "{joined}");
                        assert!(joined.contains("-c:v h264_nvenc"), "{joined}");
                    }
                    Kind::Nvenc { hw_jpeg: false } => {
                        assert!(!joined.contains("-hwaccel"), "{joined}");
                        assert!(joined.contains("scale=968:2098,format=nv12"), "{joined}");
                        assert!(joined.contains("-c:v h264_nvenc"), "{joined}");
                    }
                    Kind::Qsv => {
                        assert!(!joined.contains("-hwaccel"), "{joined}");
                        assert!(joined.contains("scale=968:2098,format=nv12"), "{joined}");
                        assert!(joined.contains("-c:v h264_qsv"), "{joined}");
                    }
                    Kind::X264 => {
                        assert!(!joined.contains("-hwaccel"), "{joined}");
                        assert!(joined.contains("-c:v libx264"), "{joined}");
                        assert!(joined.contains("-pix_fmt yuv420p"), "{joined}");
                    }
                    other => panic!("unexpected Windows candidate {other:?}"),
                }
            }

            for points in [None, Some((430.0, 932.0))] {
                for old in [false, true] {
                    for hw_decode in [false, true] {
                        for downscale in [false, true] {
                            let hevc = hevc_args_with(&kind, points, DEFAULT_QP, old, hw_decode, downscale)
                                .expect("every Windows candidate must support HEVC transcoding");
                            assert_portable(
                                &hevc,
                                &format!("hevc kind={kind:?} old={old} hw_decode={hw_decode} downscale={downscale}"),
                            );
                            let joined = hevc.join(" ");
                            match &kind {
                                Kind::Nvenc { .. } => {
                                    assert!(joined.contains("-c:v h264_nvenc"), "{joined}");
                                    assert_eq!(joined.contains("-hwaccel cuda"), hw_decode, "{joined}");
                                }
                                Kind::Qsv => {
                                    assert!(joined.contains("-c:v h264_qsv"), "{joined}");
                                    assert_eq!(joined.contains("-hwaccel qsv"), hw_decode, "{joined}");
                                }
                                Kind::X264 => {
                                    assert!(joined.contains("-c:v libx264"), "{joined}");
                                    assert!(!joined.contains("-hwaccel"), "{joined}");
                                }
                                other => panic!("unexpected Windows candidate {other:?}"),
                            }
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn legacy_windows_x264_cache_is_invalidated_and_reprobed() {
        let win_devices = non_linux_cache_devices("windows", "x86_64");
        assert_eq!(win_devices, vec!["windows:x86_64", "candidates:nvenc,qsv,x264"]);
        assert_eq!(non_linux_cache_devices("windows", "aarch64"), vec!["windows:aarch64", "candidates:nvenc,qsv,x264"]);
        assert_eq!(
            non_linux_cache_devices("macos", "aarch64"),
            vec!["macos:aarch64"],
            "macOS cache fingerprint must remain unchanged"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENCODER_CACHE_FILE);
        let missing_ffmpeg = dir.path().join("nonexistent-ffmpeg-binary");

        // Simulate a video-encoder.json written by an older release on Windows (only X264 existed).
        let legacy_key = CacheKey {
            schema: ENCODER_CACHE_SCHEMA,
            codec_env: "auto".into(),
            qp: DEFAULT_QP,
            ffmpeg_path: Some(missing_ffmpeg.to_string_lossy().into_owned()),
            ffmpeg_version: Some("ffmpeg version 7.1-essentials_build".into()),
            devices: vec!["windows:x86_64".into()],
        };
        let legacy_entry = CachedEncoder { key: legacy_key.clone(), kind: Kind::X264, kicks: 0, software: false };
        save_encoder_cache(&path, &legacy_entry);
        assert_eq!(load_encoder_cache(&path, &legacy_key), Some(legacy_entry));

        let new_key = CacheKey { devices: win_devices, ..legacy_key };
        assert_eq!(
            load_encoder_cache(&path, &new_key),
            None,
            "legacy Windows X264 cache must miss once NVENC/QSV candidates are enabled"
        );

        // `init_with_cache` must bypass the stale legacy X264 cache and attempt re-probing (failing on the
        // nonexistent ffmpeg binary and deleting the stale file instead of staying pinned to X264).
        let probe_err = Encoders::init_with_cache(
            Some(missing_ffmpeg.clone()),
            DEFAULT_QP,
            false,
            windows_candidates(),
            Some((path.clone(), new_key.clone())),
        )
        .await;
        assert!(probe_err.is_err(), "stale legacy Windows X264 cache must not short-circuit re-probing");
        assert!(!path.exists(), "failed re-probe must clear the stale cache file");

        // Once re-probed under the new Windows key, each Windows candidate round-trips as a zero-spawn cache hit
        // and generates portable HEVC transcode commands with the expected hardware decode flag.
        let expected_hits = [
            (Kind::Nvenc { hw_jpeg: true }, "NVENC", 0usize, true),
            (Kind::Nvenc { hw_jpeg: false }, "NVENC", 1usize, true),
            (Kind::Qsv, "QSV", 2usize, true),
            (Kind::X264, "x264", 3usize, false),
        ];
        for (kind, label, index, hw_decode) in expected_hits {
            let fresh = CachedEncoder { key: new_key.clone(), kind, kicks: 0, software: false };
            save_encoder_cache(&path, &fresh);
            let enc = Encoders::init_with_cache(
                Some(missing_ffmpeg.clone()),
                DEFAULT_QP,
                false,
                windows_candidates(),
                Some((path.clone(), new_key.clone())),
            )
            .await
            .expect("fresh Windows cache entry must load without spawning ffmpeg");
            assert_eq!(enc.label(), Some(label));
            let cmd = enc.hevc_command_for(Some((430.0, 932.0)), DEFAULT_QP, false, true).unwrap();
            assert_eq!(cmd.label, label);
            assert_eq!(cmd.encoder, Some(index));
            assert!(!cmd.stand_in);
            assert_eq!(cmd.hw_decode, hw_decode);
            assert!(cmd.args.iter().all(|a| !a.contains("/dev/") && !a.contains("vaapi")), "{:?}", cmd.args);
        }
    }

    #[tokio::test]
    async fn windows_candidates_reprobe_and_fallback_with_local_ffmpeg() {
        let mut found = None;
        for p in ictl_protocol::ffmpeg_paths() {
            if let Some(v) = version_line(&p).await {
                found = Some((p, v));
                break;
            }
        }
        let Some((ffmpeg, ffmpeg_version)) = found else {
            skip_or_fail_ffmpeg("no ffmpeg here");
            return;
        };
        let old = is_old(&ffmpeg_version);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENCODER_CACHE_FILE);

        // Seed a legacy Windows X264 cache entry matching the local ffmpeg path/version.
        let legacy_key = CacheKey {
            schema: ENCODER_CACHE_SCHEMA,
            codec_env: "auto".into(),
            qp: DEFAULT_QP,
            ffmpeg_path: Some(ffmpeg.to_string_lossy().into_owned()),
            ffmpeg_version: Some(ffmpeg_version.clone()),
            devices: vec!["windows:x86_64".into()],
        };
        save_encoder_cache(
            &path,
            &CachedEncoder { key: legacy_key.clone(), kind: Kind::X264, kicks: MAX_KICKS, software: false },
        );

        let new_key = CacheKey { devices: non_linux_cache_devices("windows", "x86_64"), ..legacy_key };
        let enc = match Encoders::init_with_cache(
            Some(ffmpeg.clone()),
            DEFAULT_QP,
            old,
            windows_candidates(),
            Some((path.clone(), new_key.clone())),
        )
        .await
        {
            Ok(enc) => enc,
            Err(m) => {
                skip_or_fail_ffmpeg(format!("no working H.264 encoder in local ffmpeg ({m})"));
                return;
            }
        };

        // Re-probing must pick a working candidate (falling back cleanly to x264 when NVENC/QSV are absent)
        // and rewrite video-encoder.json under the new Windows fingerprint.
        let saved = load_encoder_cache(&path, &new_key).expect("re-probed encoder must be saved under new Windows key");
        assert!(windows_candidates().contains(&saved.kind), "unexpected saved kind {:?}", saved.kind);
        assert_eq!(enc.label(), Some(saved.kind.label()));

        // A follow-up load with a nonexistent ffmpeg path must hit the rewritten cache without spawning ffmpeg.
        let cached = Encoders::init_with_cache(
            Some(dir.path().join("must-not-spawn-ffmpeg")),
            DEFAULT_QP,
            old,
            windows_candidates(),
            Some((path.clone(), new_key)),
        )
        .await
        .expect("rewritten Windows cache must be reused directly");
        assert_eq!(cached.label(), Some(saved.kind.label()));
    }
}
