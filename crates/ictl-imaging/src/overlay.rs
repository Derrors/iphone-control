//! Pure in-memory visual overlays for screenshots: a point-coordinate grid with an embedded 5×7 bitmap font
//! and a hollow red crosshair marking the last tap point. Drawn inside the existing image dimensions so pixel
//! sizes and [`ImageGeometry`] coordinate formulas never change.

use ictl_types::ImageGeometry;
use image::{Rgb, RgbImage};

use crate::mask::MaskRegion;

/// Optional visual guides and privacy masks drawn onto a formatted screenshot without changing its dimensions or
/// coordinate mapping.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayOptions {
    /// Draw semi-transparent point-coordinate grid lines and edge `pt` tick numbers.
    pub grid: bool,
    /// When `Some((x, y))` in screen points falls inside the rendered screen or region, draw a hollow red crosshair
    /// around that point while preserving the original center pixel (after any privacy masks are applied).
    pub last_tap: Option<(f64, f64)>,
    /// Screen-point rectangles covered with opaque neutral-gray privacy masks before grid/crosshair overlays.
    pub masks: Vec<MaskRegion>,
}

impl OverlayOptions {
    pub(crate) fn is_empty(&self) -> bool {
        !self.grid && self.last_tap.is_none() && self.masks.is_empty()
    }
}

/// Summary of which overlays actually rendered onto the image (used to append bilingual caption notes).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct OverlayApplied {
    pub grid_step: Option<f64>,
    pub marked_tap: Option<(f64, f64)>,
}

/// 5×7 bitmap glyphs for digits `'0'..='9'` (bit 4 = leftmost pixel, bit 0 = rightmost pixel).
const DIGITS_5X7: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111], // 2
    [0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100], // 9
];

const GLYPH_W: i32 = 5;
const GLYPH_H: i32 = 7;
const GLYPH_GAP: i32 = 1;
const LABEL_PAD: i32 = 1;

/// Semi-transparent cyan-blue grid line color, legible on both light and dark UI backgrounds and distinct from red.
const GRID_COLOR: [u8; 3] = [0, 165, 255];
/// Alpha in `0..=255` (~0.42) for grid lines.
const GRID_ALPHA: u16 = 108;
/// Alpha in `0..=255` (~0.65) for the dark backdrop behind edge tick numbers.
const LABEL_BG_ALPHA: u16 = 166;
const LABEL_FG: [u8; 3] = [255, 255, 255];

const CROSSHAIR_RED: [u8; 3] = [245, 30, 30];
const CROSSHAIR_HALO: [u8; 3] = [255, 255, 255];
const CROSSHAIR_HALO_ALPHA: u16 = 192;
const CROSSHAIR_ARM_START: i32 = 3;
const CROSSHAIR_ARM_END: i32 = 12;

const GRID_STEPS: [f64; 9] = [1.0, 2.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0, 200.0];
const TARGET_GRID_PX: f64 = 50.0;
const MIN_FALLBACK_GRID_PX: f64 = 20.0;

#[inline]
fn blend_pixel(img: &mut RgbImage, x: i32, y: i32, color: [u8; 3], alpha: u16) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let px = img.get_pixel_mut(x as u32, y as u32);
    let inv = 255u16 - alpha;
    px[0] = ((u16::from(px[0]) * inv + u16::from(color[0]) * alpha + 127) / 255) as u8;
    px[1] = ((u16::from(px[1]) * inv + u16::from(color[1]) * alpha + 127) / 255) as u8;
    px[2] = ((u16::from(px[2]) * inv + u16::from(color[2]) * alpha + 127) / 255) as u8;
}

#[inline]
fn set_pixel(img: &mut RgbImage, x: i32, y: i32, color: [u8; 3]) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    *img.get_pixel_mut(x as u32, y as u32) = Rgb(color);
}

fn has_interior_line(start: f64, span: f64, out_px: u32, step: f64) -> bool {
    if out_px <= 2 || !span.is_finite() || span <= 0.0 {
        return false;
    }
    let scale = f64::from(out_px) / span;
    let k0 = (start / step).ceil() as i64;
    let k1 = ((start + span) / step).floor() as i64;
    for k in k0..=k1 {
        let px = ((k as f64 * step - start) * scale).round() as i32;
        if px > 0 && px < out_px as i32 - 1 {
            return true;
        }
    }
    false
}

