//! 截图缩放到点坐标、区域放大。与 toolkit 的 `imaging.py` 行为和说明文字一致。

use std::io::Cursor;

use ictl_types::{ImageGeometry, ImageRegion, ScreenSize};
use image::{DynamicImage, GenericImageView, codecs::jpeg::JpegEncoder, imageops::FilterType};

mod mask;
mod overlay;
pub use mask::{AppliedMasks, MaskKind, MaskRegion};
pub use overlay::OverlayOptions;

/// Opaque decoded screenshot returned by [`decode_with_thumb`] and consumed by [`answer_decoded`],
/// keeping `image::DynamicImage` private to `ictl-imaging`.
pub struct DecodedImage(DynamicImage);

impl DecodedImage {
    /// Pixel dimensions `(width, height)` of the decoded image.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.0.width(), self.0.height())
    }
}

/// Builds a solid-color RGBA8 decoded image for downstream unit tests without exposing `image`.
#[cfg(any(test, feature = "test-hooks"))]
pub fn solid_decoded_for_test(w: u32, h: u32, rgba: [u8; 4]) -> DecodedImage {
    DecodedImage(DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(w, h, image::Rgba(rgba))))
}

/// Encodes a solid-color RGBA8 PNG for downstream unit tests without exposing `image`.
#[cfg(any(test, feature = "test-hooks"))]
pub fn solid_png_for_test(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut png = Vec::new();
    DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(w, h, image::Rgba(rgba)))
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encoding synthetic RGBA8 PNG");
    png
}

const ZOOM_MIN_LONG_SIDE: f64 = 600.0;
const ZOOM_MAX_LONG_SIDE: f64 = 1200.0;

/// Python 的 `{:g}`：整数不带小数点，其余用最短表示
pub fn fmt_g(v: f64) -> String {
    format!("{v}")
}

/// Python 的 `{:.3g}`：3 位有效数字、去掉末尾的 0
fn fmt_3g(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let decimals = (2 - v.abs().log10().floor() as i32).max(0) as usize;
    let s = format!("{v:.decimals$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_owned() } else { s }
}

/// 截图和屏幕尺寸横竖不一致（HID 截图、取尺寸和截图之间刚好转了屏）就把宽高互换，按截图的方向来
fn oriented(img_w: u32, img_h: u32, screen: ScreenSize) -> (u32, u32) {
    let (w, h) = (screen.width.round() as u32, screen.height.round() as u32);
    if img_w != img_h && w != h && (img_w > img_h) != (w > h) { (h, w) } else { (w, h) }
}

const MAX_DECODE_PIXELS: u64 = 64_000_000;

fn decode_err(e: impl std::fmt::Display) -> String {
    ictl_l10n::trf!("截图解码失败：{e}", "Decoding the screenshot failed: {e}")
}

#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    // BT.709 integer formula matching `image::Rgb::to_luma()`
    ((2126u32 * u32::from(r) + 7152u32 * u32::from(g) + 722u32 * u32::from(b) + 5000) / 10000) as u8
}

#[inline]
fn nearest_sample(dst_idx: usize, dst_len: usize, src_len: usize) -> usize {
    (((dst_idx * 2 + 1) * src_len) / (dst_len * 2)).min(src_len - 1)
}

fn fill_rgb_row(color: png::ColorType, src: &[u8], dst: &mut [u8], w: usize) -> Result<(), String> {
    match color {
        png::ColorType::Rgb => {
            let need = w * 3;
            if src.len() < need {
                return Err(decode_err("truncated RGB PNG row"));
            }
            dst.copy_from_slice(&src[..need]);
        }
        png::ColorType::Rgba => {
            if src.len() < w * 4 {
                return Err(decode_err("truncated RGBA PNG row"));
            }
            let (src_px, _) = src[..w * 4].as_chunks::<4>();
            let (dst_px, _) = dst.as_chunks_mut::<3>();
            for (s, d) in src_px.iter().zip(dst_px) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            }
        }
        png::ColorType::Grayscale => {
            if src.len() < w {
                return Err(decode_err("truncated grayscale PNG row"));
            }
            let (dst_px, _) = dst.as_chunks_mut::<3>();
            for (&g, d) in src[..w].iter().zip(dst_px) {
                d[0] = g;
                d[1] = g;
                d[2] = g;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            if src.len() < w * 2 {
                return Err(decode_err("truncated grayscale-alpha PNG row"));
            }
            let (src_px, _) = src[..w * 2].as_chunks::<2>();
            let (dst_px, _) = dst.as_chunks_mut::<3>();
            for (s, d) in src_px.iter().zip(dst_px) {
                d[0] = s[0];
                d[1] = s[0];
                d[2] = s[0];
            }
        }
        other => return Err(decode_err(format!("unexpected PNG color type {other:?}"))),
    }
    Ok(())
}

#[inline]
fn color_bpp(color: png::ColorType) -> Option<usize> {
    match color {
        png::ColorType::Grayscale => Some(1),
        png::ColorType::GrayscaleAlpha => Some(2),
        png::ColorType::Rgb => Some(3),
        png::ColorType::Rgba => Some(4),
        _ => None,
    }
}

fn fill_rgb_row_slice(
    color: png::ColorType,
    src: &[u8],
    x_start: usize,
    cw: usize,
    dst: &mut [u8],
) -> Result<(), String> {
    let bpp = color_bpp(color).ok_or_else(|| decode_err(format!("unexpected PNG color type {color:?}")))?;
    let byte_start = x_start * bpp;
    let byte_end = (x_start + cw) * bpp;
    if src.len() < byte_end {
        return Err(decode_err("truncated PNG row"));
    }
    fill_rgb_row(color, &src[byte_start..byte_end], dst, cw)
}

fn sample_luma_row(
    color: png::ColorType,
    src: &[u8],
    w: usize,
    x_samples: &[usize],
    dst: &mut [u8],
) -> Result<(), String> {
    match color {
        png::ColorType::Rgb => {
            if src.len() < w * 3 {
                return Err(decode_err("truncated RGB PNG row"));
            }
            for (&x, out) in x_samples.iter().zip(dst.iter_mut()) {
                let off = x * 3;
                *out = rgb_to_luma(src[off], src[off + 1], src[off + 2]);
            }
        }
        png::ColorType::Rgba => {
            if src.len() < w * 4 {
                return Err(decode_err("truncated RGBA PNG row"));
            }
            for (&x, out) in x_samples.iter().zip(dst.iter_mut()) {
                let off = x * 4;
                *out = rgb_to_luma(src[off], src[off + 1], src[off + 2]);
            }
        }
        png::ColorType::Grayscale => {
            if src.len() < w {
                return Err(decode_err("truncated grayscale PNG row"));
            }
            for (&x, out) in x_samples.iter().zip(dst.iter_mut()) {
                *out = src[x];
            }
        }
        png::ColorType::GrayscaleAlpha => {
            if src.len() < w * 2 {
                return Err(decode_err("truncated grayscale-alpha PNG row"));
            }
            for (&x, out) in x_samples.iter().zip(dst.iter_mut()) {
                *out = src[x * 2];
            }
        }
        other => return Err(decode_err(format!("unexpected PNG color type {other:?}"))),
    }
    Ok(())
}

type DecodedPng = (DynamicImage, Option<Vec<u8>>);

struct StreamingPng<'a> {
    reader: png::Reader<Cursor<&'a [u8]>>,
    color: png::ColorType,
    bpp: usize,
    w: u32,
    h: u32,
}

impl StreamingPng<'_> {
    #[inline]
    fn read_row_into(&mut self, buf: &mut [u8]) -> Result<(), String> {
        match self.reader.read_row(buf) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(decode_err("unexpected end of PNG rows")),
            Err(e) => Err(decode_err(e)),
        }
    }
}

/// Validates and opens a non-interlaced PNG with `STRIP_16 | EXPAND` into an 8-bit row reader.
/// Returns `None` for non-PNG, interlaced, partial-subframe APNG, or unsupported color/depth inputs
/// so callers fall back to `image`.
fn open_streaming_png(bytes: &[u8]) -> Option<Result<StreamingPng<'_>, String>> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::STRIP_16 | png::Transformations::EXPAND);
    let reader = match decoder.read_info() {
        Ok(r) => r,
        Err(e) => return Some(Err(decode_err(e))),
    };
    let (w, h) = (reader.info().width, reader.info().height);
    // checked before the interlaced/colour fallbacks: an oversized frame must fail closed however it is encoded
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS {
        return Some(Err(decode_err(format!("invalid PNG dimensions {w}x{h}"))));
    }
    if reader.info().interlaced {
        return None;
    }
    let (color, depth) = reader.output_color_type();
    let bpp = if depth == png::BitDepth::Eight { color_bpp(color)? } else { return None };
    if reader.info().frame_control.is_some_and(|fc| fc.width != w || fc.height != h) {
        return None;
    }
    if reader.output_line_size(w) != Some(w as usize * bpp) {
        return None;
    }
    Some(Ok(StreamingPng { reader, color, bpp, w, h }))
}

/// Streams an already-opened [`StreamingPng`] row-by-row into an 8-bit RGB buffer (plus an optional
/// `THUMB_W × THUMB_H` grayscale thumbnail in the same pass).
fn finish_streaming_rgb8(mut stream: StreamingPng<'_>, with_thumb: bool) -> Result<DecodedPng, String> {
    let (w, h, color, bpp) = (stream.w, stream.h, stream.color, stream.bpp);
    let (wu, hu) = (w as usize, h as usize);
    let mut rgb = vec![0u8; wu * hu * 3];
    let (tw, th) = (THUMB_W as usize, THUMB_H as usize);
    let x_samples: [usize; THUMB_W as usize] = std::array::from_fn(|tx| nearest_sample(tx, tw, wu));
    let y_samples: [usize; THUMB_H as usize] = std::array::from_fn(|ty| nearest_sample(ty, th, hu));
    let mut thumb = with_thumb.then(|| vec![0u8; tw * th]);
    let mut next_ty = 0usize;

    if color == png::ColorType::Rgb {
        // Direct decode into the destination RGB buffer avoids an intermediate row copy.
        for y in 0..hu {
            let dst_row = &mut rgb[y * wu * 3..(y + 1) * wu * 3];
            stream.read_row_into(dst_row)?;
            if let Some(tbuf) = thumb.as_deref_mut() {
                while next_ty < th && y_samples[next_ty] == y {
                    let t_row = &mut tbuf[next_ty * tw..(next_ty + 1) * tw];
                    for (&x, out) in x_samples.iter().zip(t_row.iter_mut()) {
                        let off = x * 3;
                        *out = rgb_to_luma(dst_row[off], dst_row[off + 1], dst_row[off + 2]);
                    }
                    next_ty += 1;
                }
            }
        }
    } else {
        let mut row_buf = vec![0u8; wu * bpp];
        for y in 0..hu {
            stream.read_row_into(&mut row_buf)?;
            let dst_row = &mut rgb[y * wu * 3..(y + 1) * wu * 3];
            fill_rgb_row(color, &row_buf, dst_row, wu)?;
            if let Some(tbuf) = thumb.as_deref_mut() {
                while next_ty < th && y_samples[next_ty] == y {
                    let t_row = &mut tbuf[next_ty * tw..(next_ty + 1) * tw];
                    for (&x, out) in x_samples.iter().zip(t_row.iter_mut()) {
                        let off = x * 3;
                        *out = rgb_to_luma(dst_row[off], dst_row[off + 1], dst_row[off + 2]);
                    }
                    next_ty += 1;
                }
            }
        }
    }
    let img = image::RgbImage::from_raw(w, h, rgb).expect("w * h * 3 matches buffer length");
    Ok((DynamicImage::ImageRgb8(img), thumb))
}

