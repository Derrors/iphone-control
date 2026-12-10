//! Telling the page's decoder that frames are never reordered, so it shows each one as soon as it is decoded.
//!
//! An SPS without the VUI's bitstream restriction (`max_num_reorder_frames`) leaves a decoder to assume the worst:
//! as many frames reordered as the level's picture buffer holds. Chrome's hardware decoder on macOS then keeps that
//! many frames before it outputs one (4 for the phone's 990×2151 at level 4.2, measured), `optimizeForLatency` or not:
//! the picture runs 4 frames late, and when the screen stops changing no frame follows to push the last 4 out, so the
//! page stays on a frame from the middle of the last movement. VideoToolbox writes no VUI at all.
//!
//! [`low_delay`] rewrites the SPS in the `avcC` with the restriction saying 0 frames are reordered (true: B-frames
//! are off everywhere) and the buffer is the reference frames only. Only the `avcC` matters: the frames carry no SPS.
//! An SPS that already says 0 is left as it is.

/// The `avcC` with every SPS saying no frame is reordered; `None` when it can't be read (then send it as it is)
pub fn low_delay(avcc: &[u8]) -> Option<Vec<u8>> {
    let n_sps = usize::from(*avcc.get(5)? & 0x1f);
    let mut out = avcc.get(..6)?.to_vec();
    let mut i = 6;
    for _ in 0..n_sps {
        let len = usize::from(u16::from_be_bytes([*avcc.get(i)?, *avcc.get(i + 1)?]));
        let sps = avcc.get(i + 2..i + 2 + len)?;
        let new = sps_low_delay(sps)?;
        out.extend_from_slice(&u16::try_from(new.len()).ok()?.to_be_bytes());
        out.extend_from_slice(&new);
        i += 2 + len;
    }
    // the PPS and, for High profiles, the extension: unchanged
    out.extend_from_slice(avcc.get(i..)?);
    Some(out)
}

/// Encoded picture dimensions `(width, height)` in pixels from the first SPS in `avcC` (with frame cropping
/// applied); `None` when `avcC` is malformed or has no readable SPS.
pub fn coded_size(avcc: &[u8]) -> Option<(u32, u32)> {
    if *avcc.first()? != 1 {
        return None;
    }
    let n_sps = usize::from(*avcc.get(5)? & 0x1f);
    if n_sps == 0 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([*avcc.get(6)?, *avcc.get(7)?]));
    let sps = avcc.get(8..8 + len)?;
    sps_coded_size(sps)
}

fn sps_coded_size(nal: &[u8]) -> Option<(u32, u32)> {
    let (&header, ebsp) = nal.split_first()?;
    if header & 0x1f != 7 {
        return None;
    }
    let rbsp = unescape(ebsp);
    read(&rbsp)?.size
}

/// Computes cropped H.264 picture dimensions per ITU-T H.264 §7.4.2.1.1 / Table 6-1.
fn calc_coded_size(
    chroma_format_idc: u32,
    separate_colour_plane: bool,
    pic_width_in_mbs_minus1: u32,
    pic_height_in_map_units_minus1: u32,
    frame_mbs_only: bool,
    crop: (u32, u32, u32, u32),
) -> Option<(u32, u32)> {
    let field_factor = if frame_mbs_only { 1u32 } else { 2u32 };
    let chroma_array_type = if separate_colour_plane { 0 } else { chroma_format_idc };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1u32, field_factor),
        1 => (2, 2 * field_factor),
        2 => (2, field_factor),
        3 => (1, field_factor),
        _ => return None,
    };
    let coded_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let coded_h = pic_height_in_map_units_minus1.checked_add(1)?.checked_mul(16)?.checked_mul(field_factor)?;
    let trim_x = crop.0.checked_add(crop.1)?.checked_mul(crop_unit_x)?;
    let trim_y = crop.2.checked_add(crop.3)?.checked_mul(crop_unit_y)?;
    let width = coded_w.checked_sub(trim_x)?;
    let height = coded_h.checked_sub(trim_y)?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// What [`read`] found in an SPS
#[derive(Debug, PartialEq)]
struct Sps {
    max_num_ref_frames: u32,
    /// Cropped picture dimensions `(width, height)` in pixels, when valid per H.264 §7.4.2.1.1
    size: Option<(u32, u32)>,
    /// Bit position (in the RBSP) of the field to rewrite from: `bitstream_restriction_flag`, or
    /// `vui_parameters_present_flag` when there is no VUI
    cut: usize,
    vui: bool,
    /// `max_num_reorder_frames`, when the VUI has the restriction
    reorder: Option<u32>,
}

