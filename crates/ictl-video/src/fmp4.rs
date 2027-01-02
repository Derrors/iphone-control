//! Pure-Rust fragmented MP4 (fMP4 / ISO BMFF) muxer for Annex-B HEVC screen streams.
//!
//! Produces standard ISO/IEC 14496-12 + ISO/IEC 14496-15 (`hvc1` + `hvcC`) fragmented MP4 files
//! (`ftyp` + `moov` + repeated `moof`/`mdat` fragments) directly from the Annex-B HEVC keyframes
//! and delta frames emitted by `Request::ScreenStream`, with zero external `ffmpeg` dependency.

use std::fmt;
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// Media timescale used for `mvhd`, `mdhd`, `tfdt`, and `trun` sample durations (90 kHz, MPEG standard).
pub const TIMESCALE: u32 = 90_000;
/// Default duration for a single/tail frame when no next-frame interval has been observed (60 fps = 1500 ticks).
pub const DEFAULT_FRAME_DURATION: u32 = 1_500;
/// Minimum clamped duration for a sample (1 tick @ 90 kHz).
const MIN_FRAME_DURATION: u32 = 1;
/// Maximum clamped inter-frame duration (10 s @ 90 kHz) to prevent overflow on long still-screen gaps.
const MAX_FRAME_DURATION: u32 = 900_000;
/// Maximum duration used when estimating the trailing frame's duration in [`HevcFmp4Writer::finish`] (1 s @ 90 kHz).
const MAX_TAIL_FRAME_DURATION: u32 = TIMESCALE;
/// Flush a fragment once buffered duration reaches 1 second (or earlier when a new keyframe arrives).
const FRAGMENT_TARGET_TICKS: u64 = TIMESCALE as u64;
/// Flush a fragment once this many frames are ready, bounding memory even on bursts of identical-timestamp frames.
const MAX_FRAGMENT_FRAMES: usize = 120;
/// Maximum coded width/height supported by ISO BMFF VisualSampleEntry (`u16`) and signed 16.16 `tkhd` matrix.
const MAX_DIMENSION: u32 = i16::MAX as u32;

const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PPS: u8 = 34;
const NAL_AUD: u8 = 35;

/// Sample flags for a sync (keyframe) sample in `trun` (`sample_depends_on = 2`, non-sync = 0).
const SAMPLE_FLAGS_SYNC: u32 = 0x0200_0000;
/// Sample flags for a non-sync (delta) sample in `trun` (`sample_depends_on = 1`, `sample_is_non_sync_sample = 1`).
const SAMPLE_FLAGS_NON_SYNC: u32 = 0x0101_0000;

/// Errors produced while parsing HEVC parameter sets or muxing fragmented MP4 output.
#[derive(Debug)]
pub enum Fmp4Error {
    /// Missing or malformed VPS / SPS / PPS parameter sets.
    InvalidParameterSet(String),
    /// Frame contained no VCL/SEI payload NAL units after stripping parameter sets.
    EmptySample,
    /// A NAL unit or fragment exceeded ISO BMFF 32-bit length limits.
    FrameTooLarge(usize),
    /// A subsequent keyframe carried different VPS/SPS/PPS parameters than the stream header (`hvcC`).
    ///
    /// All prior buffered frames have already been flushed to the underlying writer so the file up to
    /// the change point remains complete and playable.
    ConfigChanged,
    /// Writer was already finalized via [`HevcFmp4Writer::finish`], [`HevcFmp4Writer::flush_all_pending`],
    /// or a prior [`Self::ConfigChanged`].
    AlreadyFinished,
    /// Underlying I/O error writing to the output sink.
    Io(io::Error),
}

impl fmt::Display for Fmp4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParameterSet(msg) => write!(f, "invalid HEVC parameter set: {msg}"),
            Self::EmptySample => write!(f, "HEVC frame contained no decodable sample NAL units"),
            Self::FrameTooLarge(len) => write!(f, "HEVC frame or fragment too large for ISO BMFF: {len} bytes"),
            Self::ConfigChanged => write!(f, "HEVC stream parameter sets (VPS/SPS/PPS) changed mid-recording"),
            Self::AlreadyFinished => write!(f, "fMP4 writer is already finished"),
            Self::Io(e) => write!(f, "fMP4 write error: {e}"),
        }
    }
}

impl std::error::Error for Fmp4Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Fmp4Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Parsed metadata extracted from an ITU-T H.265 Sequence Parameter Set (SPS, NAL unit type 33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    /// Raw 12-byte `profile_tier_level` general prefix (`space/tier/idc`, 32-bit compat, 48-bit constraints, `level_idc`).
    pub general_ptl: [u8; 12],
    /// `sps_max_sub_layers_minus1` (`0..=6`).
    pub max_sub_layers_minus1: u8,
    /// `sps_temporal_id_nesting_flag`.
    pub temporal_id_nesting: bool,
    /// `chroma_format_idc` (`0..=3`).
    pub chroma_format_idc: u8,
    /// `separate_colour_plane_flag` (only meaningful when `chroma_format_idc == 3`).
    pub separate_colour_plane: bool,
    /// Coded width before conformance window cropping (`pic_width_in_luma_samples`).
    pub coded_width: u32,
    /// Coded height before conformance window cropping (`pic_height_in_luma_samples`).
    pub coded_height: u32,
    /// Display width after conformance window cropping (`> 0`).
    pub display_width: u16,
    /// Display height after conformance window cropping (`> 0`).
    pub display_height: u16,
    /// `bit_depth_luma_minus8` (`0..=6`).
    pub bit_depth_luma_minus8: u8,
    /// `bit_depth_chroma_minus8` (`0..=6`).
    pub bit_depth_chroma_minus8: u8,
}

/// Complete HEVC decoder configuration extracted from an Annex-B keyframe (VPS + SPS + PPS + parsed SPS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcConfig {
    /// Raw VPS NAL unit (type 32, without Annex-B start code).
    pub vps: Vec<u8>,
    /// Raw SPS NAL unit (type 33, without Annex-B start code).
    pub sps: Vec<u8>,
    /// Raw PPS NAL unit (type 34, without Annex-B start code).
    pub pps: Vec<u8>,
    /// Parsed SPS fields used to build `hvcC`, `stsd`, and `tkhd`.
    pub sps_info: SpsInfo,
}

/// Summary returned when [`HevcFmp4Writer::finish`] completes cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4Summary {
    /// Total frames written into fragments.
    pub frames: u64,
    /// Total `moof`+`mdat` fragments written.
    pub fragments: u64,
    /// Total media duration in 90 kHz ticks.
    pub duration_ticks: u64,
    /// Total bytes written (including `ftyp` + `moov` + all fragments).
    pub bytes_written: u64,
}

impl Fmp4Summary {
    /// Total media duration as a [`Duration`].
    pub fn duration(&self) -> Duration {
        let timescale = u64::from(TIMESCALE);
        let nanos = (self.duration_ticks % timescale) * 1_000_000_000 / timescale;
        Duration::new(self.duration_ticks / timescale, nanos as u32)
    }
}

/// Splits an Annex-B byte stream into individual raw NAL units (excluding 3-byte `00 00 01` and
/// 4-byte `00 00 00 01` start codes).
pub fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut markers: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                markers.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                markers.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(markers.len());
    for (idx, &(_, payload_start)) in markers.iter().enumerate() {
        let end = markers.get(idx + 1).map_or(data.len(), |&(sc_start, _)| sc_start);
        if payload_start < end {
            out.push(&data[payload_start..end]);
        }
    }
    out
}

/// Returns the 6-bit HEVC `nal_unit_type` of a raw NAL unit (without Annex-B start code).
#[inline]
pub fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 {
        return None;
    }
    Some((nal[0] >> 1) & 0x3f)
}

/// Raw HEVC parameter set NAL units (without Annex-B start codes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcParameterSets {
    /// Raw VPS NAL unit (type 32).
    pub vps: Vec<u8>,
    /// Raw SPS NAL unit (type 33).
    pub sps: Vec<u8>,
    /// Raw PPS NAL unit (type 34).
    pub pps: Vec<u8>,
}