/// Picks a clean point step so grid lines stay comfortably spaced (~50 px+ apart) on both full-screen
/// screenshots and zoomed regions.
pub(crate) fn choose_grid_step(geometry: &ImageGeometry) -> f64 {
    let rw = geometry.region.width;
    let rh = geometry.region.height;
    let scale_x = if rw > 0.0 { f64::from(geometry.width) / rw } else { 1.0 };
    let scale_y = if rh > 0.0 { f64::from(geometry.height) / rh } else { 1.0 };
    let scale = scale_x.min(scale_y);

    let mut step = GRID_STEPS.iter().copied().find(|&s| s * scale >= TARGET_GRID_PX).unwrap_or(200.0);

    // On very small synthetic viewports where the default step places zero interior lines, step down while
    // keeping enough pixel spacing for legible tick labels.
    if !has_interior_line(geometry.region.x, rw, geometry.width, step)
        && !has_interior_line(geometry.region.y, rh, geometry.height, step)
    {
        for &cand in GRID_STEPS.iter().rev() {
            if cand < step
                && cand * scale >= MIN_FALLBACK_GRID_PX
                && (has_interior_line(geometry.region.x, rw, geometry.width, cand)
                    || has_interior_line(geometry.region.y, rh, geometry.height, cand))
            {
                step = cand;
                break;
            }
        }
    }
    step
}

fn draw_number_label(img: &mut RgbImage, x0: i32, y0: i32, text: &str) -> Option<(i32, i32)> {
    let digits: Vec<usize> = text.bytes().filter(|b| b.is_ascii_digit()).map(|b| (b - b'0') as usize).collect();
    if digits.is_empty() {
        return None;
    }
    let text_w = digits.len() as i32 * GLYPH_W + (digits.len() as i32 - 1) * GLYPH_GAP;
    let box_w = text_w + LABEL_PAD * 2;
    let box_h = GLYPH_H + LABEL_PAD * 2;
    let (w, h) = (img.width() as i32, img.height() as i32);
    if x0 < 0 || y0 < 0 || x0 + box_w > w || y0 + box_h > h {
        return None;
    }
    for py in y0..y0 + box_h {
        for px in x0..x0 + box_w {
            blend_pixel(img, px, py, [0, 0, 0], LABEL_BG_ALPHA);
        }
    }
    let mut gx = x0 + LABEL_PAD;
    let gy = y0 + LABEL_PAD;
    for d in digits {
        let glyph = DIGITS_5X7[d];
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..GLYPH_W {
                if (bits >> (GLYPH_W - 1 - col)) & 1 != 0 {
                    set_pixel(img, gx + col, gy + row as i32, LABEL_FG);
                }
            }
        }
        gx += GLYPH_W + GLYPH_GAP;
    }
    Some((box_w, box_h))
}

/// Returns the step in points, or `None` when no line fits in the image
fn draw_grid(img: &mut RgbImage, geometry: &ImageGeometry) -> Option<f64> {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let r = geometry.region;
    if w <= 2
        || h <= 2
        || ![r.x, r.y, r.width, r.height].into_iter().all(f64::is_finite)
        || r.width <= 0.0
        || r.height <= 0.0
    {
        return None;
    }
    let step = choose_grid_step(geometry);
    let (rx, ry) = (r.x, r.y);
    let scale_x = f64::from(geometry.width) / geometry.region.width;
    let scale_y = f64::from(geometry.height) / geometry.region.height;

    let kx0 = (rx / step).ceil() as i64;
    let kx1 = ((rx + geometry.region.width) / step).floor() as i64;
    let ky0 = (ry / step).ceil() as i64;
    let ky1 = ((ry + geometry.region.height) / step).floor() as i64;

    // Collect line positions so vertical + horizontal intersections are blended once rather than double-tinted.
    let mut xs = Vec::new();
    for k in kx0..=kx1 {
        let pt = k as f64 * step;
        let u = ((pt - rx) * scale_x).round() as i32;
        if u > 0 && u < w - 1 && xs.last().is_none_or(|&(prev, _)| prev != u) {
            xs.push((u, pt.round() as i64));
        }
    }
    let mut ys = Vec::new();
    for k in ky0..=ky1 {
        let pt = k as f64 * step;
        let v = ((pt - ry) * scale_y).round() as i32;
        if v > 0 && v < h - 1 && ys.last().is_none_or(|&(prev, _)| prev != v) {
            ys.push((v, pt.round() as i64));
        }
    }

    if xs.is_empty() && ys.is_empty() {
        return None;
    }

    for &(u, _) in &xs {
        for y in 0..h {
            blend_pixel(img, u, y, GRID_COLOR, GRID_ALPHA);
        }
    }
    for &(v, _) in &ys {
        let mut xi = 0usize;
        for x in 0..w {
            while xi < xs.len() && xs[xi].0 < x {
                xi += 1;
            }
            if xi < xs.len() && xs[xi].0 == x {
                continue;
            }
            blend_pixel(img, x, v, GRID_COLOR, GRID_ALPHA);
        }
    }

    // Reserve a small top-left margin so top-edge X labels and left-edge Y labels never collide.
    let top_y = 2;
    let left_x = 2;
    let min_x_label = 28;
    let min_y_label = top_y + GLYPH_H + LABEL_PAD * 2 + 2;

    let mut last_x_end = min_x_label;
    for &(u, pt) in &xs {
        if pt < 0 {
            continue;
        }
        let text = pt.to_string();
        let box_w = text.len() as i32 * GLYPH_W + (text.len() as i32 - 1) * GLYPH_GAP + LABEL_PAD * 2;
        let lx = if u + 2 + box_w < w { u + 2 } else { u - 1 - box_w };
        if lx >= last_x_end
            && let Some((bw, _)) = draw_number_label(img, lx, top_y, &text)
        {
            last_x_end = lx + bw + 3;
        }
    }

    let mut last_y_end = min_y_label;
    for &(v, pt) in &ys {
        if pt < 0 {
            continue;
        }
        let text = pt.to_string();
        let box_h = GLYPH_H + LABEL_PAD * 2;
        let ly = if v + 2 + box_h < h { v + 2 } else { v - 1 - box_h };
        if ly >= last_y_end
            && let Some((_, bh)) = draw_number_label(img, left_x, ly, &text)
        {
            last_y_end = ly + bh + 3;
        }
    }

    Some(step)
}