/// Streams a non-interlaced PNG row-by-row with `STRIP_16 | EXPAND` directly into an 8-bit RGB buffer
/// (plus an optional 48×104 grayscale thumbnail in the same pass), avoiding the ~29 MB intermediate RGBA16 frame
/// allocated by `image::load_from_memory` on iOS 16-bit screenshots. Returns `None` for non-PNG or interlaced inputs
/// so the caller falls back to `image::load_from_memory`.
fn decode_png_streaming(bytes: &[u8], with_thumb: bool) -> Option<Result<DecodedPng, String>> {
    let stream = match open_streaming_png(bytes)? {
        Ok(p) => p,
        Err(e) => return Some(Err(e)),
    };
    Some(finish_streaming_rgb8(stream, with_thumb))
}

/// Computes the `THUMB_W × THUMB_H` grayscale thumbnail from a non-interlaced PNG row-by-row with zero full-frame
/// allocation (~20 KiB peak instead of ~29 MB).
fn thumbnail_png_streaming(bytes: &[u8]) -> Option<Result<Vec<u8>, String>> {
    let mut stream = match open_streaming_png(bytes)? {
        Ok(p) => p,
        Err(e) => return Some(Err(e)),
    };
    let (wu, hu, color, bpp) = (stream.w as usize, stream.h as usize, stream.color, stream.bpp);
    let (tw, th) = (THUMB_W as usize, THUMB_H as usize);
    let x_samples: [usize; THUMB_W as usize] = std::array::from_fn(|tx| nearest_sample(tx, tw, wu));
    let y_samples: [usize; THUMB_H as usize] = std::array::from_fn(|ty| nearest_sample(ty, th, hu));
    let mut thumb = vec![0u8; tw * th];
    let mut row_buf = vec![0u8; wu * bpp];
    let mut next_ty = 0usize;

    for y in 0..hu {
        if let Err(e) = stream.read_row_into(&mut row_buf) {
            return Some(Err(e));
        }
        while next_ty < th && y_samples[next_ty] == y {
            let t_row = &mut thumb[next_ty * tw..(next_ty + 1) * tw];
            if let Err(e) = sample_luma_row(color, &row_buf, wu, &x_samples, t_row) {
                return Some(Err(e));
            }
            next_ty += 1;
        }
    }
    Some(Ok(thumb))
}

#[inline]
fn exact_box_scale(sw: u32, sh: u32, dst_w: u32, dst_h: u32) -> Option<usize> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    for scale in [3u32, 2, 4] {
        if dst_w.checked_mul(scale) == Some(sw) && dst_h.checked_mul(scale) == Some(sh) {
            return Some(scale as usize);
        }
    }
    None
}

#[inline(always)]
fn sum_rgb2(p: &[u8; 6]) -> [u16; 3] {
    [u16::from(p[0]) + u16::from(p[3]), u16::from(p[1]) + u16::from(p[4]), u16::from(p[2]) + u16::from(p[5])]
}

#[inline(always)]
fn sum_rgb3(p: &[u8; 9]) -> [u16; 3] {
    [
        u16::from(p[0]) + u16::from(p[3]) + u16::from(p[6]),
        u16::from(p[1]) + u16::from(p[4]) + u16::from(p[7]),
        u16::from(p[2]) + u16::from(p[5]) + u16::from(p[8]),
    ]
}

#[inline(always)]
fn sum_rgb4(p: &[u8; 12]) -> [u16; 3] {
    [
        u16::from(p[0]) + u16::from(p[3]) + u16::from(p[6]) + u16::from(p[9]),
        u16::from(p[1]) + u16::from(p[4]) + u16::from(p[7]) + u16::from(p[10]),
        u16::from(p[2]) + u16::from(p[5]) + u16::from(p[8]) + u16::from(p[11]),
    ]
}

/// Accumulates one RGB8 or RGBA8 scanline into an L1-resident `dst_w * 3` `u16` box-filter accumulator.
/// Max per-channel sum for `4×4` is `16 * 255 = 4080`, safely within `u16`.
/// Device screenshots are only ever RGB or RGBA; grayscale PNGs take the full-frame decode path instead.
#[inline]
fn accumulate_scanline_box(color: png::ColorType, scale: usize, src: &[u8], acc: &mut [u16]) {
    let (acc_px, _) = acc.as_chunks_mut::<3>();
    match (color, scale) {
        (png::ColorType::Rgba, 3) => {
            let (src_px, _) = src.as_chunks::<12>();
            for (s, a) in src_px.iter().zip(acc_px) {
                a[0] += u16::from(s[0]) + u16::from(s[4]) + u16::from(s[8]);
                a[1] += u16::from(s[1]) + u16::from(s[5]) + u16::from(s[9]);
                a[2] += u16::from(s[2]) + u16::from(s[6]) + u16::from(s[10]);
            }
        }
        (png::ColorType::Rgba, 2) => {
            let (src_px, _) = src.as_chunks::<8>();
            for (s, a) in src_px.iter().zip(acc_px) {
                a[0] += u16::from(s[0]) + u16::from(s[4]);
                a[1] += u16::from(s[1]) + u16::from(s[5]);
                a[2] += u16::from(s[2]) + u16::from(s[6]);
            }
        }
        (png::ColorType::Rgba, 4) => {
            let (src_px, _) = src.as_chunks::<16>();
            for (s, a) in src_px.iter().zip(acc_px) {
                a[0] += u16::from(s[0]) + u16::from(s[4]) + u16::from(s[8]) + u16::from(s[12]);
                a[1] += u16::from(s[1]) + u16::from(s[5]) + u16::from(s[9]) + u16::from(s[13]);
                a[2] += u16::from(s[2]) + u16::from(s[6]) + u16::from(s[10]) + u16::from(s[14]);
            }
        }
        (png::ColorType::Rgb, 3) => {
            let (src_px, _) = src.as_chunks::<9>();
            for (s, a) in src_px.iter().zip(acc_px) {
                let rgb = sum_rgb3(s);
                a[0] += rgb[0];
                a[1] += rgb[1];
                a[2] += rgb[2];
            }
        }
        (png::ColorType::Rgb, 2) => {
            let (src_px, _) = src.as_chunks::<6>();
            for (s, a) in src_px.iter().zip(acc_px) {
                let rgb = sum_rgb2(s);
                a[0] += rgb[0];
                a[1] += rgb[1];
                a[2] += rgb[2];
            }
        }
        (png::ColorType::Rgb, 4) => {
            let (src_px, _) = src.as_chunks::<12>();
            for (s, a) in src_px.iter().zip(acc_px) {
                let rgb = sum_rgb4(s);
                a[0] += rgb[0];
                a[1] += rgb[1];
                a[2] += rgb[2];
            }
        }
        _ => unreachable!("callers pass RGB/RGBA rows and a scale of 2, 3, or 4 from exact_box_scale"),
    }
}

#[inline]
fn flush_box_acc(scale: usize, acc: &[u16], dst_row: &mut [u8]) {
    match scale {
        2 => {
            for (&sum, d) in acc.iter().zip(dst_row.iter_mut()) {
                *d = ((sum + 2) >> 2) as u8;
            }
        }
        3 => {
            for (&sum, d) in acc.iter().zip(dst_row.iter_mut()) {
                *d = ((u32::from(sum) + 4) / 9) as u8;
            }
        }
        4 => {
            for (&sum, d) in acc.iter().zip(dst_row.iter_mut()) {
                *d = ((sum + 8) >> 4) as u8;
            }
        }
        _ => unreachable!("exact_box_scale only returns 2, 3, or 4"),
    }
}

/// Fused single-pass streaming PNG decode + exact 2×/3×/4× box downscale + motion thumbnail.
/// Avoids allocating the full-resolution ~11 MB RGB8 buffer on Retina full-screen screenshots
/// when the caller doesn't need to retain the full-res decoded frame.
fn stream_downscale_box_with_thumb(
    mut stream: StreamingPng<'_>,
    dst_w: u32,
    dst_h: u32,
    scale: usize,
) -> Result<(image::RgbImage, Vec<u8>), String> {
    let (wu, hu, color, bpp) = (stream.w as usize, stream.h as usize, stream.color, stream.bpp);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    let (tw, th) = (THUMB_W as usize, THUMB_H as usize);
    let x_samples: [usize; THUMB_W as usize] = std::array::from_fn(|tx| nearest_sample(tx, tw, wu));
    let y_samples: [usize; THUMB_H as usize] = std::array::from_fn(|ty| nearest_sample(ty, th, hu));

    let mut out = vec![0u8; dw * dh * 3];
    let mut acc = vec![0u16; dw * 3];
    let mut row_buf = vec![0u8; wu * bpp];
    let mut thumb = vec![0u8; tw * th];
    let mut next_ty = 0usize;

    for dy in 0..dh {
        acc.fill(0);
        let sy0 = dy * scale;
        for ky in 0..scale {
            let y = sy0 + ky;
            stream.read_row_into(&mut row_buf)?;
            accumulate_scanline_box(color, scale, &row_buf, &mut acc);
            while next_ty < th && y_samples[next_ty] == y {
                let t_row = &mut thumb[next_ty * tw..(next_ty + 1) * tw];
                sample_luma_row(color, &row_buf, wu, &x_samples, t_row)?;
                next_ty += 1;
            }
        }
        let dst_row = &mut out[dy * dw * 3..(dy + 1) * dw * 3];
        flush_box_acc(scale, &acc, dst_row);
    }

    let img = image::RgbImage::from_raw(dst_w, dst_h, out).expect("dst_w * dst_h * 3 matches buffer");
    Ok((img, thumb))
}

/// Streams a PNG directly into only the cropped `[cx..cx+cw, cy..cy+ch)` RGB8 buffer plus the
/// full-screen motion thumbnail, avoiding a ~11 MB full-resolution allocation on region zoom.
fn stream_crop_with_thumb(
    mut stream: StreamingPng<'_>,
    crop: (u32, u32, u32, u32),
) -> Result<(image::RgbImage, Vec<u8>), String> {
    let (wu, hu, color, bpp) = (stream.w as usize, stream.h as usize, stream.color, stream.bpp);
    let (cx, cy, cw, ch) = (crop.0 as usize, crop.1 as usize, crop.2 as usize, crop.3 as usize);
    let cy_end = cy + ch;
    let (tw, th) = (THUMB_W as usize, THUMB_H as usize);
    let x_samples: [usize; THUMB_W as usize] = std::array::from_fn(|tx| nearest_sample(tx, tw, wu));
    let y_samples: [usize; THUMB_H as usize] = std::array::from_fn(|ty| nearest_sample(ty, th, hu));

    let mut out = vec![0u8; cw * ch * 3];
    let mut row_buf = vec![0u8; wu * bpp];
    let mut thumb = vec![0u8; tw * th];
    let mut next_ty = 0usize;

    for y in 0..hu {
        stream.read_row_into(&mut row_buf)?;
        if y >= cy && y < cy_end {
            let dy = y - cy;
            let dst_row = &mut out[dy * cw * 3..(dy + 1) * cw * 3];
            fill_rgb_row_slice(color, &row_buf, cx, cw, dst_row)?;
        }
        while next_ty < th && y_samples[next_ty] == y {
            let t_row = &mut thumb[next_ty * tw..(next_ty + 1) * tw];
            sample_luma_row(color, &row_buf, wu, &x_samples, t_row)?;
            next_ty += 1;
        }
    }

    let img = image::RgbImage::from_raw(crop.2, crop.3, out).expect("cw * ch * 3 matches buffer");
    Ok((img, thumb))
}

/// Reads only the header of a format the streaming path doesn't take (JPEG), to apply the same pixel limit before
/// `image` allocates the whole frame.
fn check_fallback_dimensions(bytes: &[u8]) -> Result<(), String> {
    let reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(decode_err)?;
    if let Ok((w, h)) = reader.into_dimensions()
        && (w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS)
    {
        return Err(decode_err(format!("invalid image dimensions {w}x{h}")));
    }
    Ok(())
}

fn decode_fallback(bytes: &[u8]) -> Result<DynamicImage, String> {
    check_fallback_dimensions(bytes)?;
    let img = image::load_from_memory(bytes).map_err(decode_err)?;
    Ok(DynamicImage::ImageRgb8(img.into_rgb8()))
}