/// Extracts raw VPS, SPS, and PPS NAL units (without start codes) from an Annex-B HEVC frame.
pub fn extract_parameter_sets(annexb: &[u8]) -> Result<HevcParameterSets, Fmp4Error> {
    let mut vps: Option<&[u8]> = None;
    let mut sps: Option<&[u8]> = None;
    let mut pps: Option<&[u8]> = None;
    for nal in split_annexb_nals(annexb) {
        match hevc_nal_type(nal) {
            Some(NAL_VPS) if vps.is_none() => vps = Some(nal),
            Some(NAL_SPS) if sps.is_none() => sps = Some(nal),
            Some(NAL_PPS) if pps.is_none() => pps = Some(nal),
            _ => {}
        }
    }
    let vps = vps.ok_or_else(|| Fmp4Error::InvalidParameterSet("missing VPS (NAL 32)".into()))?;
    let sps = sps.ok_or_else(|| Fmp4Error::InvalidParameterSet("missing SPS (NAL 33)".into()))?;
    let pps = pps.ok_or_else(|| Fmp4Error::InvalidParameterSet("missing PPS (NAL 34)".into()))?;
    for (name, bytes) in [("VPS", vps), ("SPS", sps), ("PPS", pps)] {
        if bytes.len() > usize::from(u16::MAX) {
            return Err(Fmp4Error::InvalidParameterSet(format!("{name} exceeds 65535 bytes")));
        }
    }
    Ok(HevcParameterSets { vps: vps.to_vec(), sps: sps.to_vec(), pps: pps.to_vec() })
}