fn sps_low_delay(nal: &[u8]) -> Option<Vec<u8>> {
    let (&header, ebsp) = nal.split_first()?;
    if header & 0x1f != 7 {
        return None;
    }
    let rbsp = unescape(ebsp);
    let s = read(&rbsp)?;
    if s.reorder == Some(0) {
        return Some(nal.to_vec());
    }
    let mut w = Writer::default();
    let mut r = Reader::new(&rbsp);
    for _ in 0..s.cut {
        w.bit(r.u(1)?);
    }
    if !s.vui {
        // vui_parameters_present_flag, then no aspect ratio, overscan, signal type, chroma location, timing, NAL or
        // VCL HRD, picture structure
        w.bit(1);
        for _ in 0..8 {
            w.bit(0);
        }
    }
    w.bit(1); // bitstream_restriction_flag
    w.bit(1); // motion_vectors_over_pic_boundaries_flag
    w.ue(2); // max_bytes_per_pic_denom (the default)
    w.ue(1); // max_bits_per_mb_denom (the default)
    w.ue(16); // log2_max_mv_length_horizontal (the default)
    w.ue(16); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames
    w.ue(s.max_num_ref_frames.max(1)); // max_dec_frame_buffering
    w.bit(1); // rbsp_stop_one_bit
    let mut out = vec![header];
    out.extend(escape(&w.finish()));
    Some(out)
}