fn decode_with_thumb_fallback(bytes: &[u8]) -> Result<(DecodedImage, Vec<u8>), String> {
    let img = decode_fallback(bytes)?;
    let thumb = thumb_of(&img);
    Ok((DecodedImage(img), thumb))
}

/// 解码后马上转成 8 位 RGB：设备截图是 16 位 RGBA（1290×2796 解出来约 29MB），流式 `STRIP_16` 直接解成
/// RGB8（~10.8MB），避免峰值翻倍；JPEG 本来也不要 alpha
#[cfg(test)]
fn decode(png: &[u8]) -> Result<DynamicImage, String> {
    if let Some(res) = decode_png_streaming(png, false) {
        return res.map(|(img, _)| img);
    }
    decode_fallback(png)
}

/// Encodes any concrete RGB8 view (`&RgbImage` or `&SubImage<&RgbImage>`) directly into a
/// pre-sized `Vec<u8>`, bypassing `DynamicImage::get_pixel` enum dispatch and `Cursor` reallocations.
fn jpeg_rgb_view<I>(img: &I, quality: u8) -> Result<Vec<u8>, String>
where
    I: GenericImageView<Pixel = image::Rgb<u8>>,
{
    // Pre-size output buffer to avoid repeated Vec growth during bit-level writes.
    let cap = ((img.width() as usize).saturating_mul(img.height() as usize) / 4).max(16 * 1024);
    let mut out = Vec::with_capacity(cap);
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(img)
        .map_err(|e| ictl_l10n::trf!("JPEG 编码失败：{e}", "JPEG encoding failed: {e}"))?;
    Ok(out)
}

/// 缩小用三角滤波（3:1 缩小足够清晰，比 Lanczos3 快几倍）；放大小区域用 CatmullRom 保住文字边缘
fn filter_for(from: (u32, u32), to: (u32, u32)) -> FilterType {
    if to.0 > from.0 || to.1 > from.1 { FilterType::CatmullRom } else { FilterType::Triangle }
}

/// Exact 2×/3×/4× box-average downscale of an RGB8 buffer (or sub-rectangle starting at `(cx, cy)`).
/// Shares the per-scanline accumulator with the streaming path; `scale` comes from [`exact_box_scale`].
fn downscale_rgb8_box_subrect(
    src_raw: &[u8],
    src_stride: usize,
    cx: u32,
    cy: u32,
    dst_w: u32,
    dst_h: u32,
    scale: usize,
) -> image::RgbImage {
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    let (x_off, y0) = (cx as usize * 3, cy as usize);
    let row_bytes = dw * scale * 3;
    let mut out = vec![0u8; dw * dh * 3];
    let mut acc = vec![0u16; dw * 3];
    for (dy, dst_row) in out.chunks_exact_mut(dw * 3).enumerate() {
        acc.fill(0);
        for sy in y0 + dy * scale..y0 + (dy + 1) * scale {
            let start = sy * src_stride + x_off;
            accumulate_scanline_box(png::ColorType::Rgb, scale, &src_raw[start..start + row_bytes], &mut acc);
        }
        flush_box_acc(scale, &acc, dst_row);
    }
    image::RgbImage::from_raw(dst_w, dst_h, out).expect("dst_w * dst_h * 3 matches buffer")
}

/// Fast RGB8 resize: exact 2×/3×/4× integer downscales (every Retina iPhone @3x and iPad @2x full-screen screenshot)
/// use the integer box-average accumulator; fractional scales and upscales delegate to `image`.
fn resize_rgb8_fast(src: &image::RgbImage, dst_w: u32, dst_h: u32) -> image::RgbImage {
    let (sw, sh) = src.dimensions();
    if sw == dst_w && sh == dst_h {
        return src.clone();
    }
    if let Some(scale) = exact_box_scale(sw, sh, dst_w, dst_h) {
        return downscale_rgb8_box_subrect(src.as_raw(), sw as usize * 3, 0, 0, dst_w, dst_h, scale);
    }
    image::imageops::resize(src, dst_w, dst_h, filter_for((sw, sh), (dst_w, dst_h)))
}

/// 画面「指纹」：缩成 THUMB_W×THUMB_H 的灰度图。用来判断没有元素树的界面（游戏、地图）动画是否停了
pub const THUMB_W: u32 = 48;
pub const THUMB_H: u32 = 104;

pub fn thumbnail(png: &[u8]) -> Result<Vec<u8>, String> {
    if let Some(res) = thumbnail_png_streaming(png) {
        return res;
    }
    check_fallback_dimensions(png)?;
    let img = image::load_from_memory(png).map_err(decode_err)?;
    Ok(thumb_of(&img))
}

/// Decodes a screenshot PNG once to 8-bit RGB and computes its motion-comparison thumbnail in a single streaming pass,
/// returning both so a following `then=screenshot` can reuse the decoded RGB8 image without re-decoding PNG.
pub fn decode_with_thumb(png: &[u8]) -> Result<(DecodedImage, Vec<u8>), String> {
    if let Some(res) = decode_png_streaming(png, true) {
        let (img, thumb) = res?;
        return Ok((DecodedImage(img), thumb.expect("requested thumbnail")));
    }
    decode_with_thumb_fallback(png)
}

fn thumb_of(img: &DynamicImage) -> Vec<u8> {
    // 最近邻足够：只比较前后两帧，不看画质；比三角滤波快一个数量级
    img.resize_exact(THUMB_W, THUMB_H, FilterType::Nearest).into_luma8().into_raw()
}

/// Encodes the final-size image. Requested guides are drawn on a copy, so callers can pass borrowed views and the
/// default path stays copy-free and byte-identical.
fn encode_answer<I>(
    img: &I,
    quality: u8,
    mut caption: String,
    geometry: ImageGeometry,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry), String>
where
    I: GenericImageView<Pixel = image::Rgb<u8>>,
{
    if opts.is_empty() {
        return Ok((jpeg_rgb_view(img, quality)?, caption, geometry));
    }
    let mut drawn = image::RgbImage::from_fn(img.width(), img.height(), |x, y| img.get_pixel(x, y));
    // Privacy masks MUST run BEFORE `apply_overlays` (before `saved_center` captures the last-tap pixel) so masked
    // content can never leak through a crosshair center pixel and coordinate grids stay readable on top of masks.
    let masked = mask::apply_masks(&mut drawn, &geometry, &opts.masks);
    let applied = overlay::apply_overlays(&mut drawn, &geometry, &opts);
    if let Some(step) = applied.grid_step {
        caption.push_str(&ictl_l10n::trf!(";网格步长 {} 点", "; {} pt grid", fmt_g(step)));
    }
    if let Some((tx, ty)) = applied.marked_tap {
        caption.push_str(&ictl_l10n::trf!(";上次落点 ({},{})", "; last tap ({},{})", fmt_g(tx), fmt_g(ty)));
    }
    if masked.total > 0 {
        caption.push_str(&masked.caption_note());
    }
    Ok((jpeg_rgb_view(&drawn, quality)?, caption, geometry))
}

/// `img` is already at its point size
fn full_screen_answer<I>(img: &I, via: &str, opts: OverlayOptions) -> Result<(Vec<u8>, String, ImageGeometry), String>
where
    I: GenericImageView<Pixel = image::Rgb<u8>>,
{
    let (w, h) = img.dimensions();
    let geometry = ImageGeometry {
        width: w,
        height: h,
        point_width: f64::from(w),
        point_height: f64::from(h),
        region: ImageRegion { x: 0.0, y: 0.0, width: f64::from(w), height: f64::from(h) },
        coordinate_scale: 1.0,
    };
    let caption = ictl_l10n::trf!(
        "{w}x{h} 点,图像像素即点坐标(经 {via})",
        "{w}x{h} points, image pixels are point coordinates (via {via})"
    );
    encode_answer(img, 80, caption, geometry, opts)
}

/// `img` is the crop, already at `p.out`; `points` is the whole screen's size
fn region_answer<I>(
    img: &I,
    points: (u32, u32),
    p: &ZoomPlan,
    via: &str,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry), String>
where
    I: GenericImageView<Pixel = image::Rgb<u8>>,
{
    let (x1, y1, rw, rh) = p.region;
    let (x, y, z) = (fmt_g(x1), fmt_g(y1), fmt_3g(p.zoom));
    let caption = ictl_l10n::trf!(
        "区域 ({x},{y}) 起 {}x{} 点,放大 {z} 倍;图中像素 (u,v) 对应屏幕点 ({x}+u/{z}, {y}+v/{z})(经 {via})",
        "Region from ({x},{y}), {}x{} points, zoomed {z}x; image pixel (u,v) is screen point ({x}+u/{z}, {y}+v/{z}) (via {via})",
        fmt_g(rw),
        fmt_g(rh)
    );
    let geometry = ImageGeometry {
        width: p.out.0,
        height: p.out.1,
        point_width: f64::from(points.0),
        point_height: f64::from(points.1),
        region: ImageRegion { x: x1, y: y1, width: rw, height: rh },
        coordinate_scale: p.zoom,
    };
    encode_answer(img, 90, caption, geometry, opts)
}

/// 截图工具的回答（整屏缩放到点尺寸或区域放大）、结构化几何信息和整屏指纹，只解码一次。
/// 指纹记下来，下一个操作做完后比较画面变没变
pub fn answer(
    png: &[u8],
    screen: ScreenSize,
    rect: Option<(f64, f64, f64, f64)>,
    via: &str,
) -> Result<(Vec<u8>, String, ImageGeometry, Vec<u8>), String> {
    answer_with_options(png, screen, rect, via, OverlayOptions::default())
}

/// Like [`answer`], with optional in-image visual guides ([`OverlayOptions`]) drawn inside the existing
/// output dimensions without altering [`ImageGeometry`] or default output when all options are off.
pub fn answer_with_options(
    png: &[u8],
    screen: ScreenSize,
    rect: Option<(f64, f64, f64, f64)>,
    via: &str,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry, Vec<u8>), String> {
    if let Some(open) = open_streaming_png(png) {
        let stream = open?;
        match rect {
            None => {
                let (w, h) = oriented(stream.w, stream.h, screen);
                if let Some(scale) = exact_box_scale(stream.w, stream.h, w, h)
                    && matches!(stream.color, png::ColorType::Rgb | png::ColorType::Rgba)
                {
                    let (scaled, thumb) = stream_downscale_box_with_thumb(stream, w, h, scale)?;
                    let (jpeg, caption, geometry) = full_screen_answer(&scaled, via, opts)?;
                    return Ok((jpeg, caption, geometry, thumb));
                }
                let (img, thumb) = finish_streaming_rgb8(stream, true)?;
                let (jpeg, caption, geometry) = full_screen_of(&img, screen, via, opts)?;
                return Ok((jpeg, caption, geometry, thumb.expect("requested thumbnail")));
            }
            Some(r) => {
                let (pw, ph) = oriented(stream.w, stream.h, screen);
                let p = plan_zoom(stream.w, stream.h, screen, r.0, r.1, r.2, r.3)?;
                let (crop, thumb) = stream_crop_with_thumb(stream, p.crop)?;
                let (jpeg, caption, geometry) = if p.out == (p.crop.2, p.crop.3) {
                    region_answer(&crop, (pw, ph), &p, via, opts)?
                } else {
                    let resized = resize_rgb8_fast(&crop, p.out.0, p.out.1);
                    region_answer(&resized, (pw, ph), &p, via, opts)?
                };
                return Ok((jpeg, caption, geometry, thumb));
            }
        }
    }
    let (img, thumb) = decode_with_thumb_fallback(png)?;
    let (jpeg, caption, geometry) = answer_decoded_with_options(&img, screen, rect, via, opts)?;
    Ok((jpeg, caption, geometry, thumb))
}

/// Formats an already-decoded screenshot image (cached from [`decode_with_thumb`]) into a JPEG answer
/// without decoding PNG or recomputing the motion thumbnail a second time.
pub fn answer_decoded(
    img: &DecodedImage,
    screen: ScreenSize,
    rect: Option<(f64, f64, f64, f64)>,
    via: &str,
) -> Result<(Vec<u8>, String, ImageGeometry), String> {
    answer_decoded_with_options(img, screen, rect, via, OverlayOptions::default())
}

