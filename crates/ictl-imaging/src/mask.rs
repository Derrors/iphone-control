//! In-memory RGB8 privacy masks drawn before coordinate overlays and JPEG encoding (`1A`).
//!
//! Covers OTP notification banners, protected-app notification banners, and protected-app cards in the iOS App
//! Switcher with opaque neutral-gray boxes (`R == G == B`) clipped strictly to [`ImageGeometry::region`] without
//! altering output image dimensions or coordinate formulas.

use ictl_types::{ImageGeometry, ImageRegion};
use image::{Rgb, RgbImage};

/// Why a screen region is masked in a screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskKind {
    OtpNotification,
    ProtectedNotification,
    ProtectedAppCard,
}

/// Screen-point rectangle to cover with an opaque privacy mask before JPEG encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct MaskRegion {
    /// Rectangle in screen points (`x`, `y`, `width`, `height`).
    pub rect: ImageRegion,
    pub kind: MaskKind,
}

/// Count of masks that actually intersected the rendered image region and were drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppliedMasks {
    pub total: usize,
    pub otp_notifications: usize,
    pub protected_notifications: usize,
    pub protected_app_cards: usize,
}

impl AppliedMasks {
    /// Bilingual caption suffix describing the applied privacy masks (empty when `total == 0`).
    pub fn caption_note(&self) -> String {
        if self.total == 0 {
            return String::new();
        }
        let mut kinds_zh = Vec::new();
        let mut kinds_en = Vec::new();
        if self.otp_notifications > 0 {
            kinds_zh.push("验证码通知");
            kinds_en.push("OTP notification");
        }
        if self.protected_notifications > 0 {
            kinds_zh.push("受保护应用通知");
            kinds_en.push("protected app notification");
        }
        if self.protected_app_cards > 0 {
            kinds_zh.push("受保护应用卡片");
            kinds_en.push("protected app card");
        }
        let zh_kind = kinds_zh.join("、");
        let en_kind = kinds_en.join(", ");
        ictl_l10n::trf!("；已遮罩 {} 处隐私区域（{zh_kind}）", "; masked {} privacy region(s) ({en_kind})", self.total)
    }
}

/// Solid neutral gray fill (`R == G == B`).
const MASK_FILL: [u8; 3] = [120, 120, 120];
/// Subtle neutral gray diagonal hatch (`R == G == B`) so masked blocks are visually obvious while remaining pure neutral gray.
const MASK_HATCH: [u8; 3] = [112, 112, 112];
/// 2 px dark neutral gray border (`R == G == B`).
const MASK_BORDER: [u8; 3] = [80, 80, 80];
const BORDER_PX: u32 = 2;
const HATCH_PERIOD: u32 = 12;

/// Maps a screen-point rectangle `rect` into clipped pixel bounds `(x0, y0, x1, y1)` inside `geometry` (`x0 < x1`,
/// `y0 < y1`), or `None` when `rect` is invalid or falls completely outside `geometry.region`.
fn clip_rect_to_pixels(
    rect: &ImageRegion,
    geometry: &ImageGeometry,
    img_w: u32,
    img_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    let r = geometry.region;
    if img_w == 0
        || img_h == 0
        || ![rect.x, rect.y, rect.width, rect.height, r.x, r.y, r.width, r.height].into_iter().all(f64::is_finite)
        || rect.width <= 0.0
        || rect.height <= 0.0
        || r.width <= 0.0
        || r.height <= 0.0
    {
        return None;
    }

    let ix0 = rect.x.max(r.x);
    let iy0 = rect.y.max(r.y);
    let ix1 = (rect.x + rect.width).min(r.x + r.width);
    let iy1 = (rect.y + rect.height).min(r.y + r.height);
    if ix1 <= ix0 || iy1 <= iy0 {
        return None;
    }

    let scale_x = f64::from(img_w) / r.width;
    let scale_y = f64::from(img_h) / r.height;
    let px0 = (((ix0 - r.x) * scale_x).floor() as i64).clamp(0, i64::from(img_w)) as u32;
    let py0 = (((iy0 - r.y) * scale_y).floor() as i64).clamp(0, i64::from(img_h)) as u32;
    let px1 = (((ix1 - r.x) * scale_x).ceil() as i64).clamp(0, i64::from(img_w)) as u32;
    let py1 = (((iy1 - r.y) * scale_y).ceil() as i64).clamp(0, i64::from(img_h)) as u32;
    if px1 <= px0 || py1 <= py0 {
        return None;
    }
    Some((px0, py0, px1, py1))
}