/// Reads an SPS RBSP (after the NAL header) up to the VUI's bitstream restriction
fn read(rbsp: &[u8]) -> Option<Sps> {
    let mut r = Reader::new(rbsp);
    let profile = r.u(8)?;
    r.u(8)?;
    r.u(8)?;
    r.ue()?;
    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = r.u(1)? == 1;
        }
        r.ue()?;
        r.ue()?;
        r.u(1)?;
        if r.u(1)? == 1 {
            for list in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.u(1)? == 1 {
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..if list < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.u(1)?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    r.u(1)?;
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only = r.u(1)? == 1;
    if !frame_mbs_only {
        r.u(1)?;
    }
    r.u(1)?;
    let crop = if r.u(1)? == 1 { (r.ue()?, r.ue()?, r.ue()?, r.ue()?) } else { (0, 0, 0, 0) };
    let size = calc_coded_size(
        chroma_format_idc,
        separate_colour_plane,
        pic_width_in_mbs_minus1,
        pic_height_in_map_units_minus1,
        frame_mbs_only,
        crop,
    );
    let at_vui = r.pos;
    if r.u(1)? == 0 {
        return Some(Sps { max_num_ref_frames, size, cut: at_vui, vui: false, reorder: None });
    }
    if r.u(1)? == 1 && r.u(8)? == 255 {
        r.u(32)?;
    }
    if r.u(1)? == 1 {
        r.u(1)?;
    }
    if r.u(1)? == 1 {
        r.u(4)?;
        if r.u(1)? == 1 {
            r.u(24)?;
        }
    }
    if r.u(1)? == 1 {
        r.ue()?;
        r.ue()?;
    }
    if r.u(1)? == 1 {
        r.u(32)?;
        r.u(32)?;
        r.u(1)?;
    }
    let hrd = |r: &mut Reader| -> Option<()> {
        let count = r.ue()? + 1;
        r.u(8)?;
        for _ in 0..count {
            r.ue()?;
            r.ue()?;
            r.u(1)?;
        }
        r.u(20)?;
        Some(())
    };
    let nal_hrd = r.u(1)? == 1;
    if nal_hrd {
        hrd(&mut r)?;
    }
    let vcl_hrd = r.u(1)? == 1;
    if vcl_hrd {
        hrd(&mut r)?;
    }
    if nal_hrd || vcl_hrd {
        r.u(1)?;
    }
    r.u(1)?;
    let cut = r.pos;
    let reorder = if r.u(1)? == 1 {
        r.u(1)?;
        for _ in 0..4 {
            r.ue()?;
        }
        Some(r.ue()?)
    } else {
        None
    };
    Some(Sps { max_num_ref_frames, size, cut, vui: true, reorder })
}

/// Emulation prevention removed (`00 00 03` → `00 00`)
fn unescape(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0;
    for &b in ebsp {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Emulation prevention added: a `03` after two zeros wherever the next byte is 0 to 3
fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.u(zeros)?)
    }

    fn se(&mut self) -> Option<i64> {
        let k = i64::from(self.ue()?);
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    bits: usize,
}

impl Writer {
    fn bit(&mut self, b: u32) {
        if self.bits.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if b != 0 {
            *self.bytes.last_mut().expect("pushed above") |= 0x80 >> (self.bits % 8);
        }
        self.bits += 1;
    }

    fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros();
        for _ in 1..len {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((x >> i) & 1) as u32);
        }
    }

    /// The bytes, zero-padded to a whole byte (after the stop bit the caller wrote)
    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) struct AvccFixture {
        pub(crate) name: &'static str,
        pub(crate) avcc_hex: &'static str,
        pub(crate) size: (u32, u32),
        pub(crate) codec: &'static str,
    }

    pub(crate) fn decode_hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// Frozen `avcC` decoder configurations produced by `ffmpeg` (`libx264`) and verified against `ffprobe`
    /// (`width`/`height`), covering real iPhone HEVC transcodes (cropped, downscaled, uncropped), iPad aspect ratios,
    /// Constrained Baseline (non-High profile), High 4:2:2, High 4:4:4 (odd dimensions), and interlaced streams
    /// (`frame_mbs_only_flag = 0`).
    pub(crate) const CODED_SIZE_FIXTURES: &[AvccFixture] = &[
        AvccFixture {
            name: "iphone_cropped_1290x2796",
            avcc_hex: "01640032ffe1001a67640032acb402880aff25cd9000000300100000030328f1832a01000468ef1f2cfdf8f800",
            size: (1290, 2796),
            codec: "avc1.640032",
        },
        AvccFixture {
            name: "iphone_downscaled_590x1280",
            avcc_hex: "0164001fffe100196764001facb404a050f5cd9000000300100000030328f1832a01000468ef1f2cfdf8f800",
            size: (590, 1280),
            codec: "avc1.64001f",
        },
        AvccFixture {
            name: "iphone_uncropped_1296x2816",
            avcc_hex: "01640032ffe1001867640032acb402880b0d3640000003004000000ca3c60ca801000468ef1f2cfdf8f800",
            size: (1296, 2816),
            codec: "avc1.640032",
        },
        AvccFixture {
            name: "ipad_cropped_1488x2266",
            avcc_hex: "01640032ffe1001a67640032acb402e808efc98088000003000800000301e478c19501000468ef1f2cfdf8f800",
            size: (1488, 2266),
            codec: "avc1.640032",
        },
        AvccFixture {
            name: "ipad_downscaled_840x1280",
            avcc_hex: "01640020ffe1001d67640020acb406a050f2fff83198319080000003008000001e478c195001000468ef1f2cfdf8f800",
            size: (840, 1280),
            codec: "avc1.640020",
        },
        AvccFixture {
            name: "baseline_320x240",
            avcc_hex: "0142c00dffe100166742c00dda0507ec0440000003004000000f23c50aa801000468ce1f20",
            size: (320, 240),
            codec: "avc1.42c00d",
        },
        AvccFixture {
            name: "high422_330x250",
            avcc_hex: "017a000dffe1001a677a000dbcb40a843c93e022000003000200000300791e28554001000468ef1f2cfef8f800",
            size: (330, 250),
            codec: "avc1.7a000d",
        },
        AvccFixture {
            name: "high444_331x251",
            avcc_hex: "01f4000dffe1001967f4000d91968150879a6c0440000003004000000f23c50aa801000668ef1c648640fff8f800",
            size: (331, 251),
            codec: "avc1.f4000d",
        },
        AvccFixture {
            name: "interlaced_320x240",
            avcc_hex: "01640015ffe1001867640015ace81410fcb80880000003008000001e4f8a155001000468fe1f2cfdf8f800",
            size: (320, 240),
            codec: "avc1.640015",
        },
        AvccFixture {
            name: "interlaced_330x252",
            avcc_hex: "01640015ffe1001867640015ace81510f2560220000003002000000793e2855401000468fe1f2cfdf8f800",
            size: (330, 252),
            codec: "avc1.640015",
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        fixtures::decode_hex(s)
    }

    #[test]
    fn frozen_avcc_fixtures_preserve_low_delay_and_codec_string() {
        for f in fixtures::CODED_SIZE_FIXTURES {
            assert!(f.size.0 > 0 && f.size.1 > 0, "{}: non-zero expected dimensions", f.name);
            let avcc = fixtures::decode_hex(f.avcc_hex);
            assert_eq!(crate::flv::codec_string(&avcc).as_deref(), Some(f.codec), "{}: codec_string", f.name);
            let fixed = low_delay(&avcc).unwrap_or_else(|| panic!("{}: low_delay returned None", f.name));
            assert_eq!(low_delay(&fixed).as_deref(), Some(fixed.as_slice()), "{}: low_delay idempotent", f.name);
        }
    }

    /// The `avcC` VideoToolbox gave for the phone's 990×2151 picture (iPhone 18 Pro Max, macOS 27): High profile,
    /// level 4.2, one reference frame, no VUI. After the rewrite the SPS says no frame is reordered, everything
    /// else (the fields before, the PPS, the High-profile extension) is unchanged, and doing it again changes nothing
    #[test]
    fn videotoolbox_sps_gets_no_reordering() {
        let avcc = hex("0164002affe1000c2764002aac5680f8043fa95001000428ee3cb0fdf8f800");
        let sps = &avcc[8..20];
        let before = read(&unescape(&sps[1..])).unwrap();
        assert_eq!(
            before,
            Sps { max_num_ref_frames: 1, size: Some((990, 2152)), cut: before.cut, vui: false, reorder: None }
        );
        assert_eq!(coded_size(&avcc), Some((990, 2152)));

        let fixed = low_delay(&avcc).unwrap();
        assert_eq!(coded_size(&fixed), Some((990, 2152)));
        assert_eq!(&fixed[..6], &avcc[..6], "profile and level as they were");
        let len = usize::from(u16::from_be_bytes([fixed[6], fixed[7]]));
        let new_sps = &fixed[8..8 + len];
        let after = read(&unescape(&new_sps[1..])).unwrap();
        assert_eq!((after.vui, after.reorder, after.max_num_ref_frames), (true, Some(0), 1));
        assert_eq!(after.cut - before.cut, 9, "the VUI's 9 flags up to the restriction");
        // the bits before the VUI are the same
        let (a, b) = (unescape(&sps[1..]), unescape(&new_sps[1..]));
        let (mut ra, mut rb) = (Reader::new(&a), Reader::new(&b));
        for _ in 0..before.cut {
            assert_eq!(ra.u(1), rb.u(1));
        }
        assert_eq!(&fixed[8 + len..], &avcc[20..], "PPS and extension untouched");
        assert_eq!(low_delay(&fixed).unwrap(), fixed, "already says 0: unchanged");
    }

    /// An SPS with a VUI (signal type, timing) but no restriction keeps those and gets the restriction after them
    #[test]
    fn vui_without_restriction_keeps_its_fields() {
        // Baseline SPS built here: profile 66, level 31, sps id 0, log2_max_frame_num 4, poc type 2, 1 ref frame,
        // 40×23 macroblocks, frame_mbs_only, direct_8x8, no cropping; VUI with full-range video signal and timing
        let mut w = Writer::default();
        for (v, n) in [(66, 8), (0, 8), (31, 8)] {
            for i in (0..n).rev() {
                w.bit((v >> i) & 1);
            }
        }
        for v in [0, 0, 2, 1] {
            w.ue(v);
        }
        w.bit(0);
        w.ue(39);
        w.ue(22);
        w.bit(1);
        w.bit(1);
        w.bit(0);
        w.bit(1); // VUI
        w.bit(0);
        w.bit(0);
        w.bit(1); // video signal type: format 5, full range, no colour description
        for b in [1, 0, 1, 1, 0] {
            w.bit(b);
        }
        w.bit(0);
        w.bit(1); // timing
        for _ in 0..64 {
            w.bit(1);
        }
        w.bit(1);
        for _ in 0..4 {
            w.bit(0); // no NAL HRD, no VCL HRD, no pic struct, no bitstream restriction
        }
        w.bit(1); // rbsp_stop_one_bit
        let rbsp = w.finish();
        let s = read(&rbsp).unwrap();
        assert_eq!((s.vui, s.reorder, s.max_num_ref_frames), (true, None, 1));
        let mut nal = vec![0x67];
        nal.extend(escape(&rbsp));
        let fixed = sps_low_delay(&nal).unwrap();
        let after = read(&unescape(&fixed[1..])).unwrap();
        assert_eq!((after.vui, after.reorder, after.cut), (true, Some(0), s.cut));
    }

    #[test]
    fn escaping_round_trips() {
        let raw = [0, 0, 0, 0, 1, 0, 0, 3, 0, 0, 2, 5];
        let e = escape(&raw);
        assert_eq!(e, [0, 0, 3, 0, 0, 3, 1, 0, 0, 3, 3, 0, 0, 3, 2, 5]);
        assert_eq!(unescape(&e), raw);
    }

    #[test]
    fn unreadable_input_is_none() {
        assert_eq!(low_delay(&[1, 2]), None);
        assert_eq!(low_delay(&hex("0164002affe10002ff00")), None, "not an SPS");
        assert_eq!(coded_size(&[]), None);
        assert_eq!(coded_size(&[1, 2]), None);
        assert_eq!(coded_size(&hex("0164002affe10002ff00")), None, "not an SPS");
        assert_eq!(
            coded_size(&hex("0264002affe1000c2764002aac5680f8043fa95001000428ee3cb0fdf8f800")),
            None,
            "bad version"
        );
        assert_eq!(coded_size(&hex("0164002affe00000")), None, "zero SPS");
    }

    #[test]
    fn coded_size_matches_all_frozen_ffmpeg_fixtures() {
        for f in fixtures::CODED_SIZE_FIXTURES {
            let avcc = fixtures::decode_hex(f.avcc_hex);
            assert_eq!(coded_size(&avcc), Some(f.size), "{}: raw avcC coded_size", f.name);
            let fixed = low_delay(&avcc).unwrap_or_else(|| panic!("{}: low_delay failed", f.name));
            assert_eq!(coded_size(&fixed), Some(f.size), "{}: low_delay avcC coded_size", f.name);
        }
    }

    fn build_sps_avcc(
        profile: u8,
        chroma: u32,
        separate_colour_plane: bool,
        mb_w: u32,
        mb_h: u32,
        frame_mbs_only: bool,
        crop: (u32, u32, u32, u32),
    ) -> Vec<u8> {
        let mut w = Writer::default();
        for b in [profile, 0u8, 31u8] {
            for i in (0..8).rev() {
                w.bit(u32::from((b >> i) & 1));
            }
        }
        w.ue(0); // seq_parameter_set_id
        if matches!(profile, 100 | 110 | 122 | 244) {
            w.ue(chroma);
            if chroma == 3 {
                w.bit(u32::from(separate_colour_plane));
            }
            w.ue(0); // bit_depth_luma_minus8
            w.ue(0); // bit_depth_chroma_minus8
            w.bit(0); // qpprime_y_zero_transform_bypass_flag
            w.bit(0); // seq_scaling_matrix_present_flag
        }
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(2); // pic_order_cnt_type
        w.ue(1); // max_num_ref_frames
        w.bit(0); // gaps_in_frame_num_value_allowed_flag
        w.ue(mb_w - 1);
        w.ue(mb_h - 1);
        w.bit(u32::from(frame_mbs_only));
        if !frame_mbs_only {
            w.bit(0); // mb_adaptive_frame_field_flag
        }
        w.bit(1); // direct_8x8_inference_flag
        if crop != (0, 0, 0, 0) {
            w.bit(1);
            w.ue(crop.0);
            w.ue(crop.1);
            w.ue(crop.2);
            w.ue(crop.3);
        } else {
            w.bit(0);
        }
        w.bit(0); // vui_parameters_present_flag
        w.bit(1); // rbsp_stop_one_bit
        let mut nal = vec![0x67];
        nal.extend(escape(&w.finish()));
        let len = u16::try_from(nal.len()).unwrap().to_be_bytes();
        let mut avcc = vec![1, profile, 0, 31, 0xff, 0xe1, len[0], len[1]];
        avcc.extend_from_slice(&nal);
        avcc.push(0); // numOfPictureParameterSets
        avcc
    }

    #[test]
    fn coded_size_handles_monochrome_separate_colour_plane_and_rejects_malformed() {
        // Monochrome (chroma_format_idc = 0): CropUnitX = 1, CropUnitY = 2 - frame_mbs_only_flag
        let mono_prog = build_sps_avcc(100, 0, false, 2, 2, true, (1, 2, 3, 4));
        assert_eq!(coded_size(&mono_prog), Some((29, 25)));
        let mono_interlaced = build_sps_avcc(100, 0, false, 2, 2, false, (1, 2, 1, 2));
        assert_eq!(coded_size(&mono_interlaced), Some((29, 58)));

        // High 4:4:4 with separate_colour_plane_flag = 1 -> ChromaArrayType = 0: CropUnitX = 1, CropUnitY = 2 - fmo
        let sep_interlaced = build_sps_avcc(244, 3, true, 2, 2, false, (1, 0, 1, 1));
        assert_eq!(coded_size(&sep_interlaced), Some((31, 60)));

        // Invalid chroma_format_idc (> 3) must return None
        let bad_chroma = build_sps_avcc(100, 4, false, 2, 2, true, (0, 0, 0, 0));
        assert_eq!(coded_size(&bad_chroma), None);

        // Crop trimming entire width or overflowing height must return None instead of zero/underflow
        let zero_w = build_sps_avcc(100, 1, false, 1, 1, true, (4, 4, 0, 0));
        assert_eq!(coded_size(&zero_w), None);
        let underflow_h = build_sps_avcc(100, 1, false, 1, 1, true, (0, 0, 5, 5));
        assert_eq!(coded_size(&underflow_h), None);
    }
}