/// Like [`answer_decoded`], with optional in-image visual guides ([`OverlayOptions`]).
pub fn answer_decoded_with_options(
    img: &DecodedImage,
    screen: ScreenSize,
    rect: Option<(f64, f64, f64, f64)>,
    via: &str,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry), String> {
    let img = &img.0;
    match rect {
        None => {
            if matches!(img, DynamicImage::ImageRgb8(_)) {
                full_screen_of(img, screen, via, opts)
            } else {
                let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
                full_screen_of(&rgb, screen, via, opts)
            }
        }
        Some(r) => region_of(img, screen, r, via, opts),
    }
}

/// 两个指纹的平均逐像素差（0～255）。尺寸不同算完全不同
fn thumb_diff(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    let sum: u64 = a.iter().zip(b).map(|(&x, &y)| u64::from(x.abs_diff(y))).sum();
    sum as f64 / a.len() as f64
}

/// 两帧之间的变化：整体平均差，和变化最大的一小块（8×8 像素，约 70×70 点）的平均差。
/// 加载圈这种小东西在整体平均里几乎看不出来，在小块里很明显
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Motion {
    pub mean: f64,
    pub max_tile: f64,
}

const TILE: usize = 8;

/// 画面大部分是同一种颜色（白底/灰底的加载页、空白页）。加载圈和游戏、地图上的小动画单看画面变化分不开
/// （真机：小红书搜索加载圈和消消乐地图待机动画，变化最大的小块都在 4 左右），加载页几乎是空白的，游戏、地图满屏是图
pub fn mostly_blank(thumb: &[u8]) -> bool {
    if thumb.is_empty() {
        return false;
    }
    let mut hist = [0usize; 256];
    for &p in thumb {
        hist[p as usize] += 1;
    }
    let mode = (0..256).max_by_key(|&v| hist[v]).unwrap_or(0);
    let near: usize = hist[mode.saturating_sub(12)..=(mode + 12).min(255)].iter().sum();
    near as f64 >= thumb.len() as f64 * 0.7
}

pub fn thumb_motion(a: &[u8], b: &[u8]) -> Motion {
    const W: usize = THUMB_W as usize;
    const H: usize = THUMB_H as usize;
    const LEN: usize = W * H;
    const TILES_X: usize = W / TILE;
    const BAND_BYTES: usize = W * TILE;
    const _: () = assert!(W.is_multiple_of(TILE) && H.is_multiple_of(TILE));

    if a.len() != b.len() || a.len() != LEN {
        let mean = thumb_diff(a, b);
        return Motion { mean, max_tile: mean };
    }
    let mut total_sum = 0u32;
    let mut max_tile_sum = 0u32;
    let (a_bands, _) = a.as_chunks::<BAND_BYTES>();
    let (b_bands, _) = b.as_chunks::<BAND_BYTES>();
    for (ab, bb) in a_bands.iter().zip(b_bands) {
        let mut tile_sums = [0u32; TILES_X];
        let (a_rows, _) = ab.as_chunks::<W>();
        let (b_rows, _) = bb.as_chunks::<W>();
        for (ar, br) in a_rows.iter().zip(b_rows) {
            let (ac, _) = ar.as_chunks::<TILE>();
            let (bc, _) = br.as_chunks::<TILE>();
            for ((ca, cb), sum) in ac.iter().zip(bc).zip(&mut tile_sums) {
                let mut s = 0u32;
                for i in 0..TILE {
                    s += u32::from(ca[i].abs_diff(cb[i]));
                }
                *sum += s;
            }
        }
        for s in tile_sums {
            total_sum += s;
            if s > max_tile_sum {
                max_tile_sum = s;
            }
        }
    }
    Motion { mean: f64::from(total_sum) / LEN as f64, max_tile: f64::from(max_tile_sum) / (TILE * TILE) as f64 }
}

/// 整屏缩放到点尺寸：图像像素即点坐标。返回 (jpeg, 说明文字)
#[cfg(test)]
fn full_screen(png: &[u8], screen: ScreenSize, via: &str) -> Result<(Vec<u8>, String), String> {
    let (jpeg, caption, _) = full_screen_of(&decode(png)?, screen, via, OverlayOptions::default())?;
    Ok((jpeg, caption))
}

fn full_screen_of(
    img: &DynamicImage,
    screen: ScreenSize,
    via: &str,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry), String> {
    let (w, h) = oriented(img.width(), img.height(), screen);
    match img {
        DynamicImage::ImageRgb8(rgb) => {
            if rgb.dimensions() == (w, h) {
                full_screen_answer(rgb, via, opts)
            } else {
                let resized = resize_rgb8_fast(rgb, w, h);
                full_screen_answer(&resized, via, opts)
            }
        }
        other => {
            let rgb = other.resize_exact(w, h, filter_for((other.width(), other.height()), (w, h))).into_rgb8();
            full_screen_answer(&rgb, via, opts)
        }
    }
}

/// 区域放大的几何计算（纯函数）：裁剪框（原图像素）、输出尺寸、放大倍数、裁剪后的点区域
#[derive(Debug, Clone, PartialEq)]
struct ZoomPlan {
    crop: (u32, u32, u32, u32),
    out: (u32, u32),
    zoom: f64,
    region: (f64, f64, f64, f64),
}