/// Maps `(tx, ty)` in screen points to output pixel coordinates when it lies within `geometry.region`.
fn map_point_in_region(tx: f64, ty: f64, geometry: &ImageGeometry) -> Option<(i32, i32)> {
    if !tx.is_finite() || !ty.is_finite() {
        return None;
    }
    let r = geometry.region;
    if !r.width.is_finite()
        || !r.height.is_finite()
        || r.width <= 0.0
        || r.height <= 0.0
        || geometry.width == 0
        || geometry.height == 0
    {
        return None;
    }
    if tx < r.x || tx > r.x + r.width || ty < r.y || ty > r.y + r.height {
        return None;
    }
    let scale_x = f64::from(geometry.width) / r.width;
    let scale_y = f64::from(geometry.height) / r.height;
    let cx = ((tx - r.x) * scale_x).round() as i32;
    let cy = ((ty - r.y) * scale_y).round() as i32;
    Some((cx.clamp(0, geometry.width as i32 - 1), cy.clamp(0, geometry.height as i32 - 1)))
}

fn draw_crosshair(img: &mut RgbImage, cx: i32, cy: i32) {
    // White contrast halo flanking the arms (stays strictly outside the hollow 5x5 center).
    for d in (CROSSHAIR_ARM_START + 1)..CROSSHAIR_ARM_END {
        blend_pixel(img, cx - d, cy - 1, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx - d, cy + 1, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx + d, cy - 1, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx + d, cy + 1, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx - 1, cy - d, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx + 1, cy - d, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx - 1, cy + d, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
        blend_pixel(img, cx + 1, cy + d, CROSSHAIR_HALO, CROSSHAIR_HALO_ALPHA);
    }
    // Crisp hollow red arms: center `(cx, cy)` and `|dx|, |dy| < CROSSHAIR_ARM_START` stay untouched.
    for d in CROSSHAIR_ARM_START..=CROSSHAIR_ARM_END {
        set_pixel(img, cx - d, cy, CROSSHAIR_RED);
        set_pixel(img, cx + d, cy, CROSSHAIR_RED);
        set_pixel(img, cx, cy - d, CROSSHAIR_RED);
        set_pixel(img, cx, cy + d, CROSSHAIR_RED);
    }
}

/// Applies any requested visual guides in-place without changing `img`'s dimensions.
/// Callers MUST apply [`crate::mask::apply_masks`] before calling this function so `saved_center` never preserves an
/// unmasked pixel inside a privacy-masked region.
pub(crate) fn apply_overlays(img: &mut RgbImage, geometry: &ImageGeometry, opts: &OverlayOptions) -> OverlayApplied {
    let mut applied = OverlayApplied::default();
    if !opts.grid && opts.last_tap.is_none() {
        return applied;
    }
    let tap_px = opts.last_tap.and_then(|(tx, ty)| map_point_in_region(tx, ty, geometry).map(|px| (tx, ty, px)));
    // Preserve the exact pre-overlay center pixel even if a grid line intersects the last-tap coordinate.
    let saved_center = tap_px.map(|(_, _, (cx, cy))| (cx as u32, cy as u32, *img.get_pixel(cx as u32, cy as u32)));

    if opts.grid {
        applied.grid_step = draw_grid(img, geometry);
    }
    if let Some((tx, ty, (cx, cy))) = tap_px {
        draw_crosshair(img, cx, cy);
        if let Some((ux, uy, orig)) = saved_center {
            *img.get_pixel_mut(ux, uy) = orig;
        }
        applied.marked_tap = Some((tx, ty));
    }
    applied
}