/// True when the first VPS, SPS, or PPS NAL unit present in `annexb` differs from `config`.
///
/// Matches [`extract_parameter_sets`], which stores the first NAL of each parameter-set type into `hvcC`, so a frame
/// carrying a secondary PPS (e.g. PPS 0 + PPS 1) does not spuriously trigger `ConfigChanged` against its own `hvcC`.
fn has_changed_parameter_sets(annexb: &[u8], config: &HevcConfig) -> bool {
    let (mut seen_vps, mut seen_sps, mut seen_pps) = (false, false, false);
    for nal in split_annexb_nals(annexb) {
        match hevc_nal_type(nal) {
            Some(NAL_VPS) if !seen_vps => {
                seen_vps = true;
                if nal != config.vps.as_slice() {
                    return true;
                }
            }
            Some(NAL_SPS) if !seen_sps => {
                seen_sps = true;
                if nal != config.sps.as_slice() {
                    return true;
                }
            }
            Some(NAL_PPS) if !seen_pps => {
                seen_pps = true;
                if nal != config.pps.as_slice() {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Extracts [`HevcConfig`] (VPS, SPS, PPS, and parsed [`SpsInfo`]) from an Annex-B HEVC keyframe.
pub fn extract_hevc_config(annexb: &[u8]) -> Result<HevcConfig, Fmp4Error> {
    let HevcParameterSets { vps, sps, pps } = extract_parameter_sets(annexb)?;
    let sps_info = parse_hevc_sps(&sps)?;
    Ok(HevcConfig { vps, sps, pps, sps_info })
}

/// Removes H.265 emulation prevention bytes (`0x00 0x00 0x03`) from the payload after the 2-byte NAL header.
fn strip_epb(nal: &[u8]) -> Result<Vec<u8>, Fmp4Error> {
    let payload =
        nal.get(2..).ok_or_else(|| Fmp4Error::InvalidParameterSet("NAL shorter than 2-byte header".into()))?;
    let mut rbsp = Vec::with_capacity(payload.len());
    let mut zeros = 0usize;
    for &b in payload {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }
    Ok(rbsp)
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u8, Fmp4Error> {
        let byte_idx = self.bit_pos / 8;
        let bit_offset = 7 - (self.bit_pos % 8);
        let &byte =
            self.data.get(byte_idx).ok_or_else(|| Fmp4Error::InvalidParameterSet("truncated SPS RBSP".into()))?;
        self.bit_pos += 1;
        Ok((byte >> bit_offset) & 1)
    }

    fn read_bits(&mut self, n: usize) -> Result<u32, Fmp4Error> {
        debug_assert!(n <= 32);
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Ok(val)
    }

    fn skip_bits(&mut self, n: usize) -> Result<(), Fmp4Error> {
        let next = self
            .bit_pos
            .checked_add(n)
            .ok_or_else(|| Fmp4Error::InvalidParameterSet("bit position overflow in SPS".into()))?;
        if next > self.data.len().saturating_mul(8) {
            return Err(Fmp4Error::InvalidParameterSet("truncated SPS RBSP".into()));
        }
        self.bit_pos = next;
        Ok(())
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> Result<(), Fmp4Error> {
        for slot in out.iter_mut() {
            *slot = self.read_bits(8)? as u8;
        }
        Ok(())
    }

    /// Reads an unsigned Exp-Golomb coded integer `ue(v)` with overflow protection.
    fn read_ue(&mut self) -> Result<u32, Fmp4Error> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Fmp4Error::InvalidParameterSet("Exp-Golomb overflow in SPS".into()));
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = u64::from(self.read_bits(zeros)?);
        let value = ((1u64 << zeros) - 1) + suffix;
        u32::try_from(value).map_err(|_| Fmp4Error::InvalidParameterSet("Exp-Golomb value exceeds u32".into()))
    }
}

/// Parses an ITU-T H.265 SPS NAL unit (raw NAL without Annex-B start code, type 33),
/// properly skipping sub-layer `profile_tier_level` fields and applying conformance window cropping.
pub fn parse_hevc_sps(sps_nal: &[u8]) -> Result<SpsInfo, Fmp4Error> {
    if hevc_nal_type(sps_nal) != Some(NAL_SPS) {
        return Err(Fmp4Error::InvalidParameterSet("expected SPS NAL unit type 33".into()));
    }
    let rbsp = strip_epb(sps_nal)?;
    let mut br = BitReader::new(&rbsp);

    let _sps_video_parameter_set_id = br.read_bits(4)?;
    let max_sub_layers_minus1 = br.read_bits(3)? as u8;
    if max_sub_layers_minus1 > 6 {
        return Err(Fmp4Error::InvalidParameterSet(format!(
            "sps_max_sub_layers_minus1 out of range: {max_sub_layers_minus1}"
        )));
    }
    let temporal_id_nesting = br.read_bit()? != 0;

    // profile_tier_level(1, max_sub_layers_minus1) per ITU-T H.265 §7.3.3.
    let mut general_ptl = [0u8; 12];
    br.read_bytes(&mut general_ptl)?;

    let sub_layers = usize::from(max_sub_layers_minus1);
    let mut sub_profile_present = [false; 6];
    let mut sub_level_present = [false; 6];
    for i in 0..sub_layers {
        sub_profile_present[i] = br.read_bit()? != 0;
        sub_level_present[i] = br.read_bit()? != 0;
    }
    if sub_layers > 0 {
        // reserved_zero_2bits[i] for i in max_sub_layers_minus1..8
        br.skip_bits(2 * (8 - sub_layers))?;
    }
    for i in 0..sub_layers {
        if sub_profile_present[i] {
            // sub_layer_profile_space(2) + tier(1) + profile_idc(5) + compat(32) + constraints(48) = 88 bits
            br.skip_bits(88)?;
        }
        if sub_level_present[i] {
            br.skip_bits(8)?;
        }
    }

    let _sps_seq_parameter_set_id = br.read_ue()?;
    let chroma_format_idc_u32 = br.read_ue()?;
    if chroma_format_idc_u32 > 3 {
        return Err(Fmp4Error::InvalidParameterSet(format!("invalid chroma_format_idc: {chroma_format_idc_u32}")));
    }
    let chroma_format_idc = chroma_format_idc_u32 as u8;
    let separate_colour_plane = if chroma_format_idc == 3 { br.read_bit()? != 0 } else { false };

    let coded_width = br.read_ue()?;
    let coded_height = br.read_ue()?;
    if coded_width == 0 || coded_height == 0 {
        return Err(Fmp4Error::InvalidParameterSet(format!(
            "non-positive coded dimensions {coded_width}x{coded_height}"
        )));
    }

    let conformance_window_flag = br.read_bit()? != 0;
    let (crop_left, crop_right, crop_top, crop_bottom) = if conformance_window_flag {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    // ITU-T H.265 Table 6-1 SubWidthC / SubHeightC.
    let (sub_width_c, sub_height_c): (u32, u32) = if separate_colour_plane || chroma_format_idc == 0 {
        (1, 1)
    } else {
        match chroma_format_idc {
            1 => (2, 2),
            2 => (2, 1),
            3 => (1, 1),
            _ => unreachable!("checked <= 3"),
        }
    };

    let crop_x = crop_left
        .checked_add(crop_right)
        .and_then(|sum| sum.checked_mul(sub_width_c))
        .ok_or_else(|| Fmp4Error::InvalidParameterSet("horizontal conformance crop overflow".into()))?;
    let crop_y = crop_top
        .checked_add(crop_bottom)
        .and_then(|sum| sum.checked_mul(sub_height_c))
        .ok_or_else(|| Fmp4Error::InvalidParameterSet("vertical conformance crop overflow".into()))?;
    let display_w = coded_width.checked_sub(crop_x).filter(|&w| w > 0 && w <= MAX_DIMENSION).ok_or_else(|| {
        Fmp4Error::InvalidParameterSet(format!("invalid cropped width: coded={coded_width}, crop_x={crop_x}"))
    })?;
    let display_h = coded_height.checked_sub(crop_y).filter(|&h| h > 0 && h <= MAX_DIMENSION).ok_or_else(|| {
        Fmp4Error::InvalidParameterSet(format!("invalid cropped height: coded={coded_height}, crop_y={crop_y}"))
    })?;

    let bit_depth_luma_minus8 = br.read_ue()?;
    let bit_depth_chroma_minus8 = br.read_ue()?;
    if bit_depth_luma_minus8 > 6 || bit_depth_chroma_minus8 > 6 {
        return Err(Fmp4Error::InvalidParameterSet(format!(
            "bit_depth_minus8 out of range: luma={bit_depth_luma_minus8}, chroma={bit_depth_chroma_minus8}"
        )));
    }

    Ok(SpsInfo {
        general_ptl,
        max_sub_layers_minus1,
        temporal_id_nesting,
        chroma_format_idc,
        separate_colour_plane,
        coded_width,
        coded_height,
        display_width: display_w as u16,
        display_height: display_h as u16,
        bit_depth_luma_minus8: bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: bit_depth_chroma_minus8 as u8,
    })
}

/// Converts an Annex-B HEVC frame into a 4-byte length-prefixed ISO/IEC 14496-15 (`hvc1`) sample payload.
///
/// Strips out-of-band parameter sets (VPS=32, SPS=33, PPS=34) and access unit delimiters (AUD=35),
/// retaining VCL slices (`0..=31`) and SEI (`39`/`40`) NAL units.
pub fn annexb_to_length_prefixed(annexb: &[u8]) -> Result<Vec<u8>, Fmp4Error> {
    let mut out = Vec::with_capacity(annexb.len());
    for nal in split_annexb_nals(annexb) {
        let Some(nt) = hevc_nal_type(nal) else { continue };
        if matches!(nt, NAL_VPS | NAL_SPS | NAL_PPS | NAL_AUD) {
            continue;
        }
        let len = u32::try_from(nal.len()).map_err(|_| Fmp4Error::FrameTooLarge(nal.len()))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    if out.is_empty() {
        return Err(Fmp4Error::EmptySample);
    }
    Ok(out)
}

/// Computes the 3×3 ISO/IEC 14496-12 `tkhd` display transformation matrix for clockwise rotation
/// (`0`, `90`, `180`, or `270` degrees; any other angle normalizes mod 360 to the nearest 90° step or 0°).
///
/// Matrix entries are stored as 9 big-endian 32-bit integers `[a, b, u, c, d, v, tx, ty, w]`,
/// where `a, b, c, d, tx, ty` are 16.16 fixed-point and `u, v, w` are 2.30 fixed-point.
pub fn rotation_matrix(rotation_deg: u32, display_width: u16, display_height: u16) -> [u32; 9] {
    const ONE: u32 = 0x0001_0000;
    const NEG_ONE: u32 = (-0x0001_0000_i32) as u32; // 0xFFFF_0000
    const W_FIXED: u32 = 0x4000_0000;
    let w_fp = u32::from(display_width) << 16;
    let h_fp = u32::from(display_height) << 16;
    match rotation_deg % 360 {
        90 => [0, ONE, 0, NEG_ONE, 0, 0, h_fp, 0, W_FIXED],
        180 => [NEG_ONE, 0, 0, 0, NEG_ONE, 0, w_fp, h_fp, W_FIXED],
        270 => [0, NEG_ONE, 0, ONE, 0, 0, 0, w_fp, W_FIXED],
        _ => [ONE, 0, 0, 0, ONE, 0, 0, 0, W_FIXED],
    }
}

struct PendingSample {
    data: Vec<u8>,
    key: bool,
    at: Instant,
}

struct ReadySample {
    data: Vec<u8>,
    duration: u32,
    key: bool,
}

/// Streaming pure-Rust HEVC fragmented MP4 (`ftyp` + `moov` + `moof`/`mdat`…) writer.
pub struct HevcFmp4Writer<W: Write> {
    writer: W,
    config: HevcConfig,
    pending_last: Option<PendingSample>,
    ready: Vec<ReadySample>,
    fragment_duration: u64,
    base_decode_time: u64,
    last_duration: u32,
    sequence_number: u32,
    frames: u64,
    fragments: u64,
    bytes_written: u64,
    finished: bool,
}

impl<W: Write> HevcFmp4Writer<W> {
    /// Creates a new writer and immediately emits the fMP4 initialization segment (`ftyp` + `moov`).
    pub fn new(mut writer: W, config: HevcConfig, rotation_deg: u32) -> Result<Self, Fmp4Error> {
        let init = build_init_segment(&config, rotation_deg)?;
        writer.write_all(&init)?;
        writer.flush()?;
        Ok(Self {
            writer,
            config,
            pending_last: None,
            ready: Vec::new(),
            fragment_duration: 0,
            base_decode_time: 0,
            last_duration: DEFAULT_FRAME_DURATION,
            sequence_number: 1,
            frames: 0,
            fragments: 0,
            bytes_written: init.len() as u64,
            finished: false,
        })
    }

    /// Returns the immutable HEVC configuration written into the `moov` header.
    pub fn config(&self) -> &HevcConfig {
        &self.config
    }

    /// Returns how many frames have been accepted so far (including the currently pending tail frame).
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Returns how many `moof`+`mdat` fragments have been flushed to the underlying writer so far.
    pub fn fragments(&self) -> u64 {
        self.fragments
    }

    /// Appends one Annex-B HEVC frame timestamped at `at`.
    ///
    /// Returns [`Fmp4Error::AlreadyFinished`] if the writer has already been finalized.
    /// If the frame's first VPS, SPS, or PPS differs from the initialization header's `hvcC`, all prior
    /// buffered frames are cleanly flushed to disk first and [`Fmp4Error::ConfigChanged`] is returned.
    pub fn push_frame(&mut self, annexb: &[u8], key: bool, at: Instant) -> Result<(), Fmp4Error> {
        if self.finished {
            return Err(Fmp4Error::AlreadyFinished);
        }
        if key {
            extract_parameter_sets(annexb)?;
        }
        if has_changed_parameter_sets(annexb, &self.config) {
            self.flush_all_pending()?;
            return Err(Fmp4Error::ConfigChanged);
        }
        let payload = annexb_to_length_prefixed(annexb)?;

        if let Some(prev) = self.pending_last.take() {
            let delta = duration_to_ticks(at.saturating_duration_since(prev.at));
            self.last_duration = delta.clamp(MIN_FRAME_DURATION, MAX_TAIL_FRAME_DURATION);
            self.ready.push(ReadySample { data: prev.data, duration: delta, key: prev.key });
            self.fragment_duration = self.fragment_duration.saturating_add(u64::from(delta));

            if !self.ready.is_empty()
                && (key || self.fragment_duration >= FRAGMENT_TARGET_TICKS || self.ready.len() >= MAX_FRAGMENT_FRAMES)
            {
                self.flush_ready_fragment()?;
            }
        }

        self.pending_last = Some(PendingSample { data: payload, key, at });
        self.frames += 1;
        Ok(())
    }

    /// Flushes any remaining buffered frames as a final `moof`+`mdat` fragment, flushes the underlying
    /// writer, and returns the writer plus recording summary.
    pub fn finish(mut self) -> Result<(W, Fmp4Summary), Fmp4Error> {
        self.flush_all_pending()?;
        let summary = Fmp4Summary {
            frames: self.frames,
            fragments: self.fragments,
            duration_ticks: self.base_decode_time,
            bytes_written: self.bytes_written,
        };
        Ok((self.writer, summary))
    }

    /// Flushes any pending tail frame and buffered fragment without consuming the writer (used on
    /// `ConfigChanged` and inside [`Self::finish`]).
    pub fn flush_all_pending(&mut self) -> Result<(), Fmp4Error> {
        if self.finished {
            return Ok(());
        }
        if let Some(last) = self.pending_last.take() {
            let dur = self.last_duration.clamp(MIN_FRAME_DURATION, MAX_TAIL_FRAME_DURATION);
            self.ready.push(ReadySample { data: last.data, duration: dur, key: last.key });
            self.fragment_duration = self.fragment_duration.saturating_add(u64::from(dur));
        }
        if !self.ready.is_empty() {
            self.flush_ready_fragment()?;
        } else {
            self.writer.flush()?;
        }
        self.finished = true;
        Ok(())
    }

    /// Consumes the writer and returns the inner writer without writing any additional data
    /// (for calling `sync_all()` after [`Fmp4Error::ConfigChanged`]).
    pub fn into_inner(self) -> (W, Fmp4Summary) {
        let summary = Fmp4Summary {
            frames: self.frames,
            fragments: self.fragments,
            duration_ticks: self.base_decode_time,
            bytes_written: self.bytes_written,
        };
        (self.writer, summary)
    }

    fn flush_ready_fragment(&mut self) -> Result<(), Fmp4Error> {
        if self.ready.is_empty() {
            return Ok(());
        }
        let samples = std::mem::take(&mut self.ready);
        let frag_dur = std::mem::take(&mut self.fragment_duration);

        let payload_len: usize = samples
            .iter()
            .try_fold(0usize, |acc, s| acc.checked_add(s.data.len()))
            .ok_or(Fmp4Error::FrameTooLarge(usize::MAX))?;
        let mdat_size = u32::try_from(payload_len.checked_add(8).ok_or(Fmp4Error::FrameTooLarge(payload_len))?)
            .map_err(|_| Fmp4Error::FrameTooLarge(payload_len))?;

        let moof = build_moof(self.sequence_number, self.base_decode_time, &samples)?;
        self.writer.write_all(&moof)?;
        self.writer.write_all(&mdat_size.to_be_bytes())?;
        self.writer.write_all(b"mdat")?;
        for s in &samples {
            self.writer.write_all(&s.data)?;
        }
        self.writer.flush()?;

        self.bytes_written = self.bytes_written.saturating_add((moof.len() + 8 + payload_len) as u64);
        self.base_decode_time = self.base_decode_time.saturating_add(frag_dur);
        self.sequence_number = self.sequence_number.wrapping_add(1);
        self.fragments += 1;
        Ok(())
    }
}

fn duration_to_ticks(d: Duration) -> u32 {
    let ticks = d.as_nanos().saturating_mul(u128::from(TIMESCALE)) / 1_000_000_000;
    ticks.clamp(u128::from(MIN_FRAME_DURATION), u128::from(MAX_FRAME_DURATION)) as u32
}

fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(kind);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn write_full_box(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    write_box(out, kind, |b| {
        b.push(version);
        b.extend_from_slice(&flags.to_be_bytes()[1..4]);
        body(b);
    });
}

fn build_init_segment(config: &HevcConfig, rotation_deg: u32) -> Result<Vec<u8>, Fmp4Error> {
    let mut out = Vec::with_capacity(1024);

    // ftyp: iso5 major brand + iso5/iso6/mp41/hvc1 compatible brands.
    write_box(&mut out, b"ftyp", |b| {
        b.extend_from_slice(b"iso5");
        b.extend_from_slice(&512u32.to_be_bytes());
        b.extend_from_slice(b"iso5");
        b.extend_from_slice(b"iso6");
        b.extend_from_slice(b"mp41");
        b.extend_from_slice(b"hvc1");
    });

    let w = config.sps_info.display_width;
    let h = config.sps_info.display_height;
    let matrix = rotation_matrix(rotation_deg, w, h);
    let hvcc = build_hvcc(config)?;

    write_box(&mut out, b"moov", |moov| {
        // mvhd (v0)
        write_full_box(moov, b"mvhd", 0, 0, |b| {
            b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
            b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
            b.extend_from_slice(&TIMESCALE.to_be_bytes());
            b.extend_from_slice(&0u32.to_be_bytes()); // duration (fragmented)
            b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
            b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
            b.extend_from_slice(&[0u8; 10]); // reserved
            for v in rotation_matrix(0, w, h) {
                b.extend_from_slice(&v.to_be_bytes());
            }
            b.extend_from_slice(&[0u8; 24]); // pre_defined
            b.extend_from_slice(&2u32.to_be_bytes()); // next_track_id
        });

        // trak
        write_box(moov, b"trak", |trak| {
            // tkhd (v0, flags = track_enabled | track_in_movie = 0x03)
            write_full_box(trak, b"tkhd", 0, 0x00_0003, |b| {
                b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
                b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
                b.extend_from_slice(&1u32.to_be_bytes()); // track_id
                b.extend_from_slice(&0u32.to_be_bytes()); // reserved
                b.extend_from_slice(&0u32.to_be_bytes()); // duration
                b.extend_from_slice(&[0u8; 8]); // reserved[2]
                b.extend_from_slice(&0u16.to_be_bytes()); // layer
                b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
                b.extend_from_slice(&0u16.to_be_bytes()); // volume (video = 0)
                b.extend_from_slice(&0u16.to_be_bytes()); // reserved
                for v in matrix {
                    b.extend_from_slice(&v.to_be_bytes());
                }
                b.extend_from_slice(&(u32::from(w) << 16).to_be_bytes());
                b.extend_from_slice(&(u32::from(h) << 16).to_be_bytes());
            });

            // mdia
            write_box(trak, b"mdia", |mdia| {
                write_full_box(mdia, b"mdhd", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
                    b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
                    b.extend_from_slice(&TIMESCALE.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes()); // duration
                    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
                    b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
                });

                write_full_box(mdia, b"hdlr", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
                    b.extend_from_slice(b"vide");
                    b.extend_from_slice(&[0u8; 12]); // reserved[3]
                    b.extend_from_slice(b"VideoHandler\0");
                });

                write_box(mdia, b"minf", |minf| {
                    write_full_box(minf, b"vmhd", 0, 1, |b| {
                        b.extend_from_slice(&0u16.to_be_bytes()); // graphicsmode
                        b.extend_from_slice(&[0u8; 6]); // opcolor
                    });

                    write_box(minf, b"dinf", |dinf| {
                        write_full_box(dinf, b"dref", 0, 0, |dref| {
                            dref.extend_from_slice(&1u32.to_be_bytes());
                            write_full_box(dref, b"url ", 0, 1, |_| {});
                        });
                    });

                    write_box(minf, b"stbl", |stbl| {
                        write_full_box(stbl, b"stsd", 0, 0, |stsd| {
                            stsd.extend_from_slice(&1u32.to_be_bytes()); // entry_count
                            write_box(stsd, b"hvc1", |entry| {
                                entry.extend_from_slice(&[0u8; 6]); // reserved
                                entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
                                entry.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
                                entry.extend_from_slice(&w.to_be_bytes());
                                entry.extend_from_slice(&h.to_be_bytes());
                                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72dpi
                                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72dpi
                                entry.extend_from_slice(&0u32.to_be_bytes()); // reserved
                                entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
                                entry.extend_from_slice(&[0u8; 32]); // compressorname
                                entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24-bit
                                entry.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
                                entry.extend_from_slice(&hvcc);
                            });
                        });

                        // Empty sample tables required by ISO/IEC 14496-12 for fragmented tracks.
                        write_full_box(stbl, b"stts", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                        write_full_box(stbl, b"stsc", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                        write_full_box(stbl, b"stsz", 0, 0, |b| {
                            b.extend_from_slice(&0u32.to_be_bytes());
                            b.extend_from_slice(&0u32.to_be_bytes());
                        });
                        write_full_box(stbl, b"stco", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                    });
                });
            });
        });

        // mvex -> trex
        write_box(moov, b"mvex", |mvex| {
            write_full_box(mvex, b"trex", 0, 0, |b| {
                b.extend_from_slice(&1u32.to_be_bytes()); // track_id
                b.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
                b.extend_from_slice(&DEFAULT_FRAME_DURATION.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
                b.extend_from_slice(&SAMPLE_FLAGS_NON_SYNC.to_be_bytes());
            });
        });
    });

    Ok(out)
}

fn build_hvcc(config: &HevcConfig) -> Result<Vec<u8>, Fmp4Error> {
    let info = &config.sps_info;
    let arrays: [(u8, &[u8]); 3] = [(NAL_VPS, &config.vps), (NAL_SPS, &config.sps), (NAL_PPS, &config.pps)];
    for (nt, data) in arrays {
        if data.is_empty() || data.len() > usize::from(u16::MAX) {
            return Err(Fmp4Error::InvalidParameterSet(format!(
                "invalid parameter set NAL {nt} length {}",
                data.len()
            )));
        }
    }

    let mut out = Vec::with_capacity(64 + config.vps.len() + config.sps.len() + config.pps.len());
    write_box(&mut out, b"hvcC", |b| {
        b.push(1); // configurationVersion
        b.extend_from_slice(&info.general_ptl); // 12 bytes
        b.extend_from_slice(&0xF000u16.to_be_bytes()); // reserved(4)=1111 | min_spatial_segmentation_idc(12)=0
        b.push(0xFC); // reserved(6)=111111 | parallelismType(2)=0
        b.push(0xFC | (info.chroma_format_idc & 0x03));
        b.push(0xF8 | (info.bit_depth_luma_minus8 & 0x07));
        b.push(0xF8 | (info.bit_depth_chroma_minus8 & 0x07));
        b.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
        let num_temporal_layers = (info.max_sub_layers_minus1.saturating_add(1)) & 0x07;
        let nested = u8::from(info.temporal_id_nesting) & 0x01;
        b.push((num_temporal_layers << 3) | (nested << 2) | 0x03); // lengthSizeMinusOne = 3 (4 bytes)
        b.push(arrays.len() as u8);
        for (nal_type, nal) in arrays {
            b.push(0x80 | nal_type); // array_completeness = 1
            b.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
            b.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            b.extend_from_slice(nal);
        }
    });
    Ok(out)
}

fn build_moof(sequence_number: u32, base_decode_time: u64, samples: &[ReadySample]) -> Result<Vec<u8>, Fmp4Error> {
    let sample_count = u32::try_from(samples.len()).map_err(|_| Fmp4Error::FrameTooLarge(samples.len()))?;
    // Exact byte sizes:
    // moof(8) + mfhd(16) + traf(8) + tfhd(16) + tfdt_v1(20) + trun(20 + 12 * n) = 88 + 12 * n
    let moof_size = 88usize
        .checked_add(samples.len().checked_mul(12).ok_or(Fmp4Error::FrameTooLarge(samples.len()))?)
        .ok_or(Fmp4Error::FrameTooLarge(samples.len()))?;
    let data_offset = i32::try_from(moof_size.checked_add(8).ok_or(Fmp4Error::FrameTooLarge(moof_size))?)
        .map_err(|_| Fmp4Error::FrameTooLarge(moof_size))?;

    let mut out = Vec::with_capacity(moof_size);
    write_box(&mut out, b"moof", |moof| {
        write_full_box(moof, b"mfhd", 0, 0, |b| {
            b.extend_from_slice(&sequence_number.to_be_bytes());
        });
        write_box(moof, b"traf", |traf| {
            // tfhd: flags = 0x020000 (default-base-is-moof)
            write_full_box(traf, b"tfhd", 0, 0x02_0000, |b| {
                b.extend_from_slice(&1u32.to_be_bytes()); // track_id
            });
            // tfdt v1 (64-bit baseMediaDecodeTime)
            write_full_box(traf, b"tfdt", 1, 0, |b| {
                b.extend_from_slice(&base_decode_time.to_be_bytes());
            });
            // trun: flags = 0x000701 (data-offset | sample-duration | sample-size | sample-flags)
            write_full_box(traf, b"trun", 0, 0x00_0701, |b| {
                b.extend_from_slice(&sample_count.to_be_bytes());
                b.extend_from_slice(&data_offset.to_be_bytes());
                for s in samples {
                    b.extend_from_slice(&s.duration.to_be_bytes());
                    b.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
                    let flags = if s.key { SAMPLE_FLAGS_SYNC } else { SAMPLE_FLAGS_NON_SYNC };
                    b.extend_from_slice(&flags.to_be_bytes());
                }
            });
        });
    });
    debug_assert_eq!(out.len(), moof_size);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self { bytes: Vec::new(), cur: 0, used: 0 }
        }

        fn push_bit(&mut self, b: u8) {
            self.cur = (self.cur << 1) | (b & 1);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }

        fn push_bits(&mut self, val: u32, n: usize) {
            for i in (0..n).rev() {
                self.push_bit(((val >> i) & 1) as u8);
            }
        }

        fn push_ue(&mut self, val: u32) {
            let code_num = u64::from(val) + 1;
            let bits = (64 - code_num.leading_zeros()) as usize;
            for _ in 0..(bits - 1) {
                self.push_bit(0);
            }
            for i in (0..bits).rev() {
                self.push_bit(((code_num >> i) & 1) as u8);
            }
        }

        fn finish_rbsp(mut self) -> Vec<u8> {
            self.push_bit(1); // rbsp_stop_one_bit
            while self.used != 0 {
                self.push_bit(0);
            }
            // Insert emulation prevention bytes where needed.
            let mut nal_body = Vec::with_capacity(self.bytes.len() + 4);
            let mut zeros = 0usize;
            for b in self.bytes {
                if zeros >= 2 && b <= 3 {
                    nal_body.push(0x03);
                    zeros = 0;
                }
                nal_body.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            }
            nal_body
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn synthetic_sps(
        max_sub_layers_minus1: u8,
        sub_profile_flags: &[bool],
        sub_level_flags: &[bool],
        chroma_format_idc: u8,
        separate_colour_plane: bool,
        coded_w: u32,
        coded_h: u32,
        crop: Option<(u32, u32, u32, u32)>,
        bit_depth_luma_minus8: u32,
        bit_depth_chroma_minus8: u32,
    ) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.push_bits(0, 4); // vps_id
        bw.push_bits(u32::from(max_sub_layers_minus1), 3);
        bw.push_bit(1); // temporal_id_nesting
        // 12-byte general PTL (Main profile, level 5.0 = 150)
        let ptl = [0x01u8, 0x60, 0x00, 0x00, 0x00, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x00, 150];
        for b in ptl {
            bw.push_bits(u32::from(b), 8);
        }
        let sub = usize::from(max_sub_layers_minus1);
        for i in 0..sub {
            bw.push_bit(u8::from(sub_profile_flags[i]));
            bw.push_bit(u8::from(sub_level_flags[i]));
        }
        if sub > 0 {
            for _ in sub..8 {
                bw.push_bits(0, 2);
            }
        }
        for i in 0..sub {
            if sub_profile_flags[i] {
                for b in 0..11u32 {
                    bw.push_bits(0xA0 + b, 8);
                }
            }
            if sub_level_flags[i] {
                bw.push_bits(120, 8);
            }
        }
        bw.push_ue(0); // sps_id
        bw.push_ue(u32::from(chroma_format_idc));
        if chroma_format_idc == 3 {
            bw.push_bit(u8::from(separate_colour_plane));
        }
        bw.push_ue(coded_w);
        bw.push_ue(coded_h);
        if let Some((l, r, t, b)) = crop {
            bw.push_bit(1);
            bw.push_ue(l);
            bw.push_ue(r);
            bw.push_ue(t);
            bw.push_ue(b);
        } else {
            bw.push_bit(0);
        }
        bw.push_ue(bit_depth_luma_minus8);
        bw.push_ue(bit_depth_chroma_minus8);

        let mut nal = vec![(NAL_SPS << 1), 0x01];
        nal.extend_from_slice(&bw.finish_rbsp());
        nal
    }

    fn make_annexb_keyframe(sps: &[u8], slice_byte: u8) -> Vec<u8> {
        let mut out = Vec::new();
        // 4-byte start code + VPS (32)
        out.extend_from_slice(&[0, 0, 0, 1, NAL_VPS << 1, 0x01, 0x0c, 0x01, 0xff]);
        // 3-byte start code + SPS (33)
        out.extend_from_slice(&[0, 0, 1]);
        out.extend_from_slice(sps);
        // 4-byte start code + PPS (34)
        out.extend_from_slice(&[0, 0, 0, 1, NAL_PPS << 1, 0x01, 0xc1, 0x73]);
        // AUD (35) — must be stripped in mdat
        out.extend_from_slice(&[0, 0, 0, 1, NAL_AUD << 1, 0x01, 0x50]);
        // IDR_W_RADL (19)
        out.extend_from_slice(&[0, 0, 0, 1, 19 << 1, 0x01, slice_byte, 0xaa, 0xbb]);
        out
    }

    fn find_boxes(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
        let mut res = Vec::new();
        let mut pos = 0;
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && pos + size <= data.len(), "malformed box at {pos}: size={size}, len={}", data.len());
            let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            res.push((kind, pos, size));
            pos += size;
        }
        assert_eq!(pos, data.len(), "trailing unparsed bytes after boxes");
        res
    }

    #[test]
    fn parse_hevc_sps_handles_sublayers_crop_units_and_rejects_malformed() {
        // 1. iPhone 15 Pro Max / 16 Pro Max style 4:2:0 padded 1328x2896 -> cropped 1320x2868 (right=4, bottom=14 in 2x2 units).
        let sps_iphone = synthetic_sps(0, &[], &[], 1, false, 1328, 2896, Some((0, 4, 0, 14)), 0, 0);
        let info = parse_hevc_sps(&sps_iphone).unwrap();
        assert_eq!(info.coded_width, 1328);
        assert_eq!(info.coded_height, 2896);
        assert_eq!(info.display_width, 1320);
        assert_eq!(info.display_height, 2868);
        assert_eq!(info.chroma_format_idc, 1);
        assert_eq!(info.bit_depth_luma_minus8, 0);
        assert_eq!(info.bit_depth_chroma_minus8, 0);

        // 2. Non-zero sub-layers (max_sub_layers_minus1 = 3) with mixed profile/level flags + 10-bit 4:2:2 crop (SubWidthC=2, SubHeightC=1).
        let sps_sub = synthetic_sps(
            3,
            &[true, false, true],
            &[false, true, true],
            2,
            false,
            1920,
            1088,
            Some((1, 1, 0, 8)),
            2,
            2,
        );
        let info_sub = parse_hevc_sps(&sps_sub).unwrap();
        assert_eq!(info_sub.max_sub_layers_minus1, 3);
        assert_eq!(info_sub.display_width, 1916); // 1920 - (1+1)*2
        assert_eq!(info_sub.display_height, 1080); // 1088 - (0+8)*1
        assert_eq!(info_sub.bit_depth_luma_minus8, 2);
        assert_eq!(info_sub.bit_depth_chroma_minus8, 2);

        // 3. 4:4:4 with separate_colour_plane = true -> monochrome crop units (1, 1).
        let sps_444 = synthetic_sps(0, &[], &[], 3, true, 640, 480, Some((2, 2, 4, 4)), 0, 0);
        let info_444 = parse_hevc_sps(&sps_444).unwrap();
        assert_eq!(info_444.display_width, 636);
        assert_eq!(info_444.display_height, 472);

        // 4. Reject underflow / zero cropped dimensions / oversized crop.
        let sps_zero_w = synthetic_sps(0, &[], &[], 1, false, 64, 64, Some((16, 16, 0, 0)), 0, 0);
        assert!(matches!(parse_hevc_sps(&sps_zero_w), Err(Fmp4Error::InvalidParameterSet(_))));
        let sps_over_h = synthetic_sps(0, &[], &[], 1, false, 64, 64, Some((0, 0, 20, 20)), 0, 0);
        assert!(matches!(parse_hevc_sps(&sps_over_h), Err(Fmp4Error::InvalidParameterSet(_))));
        // Reject non-SPS NAL, truncated SPS, and invalid chroma_format_idc.
        assert!(parse_hevc_sps(&[NAL_VPS << 1, 0x01, 0x00]).is_err());
        assert!(parse_hevc_sps(&[NAL_SPS << 1, 0x01, 0x00, 0x01]).is_err());
    }

    #[test]
    fn fmp4_writer_structure_single_frame_multi_fragment_and_config_change() {
        let sps1 = synthetic_sps(0, &[], &[], 1, false, 1328, 2896, Some((0, 4, 0, 14)), 0, 0);
        let kf1 = make_annexb_keyframe(&sps1, 0x11);
        let delta = vec![0, 0, 0, 1, 1 << 1, 0x01, 0x22, 0x33, 0x44, 0x55];
        let cfg = extract_hevc_config(&kf1).unwrap();

        // 1. Single-frame recording produces valid ftyp + moov + moof + mdat with default duration.
        // Also verify pure-Rust rotation_matrix signs (kills M4), hvcC lengthSizeMinusOne == 3 (kills M6),
        // and NAL stripping in mdat / annexb_to_length_prefixed (kills M7) without requiring ffmpeg.
        assert_eq!(rotation_matrix(0, 1320, 2868), [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]);
        assert_eq!(
            rotation_matrix(90, 1320, 2868),
            [0, 0x0001_0000, 0, 0xFFFF_0000, 0, 0, 2868u32 << 16, 0, 0x4000_0000]
        );
        assert_eq!(
            rotation_matrix(180, 1320, 2868),
            [0xFFFF_0000, 0, 0, 0, 0xFFFF_0000, 0, 1320u32 << 16, 2868u32 << 16, 0x4000_0000]
        );
        assert_eq!(
            rotation_matrix(270, 1320, 2868),
            [0, 0xFFFF_0000, 0, 0x0001_0000, 0, 0, 0, 1320u32 << 16, 0x4000_0000]
        );

        // Verify annexb_to_length_prefixed strips VPS/SPS/PPS/AUD while preserving VCL + Prefix/Suffix SEI (M7).
        let mut kf_with_sei = kf1.clone();
        kf_with_sei.extend_from_slice(&[0, 0, 0, 1, 39 << 1, 0x01, 0xde, 0xad]); // Prefix SEI (39)
        kf_with_sei.extend_from_slice(&[0, 0, 0, 1, 40 << 1, 0x01, 0xbe, 0xef]); // Suffix SEI (40)
        let hvcc_sample = annexb_to_length_prefixed(&kf_with_sei).unwrap();
        let mut parsed_nals: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut off = 0usize;
        while off < hvcc_sample.len() {
            let len = u32::from_be_bytes(hvcc_sample[off..off + 4].try_into().unwrap()) as usize;
            off += 4;
            let nal = &hvcc_sample[off..off + len];
            parsed_nals.push((hevc_nal_type(nal).unwrap(), nal.to_vec()));
            off += len;
        }
        assert_eq!(off, hvcc_sample.len());
        assert_eq!(
            parsed_nals.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![19, 39, 40],
            "VPS/SPS/PPS/AUD must be stripped while VCL and SEI NALs stay intact"
        );
        assert_eq!(parsed_nals[0].1, vec![19 << 1, 0x01, 0x11, 0xaa, 0xbb]);
        assert_eq!(parsed_nals[1].1, vec![39 << 1, 0x01, 0xde, 0xad]);
        assert_eq!(parsed_nals[2].1, vec![40 << 1, 0x01, 0xbe, 0xef]);

        let t0 = Instant::now();
        let mut w1 = HevcFmp4Writer::new(Vec::new(), cfg.clone(), 90).unwrap();
        w1.push_frame(&kf_with_sei, true, t0).unwrap();
        let (buf1, sum1) = w1.finish().unwrap();
        assert_eq!(sum1.frames, 1);
        assert_eq!(sum1.fragments, 1);
        assert_eq!(sum1.duration_ticks, u64::from(DEFAULT_FRAME_DURATION));
        let top = find_boxes(&buf1);
        assert_eq!(top.iter().map(|b| &b.0).collect::<Vec<_>>(), vec![b"ftyp", b"moov", b"moof", b"mdat"]);

        // Verify tkhd 90° CW matrix inside moov (M4).
        let tkhd_tag = buf1.windows(4).position(|w| w == b"tkhd").expect("tkhd present");
        let tkhd_matrix: [u32; 9] = std::array::from_fn(|i| {
            let p = tkhd_tag + 44 + i * 4;
            u32::from_be_bytes(buf1[p..p + 4].try_into().unwrap())
        });
        assert_eq!(tkhd_matrix, rotation_matrix(90, 1320, 2868), "tkhd must embed exact 90° CW matrix");

        // Verify hvcC box configurationVersion == 1, lengthSizeMinusOne == 3, numOfArrays == 3 (M6).
        let hvcc_tag = buf1.windows(4).position(|w| w == b"hvcC").expect("hvcC present");
        let hvcc_size = u32::from_be_bytes(buf1[hvcc_tag - 4..hvcc_tag].try_into().unwrap()) as usize;
        let hvcc_body = &buf1[hvcc_tag + 4..hvcc_tag - 4 + hvcc_size];
        assert_eq!(hvcc_body[0], 1, "hvcC configurationVersion must be 1");
        assert_eq!(hvcc_body[21] & 0x03, 3, "hvcC lengthSizeMinusOne must be 3 (4-byte length prefix)");
        assert_eq!(hvcc_body[22], 3, "hvcC numOfArrays must be 3 (VPS/SPS/PPS)");

        // Verify mdat payload matches the stripped length-prefixed sample (M7).
        let (_, mdat_pos, mdat_size) = top[3];
        assert_eq!(&buf1[mdat_pos + 8..mdat_pos + mdat_size], hvcc_sample.as_slice());

        // Verify trun data_offset == moof_size + 8.
        let (_, moof_pos, moof_size) = top[2];
        let trun_pos = moof_pos + 8 + 16 + 8 + 16 + 20;
        assert_eq!(&buf1[trun_pos + 4..trun_pos + 8], b"trun");
        let data_offset = i32::from_be_bytes(buf1[trun_pos + 16..trun_pos + 20].try_into().unwrap());
        assert_eq!(data_offset, (moof_size + 8) as i32);
        // Verify sample flags are sync (0x02000000).
        let flags = u32::from_be_bytes(buf1[trun_pos + 28..trun_pos + 32].try_into().unwrap());
        assert_eq!(flags, SAMPLE_FLAGS_SYNC);

        // 2. Multi-fragment + mid-stream SPS change cleanly flushes prior frames and returns ConfigChanged,
        //    and any subsequent push_frame returns AlreadyFinished without mutating state (Must-Fix #3a).
        let mut w2 = HevcFmp4Writer::new(Vec::new(), cfg.clone(), 0).unwrap();
        w2.push_frame(&kf1, true, t0).unwrap();
        w2.push_frame(&delta, false, t0 + Duration::from_millis(33)).unwrap();
        // New keyframe with identical SPS starts fragment 2 seamlessly.
        w2.push_frame(&kf1, true, t0 + Duration::from_millis(66)).unwrap();
        assert_eq!(w2.fragments(), 1);
        // New keyframe with DIFFERENT SPS must flush fragment 2 first and return ConfigChanged.
        let sps2 = synthetic_sps(0, &[], &[], 1, false, 640, 480, None, 0, 0);
        let kf2 = make_annexb_keyframe(&sps2, 0x99);
        let err = w2.push_frame(&kf2, true, t0 + Duration::from_millis(100)).unwrap_err();
        assert!(matches!(err, Fmp4Error::ConfigChanged));
        assert!(
            matches!(w2.push_frame(&delta, false, t0 + Duration::from_millis(133)), Err(Fmp4Error::AlreadyFinished)),
            "push_frame after ConfigChanged must return AlreadyFinished"
        );
        let (buf2, sum2) = w2.into_inner();
        assert_eq!(sum2.frames, 3);
        assert_eq!(sum2.fragments, 2);
        let top2 = find_boxes(&buf2);
        assert_eq!(
            top2.iter().map(|b| &b.0).collect::<Vec<_>>(),
            vec![b"ftyp", b"moov", b"moof", b"mdat", b"moof", b"mdat"]
        );

        // 3. Burst of identical-timestamp delta frames flushes at MAX_FRAGMENT_FRAMES (120) to bound memory
        //    even when total ticks << FRAGMENT_TARGET_TICKS (Must-Fix #3b), and push after flush_all_pending fails.
        let mut w3 = HevcFmp4Writer::new(Vec::new(), cfg, 0).unwrap();
        w3.push_frame(&kf1, true, t0).unwrap();
        for _ in 0..250 {
            w3.push_frame(&delta, false, t0).unwrap();
        }
        assert!(
            w3.fragments() >= 2,
            "251 same-timestamp frames must flush at MAX_FRAGMENT_FRAMES=120 boundaries, got {} fragments",
            w3.fragments()
        );
        w3.flush_all_pending().unwrap();
        assert!(
            matches!(w3.push_frame(&delta, false, t0), Err(Fmp4Error::AlreadyFinished)),
            "push_frame after flush_all_pending must return AlreadyFinished"
        );
        let (buf3, sum3) = w3.finish().unwrap();
        assert_eq!(sum3.frames, 251);
        assert_eq!(sum3.fragments, 3);
        assert_eq!(find_boxes(&buf3).len(), 2 + 3 * 2);
    }

    #[test]
    fn fmp4_real_hevc_ffmpeg_decode_and_rotation_matrix_verification() {
        use std::process::Command;

        // Skip cleanly on minimal CI hosts that don't have ffmpeg/ffprobe installed.
        if Command::new("ffmpeg").arg("-version").output().is_err()
            || Command::new("ffprobe").arg("-version").output().is_err()
        {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let raw_hevc = dir.path().join("sample.h265");
        // Generate a real 12-frame Annex-B HEVC stream (160x320 portrait, black with a bright red top bar y=0..80)
        // so we can verify both lossless decoding and exact physical clockwise rotation across 0/90/180/270.
        let encoded = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x320:r=30:d=0.4,drawbox=x=0:y=0:w=160:h=80:color=red:t=fill",
                "-c:v",
                "libx265",
                "-x265-params",
                "keyint=6:min-keyint=6:bframes=0:repeat-headers=1:log-level=error",
                "-f",
                "hevc",
            ])
            .arg(&raw_hevc)
            .output()
            .unwrap();
        if !encoded.status.success() {
            // Skip if host ffmpeg lacks libx265.
            return;
        }
        let bitstream = std::fs::read(&raw_hevc).unwrap();
        // Split Annex-B stream into access units at each VPS or VCL frame start (here repeat-headers=1 puts VPS before IDR).
        let nals = split_annexb_nals(&bitstream);
        let mut frames: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut cur = Vec::new();
        let mut cur_has_vcl = false;
        let mut cur_key = false;
        for nal in nals {
            let Some(nt) = hevc_nal_type(nal) else { continue };
            let is_vcl = nt <= 31;
            let is_param = matches!(nt, NAL_VPS | NAL_SPS | NAL_PPS);
            if cur_has_vcl && (is_param || is_vcl) {
                frames.push((std::mem::take(&mut cur), cur_key));
                cur_has_vcl = false;
                cur_key = false;
            }
            cur.extend_from_slice(&[0, 0, 0, 1]);
            cur.extend_from_slice(nal);
            if is_vcl {
                cur_has_vcl = true;
                if matches!(nt, 16..=21) {
                    cur_key = true;
                }
            }
        }
        if cur_has_vcl {
            frames.push((cur, cur_key));
        }
        assert!(frames.len() >= 6, "expected >= 6 real HEVC frames, got {}", frames.len());
        assert!(frames[0].1, "first frame must be keyframe");
        let cfg = extract_hevc_config(&frames[0].0).unwrap();
        assert_eq!((cfg.sps_info.display_width, cfg.sps_info.display_height), (160, 320));

        // Verify all 4 rotation angles (0, 90, 180, 270) decode cleanly with 0 errors and matching displaymatrix.
        // Note: FFmpeg's `av_display_rotation_get` reports the counter-clockwise angle stored in displaymatrix,
        // so 90° CW -> -90, 180° -> 180 (or -180), 270° CW -> 90.
        for (rot, expected_ffprobe_rot) in [(0u32, None), (90, Some(-90)), (180, Some(180)), (270, Some(90))] {
            let mp4 = dir.path().join(format!("out_{rot}.mp4"));
            let file = std::fs::File::create(&mp4).unwrap();
            let mut writer = HevcFmp4Writer::new(file, cfg.clone(), rot).unwrap();
            let t0 = Instant::now();
            for (idx, (data, key)) in frames.iter().enumerate() {
                writer.push_frame(data, *key, t0 + Duration::from_millis((idx as u64) * 33)).unwrap();
            }
            let (mut file, summary) = writer.finish().unwrap();
            file.flush().unwrap();
            assert_eq!(summary.frames, frames.len() as u64);
            assert!(summary.fragments >= 2);

            // Decode every single frame with ffmpeg -v error -> zero errors!
            let dec = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&mp4)
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            assert!(
                dec.status.success() && dec.stderr.is_empty(),
                "ffmpeg decode failed for rot={rot}: {}",
                String::from_utf8_lossy(&dec.stderr)
            );

            // Probe metadata & displaymatrix rotation with ffprobe.
            let probe = Command::new("ffprobe")
                .args(["-v", "error", "-select_streams", "v:0", "-show_streams", "-of", "json"])
                .arg(&mp4)
                .output()
                .unwrap();
            assert!(probe.status.success(), "ffprobe failed for rot={rot}");
            let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let stream = &json["streams"][0];
            assert_eq!(stream["codec_name"], "hevc");
            assert_eq!(stream["codec_tag_string"], "hvc1");
            assert_eq!(stream["width"], 160);
            assert_eq!(stream["height"], 320);

            let probed_rot = stream["side_data_list"]
                .as_array()
                .and_then(|arr| arr.iter().find_map(|item| item.get("rotation").and_then(|v| v.as_i64())));
            match expected_ffprobe_rot {
                None => assert!(probed_rot.is_none() || probed_rot == Some(0), "rot=0 got {probed_rot:?}"),
                Some(180) => assert!(matches!(probed_rot, Some(180 | -180)), "rot=180 got {probed_rot:?}"),
                Some(exp) => assert_eq!(probed_rot, Some(exp), "rot={rot} displaymatrix mismatch"),
            }

            // Physically verify ffmpeg auto-rotated pixel placement of the red top bar!
            let rgb = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&mp4)
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
                .output()
                .unwrap();
            assert!(rgb.status.success(), "ffmpeg rgb24 dump failed for rot={rot}");
            let (out_w, out_h, red_xy, black_xy) = match rot {
                0 => (160usize, 320usize, (80usize, 40usize), (80usize, 280usize)),
                90 => (320, 160, (280, 80), (40, 80)),
                180 => (160, 320, (80, 280), (80, 40)),
                270 => (320, 160, (40, 80), (280, 80)),
                _ => unreachable!(),
            };
            assert_eq!(rgb.stdout.len(), out_w * out_h * 3, "rot={rot} auto-rotated dimensions mismatch");
            let px = |(x, y): (usize, usize)| {
                let idx = (y * out_w + x) * 3;
                (rgb.stdout[idx], rgb.stdout[idx + 1], rgb.stdout[idx + 2])
            };
            let (rr, rg, rb) = px(red_xy);
            let (br, bg, bb) = px(black_xy);
            assert!(rr > 180 && rg < 60 && rb < 60, "rot={rot}: expected red at {red_xy:?}, got ({rr},{rg},{rb})");
            assert!(br < 50 && bg < 50 && bb < 50, "rot={rot}: expected black at {black_xy:?}, got ({br},{bg},{bb})");
        }
    }

    #[test]
    fn summary_duration_keeps_increasing_past_the_u64_nanos_overflow() {
        let summary = |ticks| Fmp4Summary { frames: 0, fragments: 0, duration_ticks: ticks, bytes_written: 0 };
        // Three days at 90 kHz: ticks × 1e9 no longer fits in u64, but the duration is exact.
        assert_eq!(summary(3 * 86_400 * u64::from(TIMESCALE)).duration(), Duration::from_secs(3 * 86_400));
        // Sub-second remainder stays exact too.
        assert_eq!(summary(u64::from(TIMESCALE) + 45_000).duration(), Duration::from_millis(1_500));
        assert_eq!(summary(u64::from(TIMESCALE) - 1).duration(), Duration::from_nanos(999_988_888));
    }

    #[test]
    fn fmp4_writer_rejects_a_changed_parameter_set_carried_on_a_delta_frame() {
        let sps1 = synthetic_sps(0, &[], &[], 1, false, 1328, 2896, Some((0, 4, 0, 14)), 0, 0);
        let kf1 = make_annexb_keyframe(&sps1, 0x11);
        let delta = vec![0, 0, 0, 1, 1 << 1, 0x01, 0x22, 0x33, 0x44, 0x55];
        let cfg = extract_hevc_config(&kf1).unwrap();
        let t0 = Instant::now();
        let mut w = HevcFmp4Writer::new(Vec::new(), cfg, 0).unwrap();
        w.push_frame(&kf1, true, t0).unwrap();
        w.push_frame(&delta, false, t0 + Duration::from_millis(33)).unwrap();
        // A non-key access unit may still replace a parameter set: PPS 1 is in neither the sample nor hvcC.
        let mut pps1_delta = vec![0, 0, 0, 1, NAL_PPS << 1, 0x01, 0xc2, 0x73];
        pps1_delta.extend_from_slice(&[0, 0, 0, 1, 1 << 1, 0x01, 0x99, 0xaa, 0xbb]);
        let err = w.push_frame(&pps1_delta, false, t0 + Duration::from_millis(66)).unwrap_err();
        assert!(matches!(err, Fmp4Error::ConfigChanged));
        let (buf, sum) = w.into_inner();
        assert_eq!(sum.frames, 2, "the changed delta itself is never written");
        assert_eq!(sum.fragments, 1, "prior samples are flushed before ConfigChanged");
        assert_eq!(find_boxes(&buf).iter().map(|b| &b.0).collect::<Vec<_>>(), vec![b"ftyp", b"moov", b"moof", b"mdat"]);
    }

    #[test]
    fn fmp4_writer_accepts_dual_pps_keyframe_and_still_rejects_changed_primary_pps() {
        let sps1 = synthetic_sps(0, &[], &[], 1, false, 1328, 2896, Some((0, 4, 0, 14)), 0, 0);
        let vps = [NAL_VPS << 1, 0x01, 0x0c, 0x01, 0xff, 0xff];
        let pps0 = [NAL_PPS << 1, 0x01, 0xc1, 0x72];
        let pps1 = [NAL_PPS << 1, 0x01, 0x42, 0x72];
        let mut kf_dual_pps = Vec::new();
        for nal in [&vps[..], &sps1[..], &pps0[..], &pps1[..], &[19 << 1, 0x01, 0xaf, 0x11, 0x22]] {
            kf_dual_pps.extend_from_slice(&[0, 0, 0, 1]);
            kf_dual_pps.extend_from_slice(nal);
        }
        let cfg = extract_hevc_config(&kf_dual_pps).unwrap();
        assert_eq!(cfg.pps, pps0);
        let t0 = Instant::now();
        let mut w = HevcFmp4Writer::new(Vec::new(), cfg, 0).unwrap();
        // Both the initial and a repeated dual-PPS keyframe must succeed (not fail on frame 1 with ConfigChanged).
        w.push_frame(&kf_dual_pps, true, t0).unwrap();
        w.push_frame(&kf_dual_pps, true, t0 + Duration::from_millis(33)).unwrap();
        // A delta repeating the same primary PPS followed by the secondary PPS also succeeds.
        let mut delta_dual = Vec::new();
        for nal in [&pps0[..], &pps1[..], &[1 << 1, 0x01, 0x22, 0x33]] {
            delta_dual.extend_from_slice(&[0, 0, 0, 1]);
            delta_dual.extend_from_slice(nal);
        }
        w.push_frame(&delta_dual, false, t0 + Duration::from_millis(66)).unwrap();
        // A delta carrying only a different PPS (first PPS != config.pps) is still rejected with ConfigChanged.
        let mut delta_changed = Vec::new();
        for nal in [&pps1[..], &[1 << 1, 0x01, 0x44, 0x55]] {
            delta_changed.extend_from_slice(&[0, 0, 0, 1]);
            delta_changed.extend_from_slice(nal);
        }
        let err = w.push_frame(&delta_changed, false, t0 + Duration::from_millis(99)).unwrap_err();
        assert!(matches!(err, Fmp4Error::ConfigChanged));
        let (_, sum) = w.into_inner();
        assert_eq!(sum.frames, 3, "all three valid frames before the changed delta must be flushed");
    }
}