fn plan_zoom(
    img_w: u32,
    img_h: u32,
    screen: ScreenSize,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<ZoomPlan, String> {
    let (w, h) = oriented(img_w, img_h, screen);
    let (w, h) = (w as f64, h as f64);
    let outside = || {
        ictl_l10n::trf!(
            "放大区域不在屏幕内(屏幕 {}x{} 点)",
            "The zoom region is outside the screen (screen {}x{} points)",
            w,
            h
        )
    };
    if img_w == 0
        || img_h == 0
        || !(w > 0.0 && h > 0.0)
        || ![x, y, width, height].into_iter().all(f64::is_finite)
        || width <= 0.0
        || height <= 0.0
    {
        return Err(outside());
    }
    let (x1, y1) = (x.max(0.0), y.max(0.0));
    let (x2, y2) = ((x + width).min(w), (y + height).min(h));
    if !(x2 - x1 >= 1.0 && y2 - y1 >= 1.0) {
        return Err(outside());
    }
    let px = img_w as f64 / w; // X-axis pixels per point (usually 2 or 3)
    let py = img_h as f64 / h; // Y-axis pixels per point (may differ slightly from px on rounded screen sizes)
    let cx1 = ((x1 * px).round() as u32).min(img_w.saturating_sub(1));
    let cy1 = ((y1 * py).round() as u32).min(img_h.saturating_sub(1));
    let cx2 = ((x2 * px).round() as u32).clamp(cx1 + 1, img_w);
    let cy2 = ((y2 * py).round() as u32).clamp(cy1 + 1, img_h);
    let (cw, ch) = (cx2 - cx1, cy2 - cy1);
    let long = cw.max(ch) as f64;
    let k = if long < ZOOM_MIN_LONG_SIDE { ZOOM_MIN_LONG_SIDE / long } else { (ZOOM_MAX_LONG_SIDE / long).min(1.0) };
    let out = (((cw as f64 * k).round() as u32).max(1), ((ch as f64 * k).round() as u32).max(1));
    // The longer output side carries the uniform scale: the shorter side is rounded to whole pixels
    let zoom = if out.0 >= out.1 { out.0 as f64 / (x2 - x1) } else { out.1 as f64 / (y2 - y1) };
    Ok(ZoomPlan { crop: (cx1, cy1, cw, ch), out, zoom, region: (x1, y1, x2 - x1, y2 - y1) })
}

/// 从原始高清截图裁出一块并放大。返回 (jpeg, 说明文字，含坐标换算式)
#[cfg(test)]
fn region(png: &[u8], screen: ScreenSize, rect: (f64, f64, f64, f64), via: &str) -> Result<(Vec<u8>, String), String> {
    let (jpeg, caption, _) = region_of(&decode(png)?, screen, rect, via, OverlayOptions::default())?;
    Ok((jpeg, caption))
}

fn region_of(
    img: &DynamicImage,
    screen: ScreenSize,
    rect: (f64, f64, f64, f64),
    via: &str,
    opts: OverlayOptions,
) -> Result<(Vec<u8>, String, ImageGeometry), String> {
    let (pw, ph) = oriented(img.width(), img.height(), screen);
    let p = plan_zoom(img.width(), img.height(), screen, rect.0, rect.1, rect.2, rect.3)?;
    let (cx, cy, cw, ch) = p.crop;
    if let DynamicImage::ImageRgb8(rgb) = img {
        if p.out == (cw, ch) {
            let view = rgb.view(cx, cy, cw, ch);
            region_answer(&*view, (pw, ph), &p, via, opts)
        } else if let Some(scale) = exact_box_scale(cw, ch, p.out.0, p.out.1) {
            let resized =
                downscale_rgb8_box_subrect(rgb.as_raw(), rgb.width() as usize * 3, cx, cy, p.out.0, p.out.1, scale);
            region_answer(&resized, (pw, ph), &p, via, opts)
        } else {
            let view = rgb.view(cx, cy, cw, ch);
            let resized = image::imageops::resize(&*view, p.out.0, p.out.1, filter_for((cw, ch), p.out));
            region_answer(&resized, (pw, ph), &p, via, opts)
        }
    } else {
        let crop = img.crop_imm(cx, cy, cw, ch).into_rgb8();
        if p.out == (cw, ch) {
            region_answer(&crop, (pw, ph), &p, via, opts)
        } else {
            let resized = resize_rgb8_fast(&crop, p.out.0, p.out.1);
            region_answer(&resized, (pw, ph), &p, via, opts)
        }
    }
}

/// 读取 PNG 尺寸（只读文件头，不解码像素）
pub fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::with_format(Cursor::new(png), image::ImageFormat::Png).into_dimensions().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: ScreenSize = ScreenSize { width: 430.0, height: 932.0 };

    /// 只有一小块在变（加载圈）：整体平均差低于静止阈值，最大的小块很明显
    #[test]
    fn small_spinner_shows_up_in_tiles_only() {
        let len = (THUMB_W * THUMB_H) as usize;
        let a = vec![200u8; len];
        let mut b = a.clone();
        for (x, y) in [(24, 50), (25, 50), (24, 51), (25, 52)] {
            b[y * THUMB_W as usize + x] = 40;
        }
        let m = thumb_motion(&a, &b);
        assert!(m.mean < 3.0, "{m:?}");
        assert!(m.max_tile >= 4.0, "{m:?}");
        assert_eq!(thumb_motion(&a, &a), Motion { mean: 0.0, max_tile: 0.0 });
    }

    #[test]
    fn decoded_cache_answer_matches_raw_png_answer_for_full_and_region() {
        // 16-bit RGBA PNG like iOS CoreDevice screencaptureservice emits
        let rgba16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_fn(129, 279, |x, y| {
            image::Rgba([(x as u16) * 400, (y as u16) * 200, 32000, u16::MAX])
        });
        let mut png = Vec::new();
        DynamicImage::ImageRgba16(rgba16).write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let screen = ScreenSize { width: 43.0, height: 93.0 };

        let (decoded, thumb_cached) = decode_with_thumb(&png).unwrap();
        let (jpeg_raw, cap_raw, geo_raw, thumb_raw) = answer(&png, screen, None, "CoreDevice").unwrap();
        let (jpeg_dec, cap_dec, geo_dec) = answer_decoded(&decoded, screen, None, "CoreDevice").unwrap();
        assert_eq!(cap_dec, cap_raw);
        assert_eq!(geo_dec, geo_raw);
        assert_eq!(jpeg_dec, jpeg_raw);
        assert_eq!(thumb_cached.len(), thumb_raw.len());
        assert!(thumb_diff(&thumb_cached, &thumb_raw) < 1.0);

        let rect = Some((5.0, 10.0, 20.0, 30.0));
        let (r_jpeg_raw, r_cap_raw, r_geo_raw, _) = answer(&png, screen, rect, "CoreDevice").unwrap();
        let (r_jpeg_dec, r_cap_dec, r_geo_dec) = answer_decoded(&decoded, screen, rect, "CoreDevice").unwrap();
        assert_eq!(r_cap_dec, r_cap_raw);
        assert_eq!(r_geo_dec, r_geo_raw);
        assert_eq!(r_jpeg_dec, r_jpeg_raw);
    }

    #[test]
    fn blank_page_vs_busy_picture() {
        let len = (THUMB_W * THUMB_H) as usize;
        let mut page = vec![245u8; len];
        page[..len / 5].fill(30);
        assert!(mostly_blank(&page));
        let busy: Vec<u8> = (0..len).map(|i| (i * 37 % 251) as u8).collect();
        assert!(!mostly_blank(&busy));
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(w, h, image::Rgb([30, 60, 90]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn jpeg_size(j: &[u8]) -> (u32, u32) {
        image::load_from_memory(j).unwrap().to_rgb8().dimensions()
    }

    #[test]
    fn full_screen_is_scaled_to_points() {
        let (j, cap) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || full_screen(&png(1290, 2796), SCREEN, "WDA").unwrap());
        assert_eq!(jpeg_size(&j), (430, 932));
        assert_eq!(cap, "430x932 点,图像像素即点坐标(经 WDA)");
    }

    #[test]
    fn landscape_screenshot_swaps_dimensions() {
        let (j, _) = full_screen(&png(2796, 1290), SCREEN, "HID").unwrap();
        assert_eq!(jpeg_size(&j), (932, 430));
    }

    /// iPad：屏幕尺寸还是横屏的 1024x768，截图已经是竖的，要按竖屏 768x1024 出图，不能压扁
    #[test]
    fn portrait_screenshot_with_landscape_size_is_not_squashed() {
        let land = ScreenSize { width: 1024.0, height: 768.0 };
        let (j, cap) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || full_screen(&png(1536, 2048), land, "WDA").unwrap());
        assert_eq!(jpeg_size(&j), (768, 1024));
        assert_eq!(cap, "768x1024 点,图像像素即点坐标(经 WDA)");
        let (j, _) = full_screen(&png(2048, 1536), land, "WDA").unwrap();
        assert_eq!(jpeg_size(&j), (1024, 768));
    }

    #[test]
    fn wide_region_is_capped_at_1200() {
        let p = plan_zoom(1290, 2796, SCREEN, 0.0, 55.0, 430.0, 40.0).unwrap();
        assert_eq!(p.region, (0.0, 55.0, 430.0, 40.0));
        assert_eq!(p.out.0, 1200);
        assert!((p.zoom - 1200.0 / 430.0).abs() < 1e-9);
    }

    #[test]
    fn small_region_is_upscaled_to_600() {
        let p = plan_zoom(1290, 2796, SCREEN, 115.0, 108.0, 50.0, 20.0).unwrap();
        assert_eq!(p.out.0, 600);
        assert!((p.zoom - 12.0).abs() < 1e-9);
    }

    #[test]
    fn region_is_clamped_to_screen() {
        assert_eq!(plan_zoom(1290, 2796, SCREEN, -10.0, 900.0, 100.0, 100.0).unwrap().region, (0.0, 900.0, 90.0, 32.0));
    }

    #[test]
    fn region_outside_screen_errors() {
        assert_eq!(
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
                plan_zoom(1290, 2796, SCREEN, 500.0, 10.0, 50.0, 50.0).unwrap_err()
            }),
            "放大区域不在屏幕内(屏幕 430x932 点)"
        );
    }

    /// 回归用例 #16：倍数保留 3 位有效数字（2 位会让右边缘差约 1.4 点）
    #[test]
    fn zoom_caption_uses_three_significant_digits() {
        let (j, cap) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            region(&png(1290, 2796), SCREEN, (0.0, 55.0, 430.0, 40.0), "WDA").unwrap()
        });
        assert_eq!(jpeg_size(&j).0, 1200);
        assert_eq!(
            cap,
            "区域 (0,55) 起 430x40 点,放大 2.79 倍;图中像素 (u,v) 对应屏幕点 (0+u/2.79, 55+v/2.79)(经 WDA)"
        );
    }

    #[test]
    fn python_like_number_formatting() {
        assert_eq!((fmt_g(215.0), fmt_g(0.3), fmt_g(10.5)), ("215".into(), "0.3".into(), "10.5".into()));
        assert_eq!(
            (fmt_3g(2.790697), fmt_3g(12.0), fmt_3g(3.0), fmt_3g(0.5)),
            ("2.79".into(), "12".into(), "3".into(), "0.5".into())
        );
    }

    #[test]
    fn thumbnails_tell_still_from_changed() {
        let a = thumbnail(&png(1290, 2796)).unwrap();
        assert_eq!(a.len(), (THUMB_W * THUMB_H) as usize);
        assert_eq!(thumb_diff(&a, &a), 0.0);
        let mut out = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(1290, 2796, image::Rgb([200, 200, 200]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        let b = thumbnail(&out.into_inner()).unwrap();
        assert!(thumb_diff(&a, &b) > 50.0);
        assert_eq!(thumb_diff(&a, &[]), 255.0);
    }

    #[test]
    fn png_size_reads_header() {
        assert_eq!(png_size(&png(12, 34)), Some((12, 34)));
    }

    #[test]
    fn answer_returns_structured_geometry_for_full_screen_and_region() {
        let (_, _, full, _) = answer(&png(1290, 2796), SCREEN, None, "WDA").unwrap();
        assert_eq!((full.width, full.height), (430, 932));
        assert_eq!((full.point_width, full.point_height), (430.0, 932.0));
        assert_eq!(full.region, ImageRegion { x: 0.0, y: 0.0, width: 430.0, height: 932.0 });
        assert_eq!(full.coordinate_scale, 1.0);

        let (_, _, zoomed, _) = answer(&png(1290, 2796), SCREEN, Some((0.0, 55.0, 430.0, 40.0)), "WDA").unwrap();
        assert_eq!(zoomed.width, 1200);
        assert_eq!((zoomed.point_width, zoomed.point_height), (430.0, 932.0));
        assert_eq!(zoomed.region, ImageRegion { x: 0.0, y: 55.0, width: 430.0, height: 40.0 });
        assert!((zoomed.coordinate_scale - 1200.0 / 430.0).abs() < 1e-9);
    }

    #[test]
    fn plan_zoom_guards_nan_negative_thin_and_asymmetric_y_ratio() {
        assert!(plan_zoom(1290, 2796, SCREEN, f64::NAN, 0.0, 50.0, 50.0).is_err());
        assert!(plan_zoom(1290, 2796, SCREEN, 0.0, 0.0, -10.0, 50.0).is_err());
        assert!(plan_zoom(1290, 2796, SCREEN, 0.0, 0.0, 0.0, 50.0).is_err());
        assert!(plan_zoom(0, 2796, SCREEN, 0.0, 0.0, 50.0, 50.0).is_err());

        // Very thin strip: output width must stay >= 1 px
        let thin = plan_zoom(1290, 2796, SCREEN, 10.0, 0.0, 1.0, 932.0).unwrap();
        assert!(thin.crop.2 >= 1 && thin.crop.3 >= 1);
        assert!(thin.out.0 >= 1 && thin.out.1 >= 1);

        // Asymmetric Y pixel ratio: cy2 must use py and stay within img_h
        let asym = plan_zoom(1290, 2700, SCREEN, 0.0, 800.0, 430.0, 132.0).unwrap();
        assert!(asym.crop.1 + asym.crop.3 <= 2700, "{asym:?}");
    }

    /// 1290×2796 截图、430×932 点的屏幕上裁一条 1 点宽、整屏高的竖条：像素行要按竖直方向的比例换算回点
    #[test]
    fn zoom_scale_follows_the_longer_output_side_so_tall_crops_map_back_to_screen_points() {
        // (10,0,1,932) becomes a 1×1200 strip: the horizontal ratio (1 px per point) put row 1200 at y=1200
        let plan = plan_zoom(1290, 2796, SCREEN, 10.0, 0.0, 1.0, 932.0).unwrap();
        assert_eq!((plan.crop, plan.out), ((30, 0, 3, 2796), (1, 1200)), "{plan:?}");
        assert!((plan.zoom - 1200.0 / 932.0).abs() < 1e-9, "{plan:?}");
        let y = |v: f64| plan.region.1 + v / plan.zoom;
        for (row, point) in [(0.0, 0.0), (600.0, 466.0), (1200.0, 932.0)] {
            assert!((y(row) - point).abs() < 0.01, "row {row} maps to {}", y(row));
        }

        // The same 1200-pixel height for a 20-point-wide crop: the bottom row landed 9 points short of 932
        let wide = plan_zoom(1290, 2796, SCREEN, 10.0, 0.0, 20.0, 932.0).unwrap();
        assert_eq!(wide.out.1, 1200, "{wide:?}");
        assert!((wide.region.1 + 1200.0 / wide.zoom - 932.0).abs() < 0.01, "{wide:?}");

        // The caption and the structured geometry report that same scale
        let (_, caption, geo, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer(&png(1290, 2796), SCREEN, Some((10.0, 0.0, 1.0, 932.0)), "WDA").unwrap()
        });
        assert!((geo.coordinate_scale - 1200.0 / 932.0).abs() < 1e-9, "{geo:?}");
        assert_eq!(
            caption,
            "区域 (10,0) 起 1x932 点,放大 1.29 倍;图中像素 (u,v) 对应屏幕点 (10+u/1.29, 0+v/1.29)(经 WDA)"
        );
    }

    #[test]
    fn streaming_thumbnail_and_rgba16_decode_match_reference() {
        let rgba16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_fn(129, 279, |x, y| {
            image::Rgba([(x as u16) * 400, (y as u16) * 200, 32000, u16::MAX])
        });
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba16(rgba16).write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        let streaming = thumbnail(&bytes).unwrap();
        let (_, combined) = decode_with_thumb(&bytes).unwrap();
        assert_eq!(streaming, combined);
        let reference = thumb_of(&image::load_from_memory(&bytes).unwrap());
        assert!(thumb_diff(&streaming, &reference) <= 1.0, "diff={}", thumb_diff(&streaming, &reference));
    }

    fn png_crc32(kind: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in kind.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&png_crc32(kind, data).to_be_bytes());
    }

    /// Minimal syntactically valid PNG header + empty IDAT + IEND so `png::Decoder::read_info` succeeds.
    fn png_header_only(w: u32, h: u32, bit_depth: u8, color_type: u8, interlace: u8) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, interlace]);
        png_chunk(&mut out, b"IHDR", &ihdr);
        png_chunk(&mut out, b"IDAT", &[]);
        png_chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Minimal JPEG header whose SOF0 declares `w`×`h` and whose SOS carries no data: readable dimensions, never decodable
    fn jpeg_header_only(w: u16, h: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        out
    }

    #[test]
    fn open_streaming_png_preserves_three_state_error_and_fallback_semantics() {
        // 1. Oversized PNG (> MAX_DECODE_PIXELS) must fail closed as Some(Err(..)), never None fallback.
        let oversized = png_header_only(10_000, 10_000, 8, 2, 0);
        let err_open = match open_streaming_png(&oversized) {
            Some(Err(e)) => e,
            Some(Ok(_)) => panic!("oversized PNG must not open"),
            None => panic!("oversized PNG must not fall back to None"),
        };
        assert!(err_open.contains("10000x10000"), "{err_open}");
        assert!(matches!(decode_png_streaming(&oversized, true), Some(Err(_))));
        assert!(matches!(decode_png_streaming(&oversized, false), Some(Err(_))));
        assert!(matches!(thumbnail_png_streaming(&oversized), Some(Err(_))));

        // 2. Corrupt PNG header must also fail closed as Some(Err(..)), not None fallback.
        let corrupt = b"\x89PNG\r\n\x1a\nnot-a-valid-chunk";
        assert!(matches!(open_streaming_png(corrupt), Some(Err(_))));
        assert!(matches!(decode_png_streaming(corrupt, true), Some(Err(_))));
        assert!(matches!(thumbnail_png_streaming(corrupt), Some(Err(_))));

        // 3. Non-PNG bytes (e.g. JPEG) must return None so callers fall back to `image`.
        let non_png = b"\xff\xd8\xff\xe0\x00\x10JFIF";
        assert!(open_streaming_png(non_png).is_none());
        assert!(decode_png_streaming(non_png, true).is_none());
        assert!(thumbnail_png_streaming(non_png).is_none());

        // 4. Interlaced PNG must return None so callers fall back to `image`.
        let interlaced = png_header_only(16, 16, 8, 2, 1);
        assert!(open_streaming_png(&interlaced).is_none());
        assert!(decode_png_streaming(&interlaced, true).is_none());
        assert!(thumbnail_png_streaming(&interlaced).is_none());
    }

    /// 9000×8000 的 Adam7 灰度 PNG（7200 万像素）超过 64M 上限：在因隔行而回退到 `image` 整帧解码之前就拒绝，
    /// 交给 `image` 的格式（JPEG）也一样先只看文件头
    #[test]
    fn oversized_interlaced_png_and_oversized_jpeg_are_rejected_before_full_decode() {
        let big = png_header_only(9000, 8000, 8, 0, 1);
        let err = match open_streaming_png(&big) {
            Some(Err(e)) => e,
            Some(Ok(_)) => panic!("oversized interlaced PNG must not open"),
            None => panic!("oversized interlaced PNG must not fall back to `image`"),
        };
        assert!(err.contains("9000x8000"), "{err}");
        let thumb_err = thumbnail(&big).unwrap_err();
        assert!(thumb_err.contains("9000x8000"), "{thumb_err}");
        let decoded_err = decode_with_thumb(&big).err().expect("oversized PNG must fail");
        assert!(decoded_err.contains("9000x8000"), "{decoded_err}");

        let jpeg = jpeg_header_only(9000, 8000);
        for err in [thumbnail(&jpeg).unwrap_err(), decode_fallback(&jpeg).unwrap_err()] {
            assert!(err.contains("9000x8000"), "{err}");
        }
    }

    /// Pins byte-for-byte SHA-256 hashes captured verbatim from pre-migration `ictl-daemon::imaging` (`2fa6df4`)
    /// across streaming RGBA16 decode, full-screen JPEG, zoomed-region JPEG, fast 3x integer box-filter resize,
    /// `answer_decoded`, and motion thumbnails.
    #[test]
    fn output_bytes_match_pre_migration_sha256_snapshot() {
        use sha2::{Digest, Sha256};

        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();

        let rgba16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_fn(129, 279, |x, y| {
            image::Rgba([(x as u16) * 400, (y as u16) * 200, 32000, u16::MAX])
        });
        let mut png16 = Vec::new();
        DynamicImage::ImageRgba16(rgba16).write_to(&mut Cursor::new(&mut png16), image::ImageFormat::Png).unwrap();
        assert_eq!(hex(&Sha256::digest(&png16)), "48555a31654082b94c4e4f0ba22dab68e5d993218e7d9dabe9c10491a0bdef67");

        let screen = ScreenSize { width: 43.0, height: 93.0 };
        let (full_jpeg, full_cap, full_geo, full_thumb) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || answer(&png16, screen, None, "CoreDevice").unwrap());
        assert_eq!(
            hex(&Sha256::digest(&full_jpeg)),
            "95aaeb5649db40160aee03684c99c09320db9a73aea47ac9388e402d09c4972a"
        );
        assert_eq!(full_cap, "43x93 点,图像像素即点坐标(经 CoreDevice)");
        assert_eq!(
            full_geo,
            ImageGeometry {
                width: 43,
                height: 93,
                point_width: 43.0,
                point_height: 93.0,
                region: ImageRegion { x: 0.0, y: 0.0, width: 43.0, height: 93.0 },
                coordinate_scale: 1.0,
            }
        );
        assert_eq!(
            hex(&Sha256::digest(&full_thumb)),
            "74fc6c6c2952a8adc1ee80652cc68fe360aaf6ecad3fcb4d8dc5804cccf88b26"
        );

        let (reg_jpeg, reg_cap, reg_geo, reg_thumb) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer(&png16, screen, Some((5.0, 10.0, 20.0, 30.0)), "CoreDevice").unwrap()
        });
        assert_eq!(hex(&Sha256::digest(&reg_jpeg)), "b1ce61925cc4254cd236f3a6f271b6fe0330406592ef2696729b67d8fe56bb49");
        assert_eq!(
            reg_cap,
            "区域 (5,10) 起 20x30 点,放大 20 倍;图中像素 (u,v) 对应屏幕点 (5+u/20, 10+v/20)(经 CoreDevice)"
        );
        assert_eq!(
            reg_geo,
            ImageGeometry {
                width: 400,
                height: 600,
                point_width: 43.0,
                point_height: 93.0,
                region: ImageRegion { x: 5.0, y: 10.0, width: 20.0, height: 30.0 },
                coordinate_scale: 20.0,
            }
        );
        assert_eq!(
            hex(&Sha256::digest(&reg_thumb)),
            "74fc6c6c2952a8adc1ee80652cc68fe360aaf6ecad3fcb4d8dc5804cccf88b26"
        );
        assert_eq!(
            hex(&Sha256::digest(thumbnail(&png16).unwrap())),
            "74fc6c6c2952a8adc1ee80652cc68fe360aaf6ecad3fcb4d8dc5804cccf88b26"
        );

        let (decoded, decoded_thumb) = decode_with_thumb(&png16).unwrap();
        assert_eq!(decoded_thumb, full_thumb);
        let (dec_full_jpeg, _, _) = answer_decoded(&decoded, screen, None, "CoreDevice").unwrap();
        let (dec_reg_jpeg, _, _) =
            answer_decoded(&decoded, screen, Some((5.0, 10.0, 20.0, 30.0)), "CoreDevice").unwrap();
        assert_eq!(dec_full_jpeg, full_jpeg);
        assert_eq!(dec_reg_jpeg, reg_jpeg);

        // 1290x2796 -> 430x932 exercises the 3x integer box-filter resize path.
        let rgb8 = image::RgbImage::from_fn(1290, 2796, |x, y| {
            image::Rgb([((x * 3) % 256) as u8, ((y * 5) % 256) as u8, ((x + y) % 256) as u8])
        });
        let mut png8 = Vec::new();
        DynamicImage::ImageRgb8(rgb8).write_to(&mut Cursor::new(&mut png8), image::ImageFormat::Png).unwrap();
        let (box_jpeg, _, _, box_thumb) = answer(&png8, SCREEN, None, "WDA").unwrap();
        assert_eq!(hex(&Sha256::digest(&box_jpeg)), "1482286e5cf639e8d57502de8ab09985a291e04a9fa1396a34a18d1559c0ac45");
        assert_eq!(
            hex(&Sha256::digest(&box_thumb)),
            "b716b7f8879158968fd913934fdbc86f146acc932ada39d60722cf7271c37f92"
        );
    }

    #[test]
    fn grid_overlay_preserves_geometry_and_draws_bilingual_caption() {
        let raw = png(1290, 2796);
        let (base_j, base_cap, base_geo, _) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || answer(&raw, SCREEN, None, "CoreDevice").unwrap());
        let (grid_j, grid_cap_zh, grid_geo, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(&raw, SCREEN, None, "CoreDevice", OverlayOptions { grid: true, ..Default::default() })
                .unwrap()
        });
        assert_eq!(grid_geo, base_geo, "grid must not alter ImageGeometry");
        assert_eq!(jpeg_size(&grid_j), (430, 932), "grid must not alter output dimensions");
        assert_ne!(grid_j, base_j, "grid must modify pixels");
        assert_eq!(grid_cap_zh, format!("{base_cap};网格步长 50 点"));

        let (_, grid_cap_en, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            answer_with_options(&raw, SCREEN, None, "CoreDevice", OverlayOptions { grid: true, ..Default::default() })
                .unwrap()
        });
        assert_eq!(grid_cap_en, "430x932 points, image pixels are point coordinates (via CoreDevice); 50 pt grid");

        // Zoomed region: step adapts to zoom scale and preserves region geometry & pixel size.
        let rect = Some((100.0, 200.0, 120.0, 120.0));
        let (reg_base_j, _, reg_base_geo, _) = answer(&raw, SCREEN, rect, "CoreDevice").unwrap();
        let (reg_grid_j, reg_grid_cap, reg_grid_geo, _) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            answer_with_options(&raw, SCREEN, rect, "CoreDevice", OverlayOptions { grid: true, ..Default::default() })
                .unwrap()
        });
        assert_eq!(reg_grid_geo, reg_base_geo);
        assert_eq!(jpeg_size(&reg_grid_j), (reg_base_geo.width, reg_base_geo.height));
        assert_ne!(reg_grid_j, reg_base_j);
        assert!(reg_grid_cap.ends_with("; 10 pt grid"), "{reg_grid_cap}");
    }

    #[test]
    fn a_grid_without_room_for_a_line_is_not_announced() {
        let geometry = |x, y, side: u32| ImageGeometry {
            width: side,
            height: side,
            point_width: 430.0,
            point_height: 932.0,
            region: ImageRegion { x, y, width: f64::from(side), height: f64::from(side) },
            coordinate_scale: 1.0,
        };
        for (what, geo) in [
            ("between two lines", geometry(101.0, 101.0, 10)),
            ("two pixels", geometry(0.0, 0.0, 2)),
            ("x not a number", geometry(f64::NAN, 0.0, 200)),
            ("y infinite", geometry(0.0, f64::NEG_INFINITY, 200)),
        ] {
            let plain = image::RgbImage::from_pixel(geo.width, geo.height, image::Rgb([30, 120, 210]));
            let mut img = plain.clone();
            let applied = overlay::apply_overlays(&mut img, &geo, &OverlayOptions { grid: true, ..Default::default() });
            assert_eq!(applied.grid_step, None, "{what}");
            assert_eq!(img, plain, "{what}");
        }
    }

    #[test]
    fn hollow_red_crosshair_preserves_center_pixel_and_respects_region_bounds() {
        let orig = image::Rgb([30, 120, 210]);
        let mut rgb = image::RgbImage::from_pixel(430, 932, orig);
        let geo = ImageGeometry {
            width: 430,
            height: 932,
            point_width: 430.0,
            point_height: 932.0,
            region: ImageRegion { x: 0.0, y: 0.0, width: 430.0, height: 932.0 },
            coordinate_scale: 1.0,
        };

        // Tap sits directly on a 50pt grid intersection (150, 250): center pixel must STILL keep exact `orig`.
        let applied = overlay::apply_overlays(
            &mut rgb,
            &geo,
            &OverlayOptions { grid: true, last_tap: Some((150.0, 250.0)), ..Default::default() },
        );
        assert_eq!(applied.grid_step, Some(50.0));
        assert_eq!(applied.marked_tap, Some((150.0, 250.0)));
        assert_eq!(*rgb.get_pixel(150, 250), orig, "center pixel must remain unmodified");

        // Arms at distance 6 from center must be vivid red.
        for (px, py) in [(144, 250), (156, 250), (150, 244), (150, 256)] {
            let p = *rgb.get_pixel(px, py);
            assert!(p[0] > 220 && p[1] < 50 && p[2] < 50, "arm at ({px},{py}) should be red, got {p:?}");
        }

        // Without grid, the entire 5x5 hollow interior around (150, 250) stays untouched.
        let mut rgb_only_tap = image::RgbImage::from_pixel(430, 932, orig);
        let applied = overlay::apply_overlays(
            &mut rgb_only_tap,
            &geo,
            &OverlayOptions { grid: false, last_tap: Some((150.0, 250.0)), ..Default::default() },
        );
        assert_eq!(applied.grid_step, None);
        assert_eq!(applied.marked_tap, Some((150.0, 250.0)));
        for dy in -2..=2i32 {
            for dx in -2..=2i32 {
                assert_eq!(
                    *rgb_only_tap.get_pixel((150 + dx) as u32, (250 + dy) as u32),
                    orig,
                    "hollow center ({dx},{dy}) must remain untouched"
                );
            }
        }

        // Region crop: tap outside region is ignored; tap inside region is drawn and noted in caption.
        let raw = png(1290, 2796);
        let rect = Some((100.0, 200.0, 100.0, 100.0));
        let (base_j, base_cap, _, _) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || answer(&raw, SCREEN, rect, "WDA").unwrap());
        let (out_j, out_cap, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(
                &raw,
                SCREEN,
                rect,
                "WDA",
                OverlayOptions { grid: false, last_tap: Some((50.0, 250.0)), ..Default::default() },
            )
            .unwrap()
        });
        assert_eq!(out_j, base_j, "tap outside region must leave image unchanged");
        assert_eq!(out_cap, base_cap, "tap outside region must leave caption unchanged");

        let (in_j, in_cap_zh, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(
                &raw,
                SCREEN,
                rect,
                "WDA",
                OverlayOptions { grid: false, last_tap: Some((150.0, 250.0)), ..Default::default() },
            )
            .unwrap()
        });
        assert_ne!(in_j, base_j);
        assert_eq!(in_cap_zh, format!("{base_cap};上次落点 (150,250)"));

        let (_, in_cap_en, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            answer_with_options(
                &raw,
                SCREEN,
                rect,
                "WDA",
                OverlayOptions { grid: true, last_tap: Some((150.0, 250.0)), ..Default::default() },
            )
            .unwrap()
        });
        assert!(in_cap_en.ends_with("; 10 pt grid; last tap (150,250)"), "{in_cap_en}");

        // Boundary corners (exact region edge) and non-finite coords must never panic.
        let (_, edge_cap, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            answer_with_options(
                &raw,
                SCREEN,
                rect,
                "WDA",
                OverlayOptions { grid: false, last_tap: Some((200.0, 300.0)), ..Default::default() },
            )
            .unwrap()
        });
        assert!(edge_cap.ends_with("; last tap (200,300)"), "{edge_cap}");

        let (nan_j, nan_cap, _, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(
                &raw,
                SCREEN,
                rect,
                "WDA",
                OverlayOptions { grid: false, last_tap: Some((f64::NAN, 250.0)), ..Default::default() },
            )
            .unwrap()
        });
        assert_eq!(nan_j, base_j);
        assert_eq!(nan_cap, base_cap);
    }

    #[test]
    fn privacy_mask_runs_before_overlays_preserves_geometry_and_skips_out_of_region() {
        // Vivid red image so any leaked unmasked pixel stands out immediately against neutral gray.
        let raw = solid_png_for_test(1290, 2796, [250, 10, 10, 255]);
        let (_, _, base_geo, _) = answer(&raw, SCREEN, None, "CoreDevice").unwrap();

        let banner = MaskRegion {
            rect: ImageRegion { x: 20.0, y: 60.0, width: 390.0, height: 80.0 },
            kind: MaskKind::OtpNotification,
        };
        // Full-screen with grid + last_tap INSIDE the masked banner: center pixel must NOT leak vivid red.
        let (jpeg, cap_zh, geo, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(
                &raw,
                SCREEN,
                None,
                "CoreDevice",
                OverlayOptions { grid: true, last_tap: Some((150.0, 100.0)), masks: vec![banner.clone()] },
            )
            .unwrap()
        });
        assert_eq!(geo, base_geo, "privacy mask must preserve ImageGeometry");
        assert!(cap_zh.contains("已遮罩 1 处隐私区域（验证码通知）"), "{cap_zh}");
        let decoded = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        let center = *decoded.get_pixel(150, 100);
        // After JPEG compression of neutral gray ~120, R/G/B must stay close and nowhere near vivid red (250, 10, 10).
        assert!(
            center[0].abs_diff(center[1]) < 15 && center[1].abs_diff(center[2]) < 15,
            "last_tap center inside mask must stay neutral gray (not leak original red pixel), got {center:?}"
        );
        // Cyan grid line drawn ON TOP of the mask at x=100, y=100 must remain readable (blue > red).
        let on_grid = *decoded.get_pixel(100, 100);
        assert!(on_grid[2] > on_grid[0] + 20, "grid line over mask must stay legible, got {on_grid:?}");

        // Zoomed region completely below the top banner: mask must be skipped and NOT announced in caption.
        let lower_rect = Some((0.0, 400.0, 200.0, 200.0));
        let (base_low_j, base_low_cap, base_low_geo, _) =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || answer(&raw, SCREEN, lower_rect, "CoreDevice").unwrap());
        let (low_j, low_cap, low_geo, _) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            answer_with_options(
                &raw,
                SCREEN,
                lower_rect,
                "CoreDevice",
                OverlayOptions { grid: false, last_tap: None, masks: vec![banner] },
            )
            .unwrap()
        });
        assert_eq!(low_geo, base_low_geo);
        assert_eq!(low_cap, base_low_cap, "out-of-region mask must not alter caption");
        assert_eq!(low_j, base_low_j, "out-of-region mask must not alter pixels");
    }

    fn encode_png_with(
        w: u32,
        h: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        data: &[u8],
        palette: Option<&[u8]>,
        trns: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(color);
        enc.set_depth(depth);
        if let Some(p) = palette {
            enc.set_palette(p);
        }
        if let Some(t) = trns {
            enc.set_trns(t);
        }
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        drop(writer);
        out
    }

    /// Reference box downscaler matching pre-optimization integer math for independent verification.
    fn reference_box_downscale(src: &image::RgbImage, dst_w: u32, dst_h: u32, scale: usize) -> image::RgbImage {
        let area = (scale * scale) as u32;
        let half = area / 2;
        image::RgbImage::from_fn(dst_w, dst_h, |dx, dy| {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            for ky in 0..scale as u32 {
                for kx in 0..scale as u32 {
                    let p = src.get_pixel(dx * scale as u32 + kx, dy * scale as u32 + ky).0;
                    r += u32::from(p[0]);
                    g += u32::from(p[1]);
                    b += u32::from(p[2]);
                }
            }
            image::Rgb([((r + half) / area) as u8, ((g + half) / area) as u8, ((b + half) / area) as u8])
        })
    }

    #[test]
    fn fused_streaming_answer_matches_decoded_across_color_types_depths_and_scales() {
        // Test 1x, 2x, 3x, 4x, fractional, and landscape dimensions across all streaming color types.
        let cases: &[(u32, u32, ScreenSize)] = &[
            (24, 36, ScreenSize { width: 24.0, height: 36.0 }),  // 1x
            (48, 72, ScreenSize { width: 24.0, height: 36.0 }),  // 2x
            (72, 108, ScreenSize { width: 24.0, height: 36.0 }), // 3x
            (96, 144, ScreenSize { width: 24.0, height: 36.0 }), // 4x
            (60, 90, ScreenSize { width: 24.0, height: 36.0 }),  // 2.5x fractional
            (108, 72, ScreenSize { width: 24.0, height: 36.0 }), // 3x landscape swap
        ];

        for &(w, h, screen) in cases {
            let n = (w * h) as usize;
            let rgb8: Vec<u8> = (0..n)
                .flat_map(|i| {
                    let x = (i % w as usize) as u8;
                    let y = (i / w as usize) as u8;
                    [x.wrapping_mul(11), y.wrapping_mul(7), x.wrapping_add(y).wrapping_mul(5)]
                })
                .collect();
            let rgba8: Vec<u8> = rgb8.as_chunks::<3>().0.iter().flat_map(|c| [c[0], c[1], c[2], 200]).collect();
            let gray8: Vec<u8> = (0..n).map(|i| ((i * 19 + 7) % 256) as u8).collect();
            let graya8: Vec<u8> = gray8.iter().flat_map(|&g| [g, 180]).collect();

            let to16 = |b: &[u8]| -> Vec<u8> { b.iter().flat_map(|&v| [v, v.wrapping_mul(3)]).collect() };
            let palette: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i.wrapping_mul(3)]).collect();
            let trns: Vec<u8> = (0..16u8).map(|i| i * 16).collect();
            let indexed: Vec<u8> = (0..n).map(|i| (i * 13 % 256) as u8).collect();

            let pngs: [(&str, Vec<u8>); 10] = [
                ("rgb8", encode_png_with(w, h, png::ColorType::Rgb, png::BitDepth::Eight, &rgb8, None, None)),
                ("rgba8", encode_png_with(w, h, png::ColorType::Rgba, png::BitDepth::Eight, &rgba8, None, None)),
                ("gray8", encode_png_with(w, h, png::ColorType::Grayscale, png::BitDepth::Eight, &gray8, None, None)),
                (
                    "graya8",
                    encode_png_with(w, h, png::ColorType::GrayscaleAlpha, png::BitDepth::Eight, &graya8, None, None),
                ),
                ("rgb16", encode_png_with(w, h, png::ColorType::Rgb, png::BitDepth::Sixteen, &to16(&rgb8), None, None)),
                (
                    "rgba16",
                    encode_png_with(w, h, png::ColorType::Rgba, png::BitDepth::Sixteen, &to16(&rgba8), None, None),
                ),
                (
                    "gray16",
                    encode_png_with(w, h, png::ColorType::Grayscale, png::BitDepth::Sixteen, &to16(&gray8), None, None),
                ),
                (
                    "graya16",
                    encode_png_with(
                        w,
                        h,
                        png::ColorType::GrayscaleAlpha,
                        png::BitDepth::Sixteen,
                        &to16(&graya8),
                        None,
                        None,
                    ),
                ),
                (
                    "indexed",
                    encode_png_with(
                        w,
                        h,
                        png::ColorType::Indexed,
                        png::BitDepth::Eight,
                        &indexed,
                        Some(&palette),
                        None,
                    ),
                ),
                (
                    "indexed_trns",
                    encode_png_with(
                        w,
                        h,
                        png::ColorType::Indexed,
                        png::BitDepth::Eight,
                        &indexed,
                        Some(&palette),
                        Some(&trns),
                    ),
                ),
            ];

            for (label, bytes) in &pngs {
                let (decoded, dec_thumb) = decode_with_thumb(bytes).unwrap();
                let standalone_thumb = thumbnail(bytes).unwrap();
                assert_eq!(standalone_thumb, dec_thumb, "{label} {w}x{h} thumbnail mismatch");

                // Full screen: fused streaming path must be byte-exact with decode_with_thumb + answer_decoded.
                let (j_ans, c_ans, g_ans, t_ans) = answer(bytes, screen, None, "CoreDevice").unwrap();
                let (j_dec, c_dec, g_dec) = answer_decoded(&decoded, screen, None, "CoreDevice").unwrap();
                assert_eq!(j_ans, j_dec, "{label} {w}x{h} full jpeg mismatch");
                assert_eq!(c_ans, c_dec, "{label} {w}x{h} full caption mismatch");
                assert_eq!(g_ans, g_dec, "{label} {w}x{h} full geometry mismatch");
                assert_eq!(t_ans, dec_thumb, "{label} {w}x{h} full thumb mismatch");

                // Also cross-check specialized box downscaler against the naive reference for 2x/3x/4x.
                let (dw, dh) = oriented(w, h, screen);
                if let Some(scale) = exact_box_scale(w, h, dw, dh)
                    && let DynamicImage::ImageRgb8(src_rgb) = &decoded.0
                {
                    let fast = resize_rgb8_fast(src_rgb, dw, dh);
                    let expected = reference_box_downscale(src_rgb, dw, dh, scale);
                    assert_eq!(fast.as_raw(), expected.as_raw(), "{label} {w}x{h} box{scale} pixel mismatch");
                }

                // Region streaming crop: compare raw cropped RGB pixels & thumbnail across all 60 combinations
                // directly (avoiding 120 slow 600px debug CatmullRom+JPEG upscales), plus run full end-to-end
                // region JPEG checks on representative color/depth combinations.
                let rect = (4.0, 6.0, 12.0, 18.0);
                let plan = plan_zoom(w, h, screen, rect.0, rect.1, rect.2, rect.3).unwrap();
                let stream = open_streaming_png(bytes).unwrap().unwrap();
                let (stream_crop, crop_thumb) = stream_crop_with_thumb(stream, plan.crop).unwrap();
                let expected_crop = decoded.0.crop_imm(plan.crop.0, plan.crop.1, plan.crop.2, plan.crop.3).into_rgb8();
                assert_eq!(stream_crop.as_raw(), expected_crop.as_raw(), "{label} {w}x{h} stream crop mismatch");
                assert_eq!(crop_thumb, dec_thumb, "{label} {w}x{h} stream crop thumb mismatch");

                if (w, h) == (72, 108) && matches!(*label, "rgb8" | "rgba16" | "gray16" | "indexed_trns") {
                    let (rj_ans, rc_ans, rg_ans, rt_ans) = answer(bytes, screen, Some(rect), "CoreDevice").unwrap();
                    let (rj_dec, rc_dec, rg_dec) = answer_decoded(&decoded, screen, Some(rect), "CoreDevice").unwrap();
                    assert_eq!(rj_ans, rj_dec, "{label} {w}x{h} region jpeg mismatch");
                    assert_eq!(rc_ans, rc_dec, "{label} {w}x{h} region caption mismatch");
                    assert_eq!(rg_ans, rg_dec, "{label} {w}x{h} region geometry mismatch");
                    assert_eq!(rt_ans, dec_thumb, "{label} {w}x{h} region thumb mismatch");
                }
            }
        }
    }

    #[test]
    fn region_zoom_zero_copy_subimage_and_box_subrect_match_reference() {
        // 1200x1600 image on 400x533 screen (~3x) to exercise all three region_of branches:
        // 1) 1x crop (p.out == (cw, ch), SubImage direct JPEG)
        // 2) upscaled crop (long < 600, CatmullRom)
        // 3) fractional downscale (long > 1200, Triangle)
        let img = image::RgbImage::from_fn(1200, 1600, |x, y| {
            image::Rgb([((x * 5 + y) % 256) as u8, ((y * 3) % 256) as u8, ((x ^ y) % 256) as u8])
        });
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let screen = ScreenSize { width: 400.0, height: 533.0 };
        let (decoded, thumb_dec) = decode_with_thumb(&png_bytes).unwrap();

        for rect in [
            (40.0, 60.0, 220.0, 250.0), // cw=660, ch=750 -> p.out == (cw, ch), no resize
            (10.0, 20.0, 40.0, 30.0),   // cw=120, ch=90 -> upscaled to long=600
            (0.0, 0.0, 400.0, 500.0),   // cw=1200, ch=1501 -> downscaled to long=1200
        ] {
            let (j_ans, c_ans, g_ans, t_ans) = answer(&png_bytes, screen, Some(rect), "CoreDevice").unwrap();
            let (j_dec, c_dec, g_dec) = answer_decoded(&decoded, screen, Some(rect), "CoreDevice").unwrap();
            assert_eq!(j_ans, j_dec, "rect={rect:?} jpeg mismatch");
            assert_eq!(c_ans, c_dec, "rect={rect:?} caption mismatch");
            assert_eq!(g_ans, g_dec, "rect={rect:?} geometry mismatch");
            assert_eq!(t_ans, thumb_dec, "rect={rect:?} thumb mismatch");
        }

        // Exact 2x integer box-downscale of a non-zero-offset sub-rectangle:
        // 2600x2600 image on 650x650 screen (4 px/pt); region (25, 25, 600, 600) crops (100, 100, 2400, 2400)
        // and plan_zoom caps long side at 1200 -> exact 2x sub-rect box downscale.
        let big = image::RgbImage::from_fn(2600, 2600, |x, y| {
            image::Rgb([((x * 7) % 256) as u8, ((y * 11) % 256) as u8, ((x + y * 3) % 256) as u8])
        });
        let big_decoded = DecodedImage(DynamicImage::ImageRgb8(big.clone()));
        let big_screen = ScreenSize { width: 650.0, height: 650.0 };
        let (j_sub, _, geo_sub) =
            answer_decoded(&big_decoded, big_screen, Some((25.0, 25.0, 600.0, 600.0)), "CoreDevice").unwrap();
        assert_eq!((geo_sub.width, geo_sub.height), (1200, 1200));

        let ref_crop = image::imageops::crop_imm(&big, 100, 100, 2400, 2400).to_image();
        let ref_scaled = reference_box_downscale(&ref_crop, 1200, 1200, 2);
        let ref_jpeg = jpeg_rgb_view(&ref_scaled, 90).unwrap();
        assert_eq!(j_sub, ref_jpeg, "2x sub-rect box downscale must match reference");

        // Non-Rgb8 DecodedImage (Rgba8 via test hook) works for both full-screen and region paths.
        let rgba_dec = solid_decoded_for_test(40, 80, [10, 20, 30, 255]);
        let (jf, _, gf) = answer_decoded(&rgba_dec, ScreenSize { width: 20.0, height: 40.0 }, None, "WDA").unwrap();
        assert_eq!((gf.width, gf.height), (20, 40));
        assert_eq!(jpeg_size(&jf), (20, 40));
        let (jr, _, gr) =
            answer_decoded(&rgba_dec, ScreenSize { width: 20.0, height: 40.0 }, Some((0.0, 0.0, 10.0, 20.0)), "WDA")
                .unwrap();
        assert_eq!(jpeg_size(&jr), (gr.width, gr.height));
    }

    #[test]
    fn fallback_paths_handle_jpeg_and_interlaced_png() {
        // Non-PNG (JPEG) input falls back cleanly through `image`.
        let src = image::RgbImage::from_fn(90, 180, |x, y| image::Rgb([(x * 2) as u8, y as u8, 120]));
        let jpeg_in = jpeg_rgb_view(&src, 90).unwrap();
        let screen = ScreenSize { width: 30.0, height: 60.0 };
        let (j_ans, _, g_ans, t_ans) = answer(&jpeg_in, screen, None, "WDA").unwrap();
        assert_eq!((g_ans.width, g_ans.height), (30, 60));
        assert_eq!(jpeg_size(&j_ans), (30, 60));
        assert_eq!(t_ans.len(), (THUMB_W * THUMB_H) as usize);
        assert_eq!(thumbnail(&jpeg_in).unwrap(), t_ans);

        // Interlaced 2x2 Adam7 RGB8 PNG falls back cleanly through `image`.
        // Passes for 2x2: pass 1 (1x1 at (0,0)), pass 6 (1x1 at (1,0)), pass 7 (2x1 at y=1).
        let raw_adam7: [u8; 15] = [
            0, 10, 20, 30, // pass 1: (0,0)
            0, 40, 50, 60, // pass 6: (1,0)
            0, 70, 80, 90, 100, 110, 120, // pass 7: (0,1), (1,1)
        ];
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in &raw_adam7 {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        let adler = (s2 << 16) | s1;
        let mut zlib = vec![0x78, 0x01, 0x01]; // zlib header + final stored block
        let len = raw_adam7.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw_adam7);
        zlib.extend_from_slice(&adler.to_be_bytes());
        let mut interlaced = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 1]); // 8-bit RGB, Adam7 interlaced
        png_chunk(&mut interlaced, b"IHDR", &ihdr);
        png_chunk(&mut interlaced, b"IDAT", &zlib);
        png_chunk(&mut interlaced, b"IEND", &[]);

        assert!(open_streaming_png(&interlaced).is_none());
        let (j_int, _, g_int, t_int) =
            answer(&interlaced, ScreenSize { width: 2.0, height: 2.0 }, None, "WDA").unwrap();
        assert_eq!((g_int.width, g_int.height), (2, 2));
        assert_eq!(jpeg_size(&j_int), (2, 2));
        assert_eq!(thumbnail(&interlaced).unwrap(), t_int);
    }

    #[test]
    fn truncated_png_fails_closed_on_streaming_full_and_region_paths() {
        let full_png = png(90, 180);
        // Keep header + partial IDAT so `read_info` succeeds, then fail mid-stream.
        let truncated = &full_png[..full_png.len().min(64)];
        let screen = ScreenSize { width: 30.0, height: 60.0 };
        assert!(answer(truncated, screen, None, "CoreDevice").is_err());
        assert!(answer(truncated, screen, Some((0.0, 0.0, 10.0, 10.0)), "CoreDevice").is_err());
        assert!(decode_with_thumb(truncated).is_err());
        assert!(thumbnail(truncated).is_err());
    }

    #[test]
    fn thumb_motion_matches_naive_reference_and_mostly_blank_breaks_ties_upwards() {
        fn ref_thumb_motion(a: &[u8], b: &[u8]) -> Motion {
            let mean = if a.len() != b.len() || a.is_empty() {
                255.0
            } else {
                a.iter().zip(b).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / a.len() as f64
            };
            if a.len() != b.len() || a.len() != (THUMB_W * THUMB_H) as usize {
                return Motion { mean, max_tile: mean };
            }
            let (w, h) = (THUMB_W as usize, THUMB_H as usize);
            let mut max_tile = 0f64;
            for ty in (0..h).step_by(TILE) {
                for tx in (0..w).step_by(TILE) {
                    let (mut sum, mut n) = (0u32, 0u32);
                    for y in ty..(ty + TILE).min(h) {
                        for x in tx..(tx + TILE).min(w) {
                            sum += u32::from(a[y * w + x].abs_diff(b[y * w + x]));
                            n += 1;
                        }
                    }
                    max_tile = max_tile.max(f64::from(sum) / f64::from(n));
                }
            }
            Motion { mean, max_tile }
        }

        let len = (THUMB_W * THUMB_H) as usize;
        let a: Vec<u8> = (0..len).map(|i| ((i * 73 + 11) % 256) as u8).collect();
        let b: Vec<u8> = (0..len).map(|i| ((i * 37 + 91) % 256) as u8).collect();
        let m_fast = thumb_motion(&a, &b);
        let m_ref = ref_thumb_motion(&a, &b);
        assert!((m_fast.mean - m_ref.mean).abs() < 1e-12, "fast={m_fast:?} ref={m_ref:?}");
        assert!((m_fast.max_tile - m_ref.max_tile).abs() < 1e-12, "fast={m_fast:?} ref={m_ref:?}");

        // Edge sizes for thumb_motion
        assert_eq!(thumb_motion(&[], &[]), ref_thumb_motion(&[], &[]));
        assert_eq!(thumb_motion(&[1, 2, 3], &[1, 2]), ref_thumb_motion(&[1, 2, 3], &[1, 2]));
        assert_eq!(thumb_motion(&[10, 20, 30], &[15, 25, 45]), ref_thumb_motion(&[10, 20, 30], &[15, 25, 45]));

        // Tie-breaking for mostly_blank:
        // 50 occurrences of 10 and 50 occurrences of 200 plus 25 occurrences of 205 -> mode must pick 200 (higher
        // index on equal count, matching `Iterator::max_by_key`), putting 200+205 at 75/125 = 60% (< 70%).
        let mut tie = Vec::new();
        tie.extend(std::iter::repeat_n(10u8, 50));
        tie.extend(std::iter::repeat_n(200u8, 50));
        tie.extend(std::iter::repeat_n(205u8, 25));
        assert!(!mostly_blank(&tie));

        // Flip so the higher tied value (200) has enough neighbors to cross 70% while lower (10) does not.
        let mut tie_blank = Vec::new();
        tie_blank.extend(std::iter::repeat_n(10u8, 40));
        tie_blank.extend(std::iter::repeat_n(200u8, 40));
        tie_blank.extend(std::iter::repeat_n(205u8, 35)); // 75 / 115 = 65.2%
        tie_blank.extend(std::iter::repeat_n(206u8, 10)); // 85 / 125 = 68.0%
        tie_blank.extend(std::iter::repeat_n(207u8, 10)); // 95 / 135 = 70.37% >= 70%
        assert!(mostly_blank(&tie_blank));
    }
}