/// Applies all privacy `masks` in-place on `img` before coordinate grids or tap crosshairs are drawn.
pub(crate) fn apply_masks(img: &mut RgbImage, geometry: &ImageGeometry, masks: &[MaskRegion]) -> AppliedMasks {
    let mut applied = AppliedMasks::default();
    if masks.is_empty() {
        return applied;
    }
    let (img_w, img_h) = img.dimensions();
    for m in masks {
        let Some((x0, y0, x1, y1)) = clip_rect_to_pixels(&m.rect, geometry, img_w, img_h) else {
            continue;
        };
        for py in y0..y1 {
            let on_y_border = py - y0 < BORDER_PX || y1 - 1 - py < BORDER_PX;
            for px in x0..x1 {
                let on_x_border = px - x0 < BORDER_PX || x1 - 1 - px < BORDER_PX;
                let color = if on_x_border || on_y_border {
                    MASK_BORDER
                } else if (px + py) % HATCH_PERIOD == 0 {
                    MASK_HATCH
                } else {
                    MASK_FILL
                };
                *img.get_pixel_mut(px, py) = Rgb(color);
            }
        }
        applied.total += 1;
        match m.kind {
            MaskKind::OtpNotification => applied.otp_notifications += 1,
            MaskKind::ProtectedNotification => applied.protected_notifications += 1,
            MaskKind::ProtectedAppCard => applied.protected_app_cards += 1,
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_neutral_gray(p: Rgb<u8>) -> bool {
        p[0] == p[1] && p[1] == p[2]
    }

    #[test]
    fn full_screen_and_region_clipping_draw_neutral_gray_only_inside_mask() {
        let bg = Rgb([250, 20, 40]);
        let mut img = RgbImage::from_pixel(430, 932, bg);
        let geo = ImageGeometry {
            width: 430,
            height: 932,
            point_width: 430.0,
            point_height: 932.0,
            region: ImageRegion { x: 0.0, y: 0.0, width: 430.0, height: 932.0 },
            coordinate_scale: 1.0,
        };
        let masks = vec![
            MaskRegion {
                rect: ImageRegion { x: 20.0, y: 50.0, width: 390.0, height: 80.0 },
                kind: MaskKind::OtpNotification,
            },
            // Completely outside the screen: must be skipped and not counted.
            MaskRegion {
                rect: ImageRegion { x: 500.0, y: 100.0, width: 100.0, height: 40.0 },
                kind: MaskKind::ProtectedAppCard,
            },
        ];
        let applied = apply_masks(&mut img, &geo, &masks);
        assert_eq!(applied.total, 1);
        assert_eq!(applied.otp_notifications, 1);
        assert_eq!(applied.protected_app_cards, 0);

        for py in 50..130 {
            for px in 20..410 {
                let p = *img.get_pixel(px, py);
                assert!(is_neutral_gray(p), "masked pixel ({px},{py}) must be neutral gray, got {p:?}");
            }
        }
        assert_eq!(*img.get_pixel(19, 50), bg);
        assert_eq!(*img.get_pixel(20, 49), bg);
        assert_eq!(*img.get_pixel(410, 129), bg);

        // Zoomed region partially overlapping a mask: clips cleanly to the zoomed crop without out-of-bounds.
        let mut zoom = RgbImage::from_pixel(600, 600, bg);
        let zoom_geo = ImageGeometry {
            width: 600,
            height: 600,
            point_width: 430.0,
            point_height: 932.0,
            region: ImageRegion { x: 100.0, y: 100.0, width: 100.0, height: 100.0 },
            coordinate_scale: 6.0,
        };
        let partial = vec![MaskRegion {
            rect: ImageRegion { x: 50.0, y: 80.0, width: 100.0, height: 60.0 }, // overlaps x=[100..150], y=[100..140]
            kind: MaskKind::ProtectedNotification,
        }];
        let applied_zoom = apply_masks(&mut zoom, &zoom_geo, &partial);
        assert_eq!(applied_zoom.total, 1);
        assert_eq!(applied_zoom.protected_notifications, 1);
        // Overlap in pixels: x in [0..300), y in [0..240)
        assert!(is_neutral_gray(*zoom.get_pixel(0, 0)));
        assert!(is_neutral_gray(*zoom.get_pixel(299, 239)));
        assert_eq!(*zoom.get_pixel(300, 239), bg);
        assert_eq!(*zoom.get_pixel(299, 240), bg);
    }

    #[test]
    fn caption_note_is_empty_when_no_mask_intersected_region() {
        let applied = AppliedMasks::default();
        assert!(applied.caption_note().is_empty());
        let one = AppliedMasks { total: 1, otp_notifications: 1, ..Default::default() };
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(one.caption_note(), "；已遮罩 1 处隐私区域（验证码通知）");
        });
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            assert_eq!(one.caption_note(), "; masked 1 privacy region(s) (OTP notification)");
        });
    }
}
