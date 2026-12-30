//! Pure two-finger pinch/rotation gesture geometry shared by Native CoreDevice HID, WDA W3C `/actions`,
//! and daemon preflight / environment guards.

use std::fmt;

use crate::ScreenSize;

/// Minimum allowed zoom scale (`0.1`: pinch inward).
pub const PINCH_MIN_SCALE: f64 = 0.1;
/// Maximum allowed zoom scale (`10.0`: spread outward).
pub const PINCH_MAX_SCALE: f64 = 10.0;
/// Maximum allowed absolute clockwise rotation in degrees (`-360.0..=360.0`).
pub const PINCH_MAX_ROTATION_DEG: f64 = 360.0;
/// Minimum allowed gesture duration in milliseconds (`0.1 s`).
pub const PINCH_MIN_DURATION_MS: u64 = 100;
/// Maximum allowed gesture duration in milliseconds (`10.0 s`).
pub const PINCH_MAX_DURATION_MS: u64 = 10_000;
/// Default gesture duration in milliseconds (`0.35 s`).
pub const PINCH_DEFAULT_DURATION_MS: u64 = 350;
/// Inner screen margin in points kept clear around both fingers throughout any rotation.
pub const PINCH_MARGIN_PT: f64 = 12.0;
/// Minimum required rotation-safe half-span around `center` in points.
pub const PINCH_MIN_HALF_PT: f64 = 16.0;
/// Minimum starting half-span for zoom-in (`scale >= 1.0`).
pub const PINCH_ZOOM_IN_MIN_START_HALF_PT: f64 = 14.0;
/// Minimum ending half-span for zoom-out (`scale < 1.0`).
pub const PINCH_ZOOM_OUT_MIN_END_HALF_PT: f64 = 12.0;
/// Threshold below which both `|scale - 1.0|` and `|rotation_deg|` are rejected as a no-op pinch.
pub const PINCH_NOOP_EPS: f64 = 1e-3;
/// Initial hold at start positions before moving fingers (milliseconds), allowing iOS `UIPinchGestureRecognizer`
/// to latch cleanly onto both contacts.
pub const PINCH_HOLD_START_MS: u64 = 50;

/// Validation error produced when constructing a [`PinchPlan`].
#[derive(Debug, Clone, PartialEq)]
pub enum PinchError {
    NonFinite,
    InvalidScreen,
    ScaleOutOfRange(f64),
    RotationOutOfRange(f64),
    DurationOutOfRange(u64),
    NoOp,
    CenterTooCloseToEdge { x: f64, y: f64, width: f64, height: f64, min_inset: f64 },
}

impl fmt::Display for PinchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite => write!(f, "pinch parameters must be finite numbers"),
            Self::InvalidScreen => write!(f, "screen dimensions must be finite and positive"),
            Self::ScaleOutOfRange(s) => {
                write!(f, "scale must be between {PINCH_MIN_SCALE} and {PINCH_MAX_SCALE}, got {s}")
            }
            Self::RotationOutOfRange(deg) => {
                write!(
                    f,
                    "rotation_deg must be between -{PINCH_MAX_ROTATION_DEG} and {PINCH_MAX_ROTATION_DEG}, got {deg}"
                )
            }
            Self::DurationOutOfRange(ms) => {
                write!(f, "duration_ms must be between {PINCH_MIN_DURATION_MS} and {PINCH_MAX_DURATION_MS}, got {ms}")
            }
            Self::NoOp => write!(f, "pinch must either zoom (scale != 1.0) or rotate (rotation_deg != 0.0)"),
            Self::CenterTooCloseToEdge { x, y, width, height, min_inset } => write!(
                f,
                "pinch center ({x:.1}, {y:.1}) is too close to the edge of {width:.0}x{height:.0} screen (needs at least {min_inset:.0} pt margin on all sides)"
            ),
        }
    }
}

impl std::error::Error for PinchError {}

/// Validates protocol-level pinch parameters without requiring screen dimensions.
pub fn validate_pinch_params(
    x: f64,
    y: f64,
    scale: f64,
    rotation_deg: f64,
    duration_ms: u64,
) -> Result<(), PinchError> {
    if !(x.is_finite() && y.is_finite() && scale.is_finite() && rotation_deg.is_finite()) {
        return Err(PinchError::NonFinite);
    }
    if !(PINCH_MIN_SCALE..=PINCH_MAX_SCALE).contains(&scale) {
        return Err(PinchError::ScaleOutOfRange(scale));
    }
    if !(-PINCH_MAX_ROTATION_DEG..=PINCH_MAX_ROTATION_DEG).contains(&rotation_deg) {
        return Err(PinchError::RotationOutOfRange(rotation_deg));
    }
    if !(PINCH_MIN_DURATION_MS..=PINCH_MAX_DURATION_MS).contains(&duration_ms) {
        return Err(PinchError::DurationOutOfRange(duration_ms));
    }
    if (scale - 1.0).abs() < PINCH_NOOP_EPS && rotation_deg.abs() < PINCH_NOOP_EPS {
        return Err(PinchError::NoOp);
    }
    Ok(())
}

/// Adaptive safe-radius two-finger pinch/rotation trajectory in logical screen points.
///
/// Both fingers start horizontally symmetric around `center` (`theta_0 = 0`, minimizing contact with top/bottom
/// system gesture bars), interpolate radially from `r0` to `r1` and angularly clockwise by `rotation_deg`, and stay
/// strictly within `[PINCH_MARGIN_PT, W - PINCH_MARGIN_PT] x [PINCH_MARGIN_PT, H - PINCH_MARGIN_PT]` for every angle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PinchPlan {
    pub center: (f64, f64),
    pub r0: f64,
    pub r1: f64,
    pub rotation_deg: f64,
    pub duration_ms: u64,
    /// Number of interpolated movement segments (`8..=60`); trajectory has `steps + 1` sample frames (`0..=steps`).
    pub steps: usize,
}

impl PinchPlan {
    /// Computes an adaptive safe-radius pinch plan for logical screen size `screen`.
    pub fn compute(
        center: (f64, f64),
        screen: ScreenSize,
        scale: f64,
        rotation_deg: f64,
        duration_ms: u64,
    ) -> Result<Self, PinchError> {
        validate_pinch_params(center.0, center.1, scale, rotation_deg, duration_ms)?;
        if !(screen.width.is_finite() && screen.height.is_finite() && screen.width > 0.0 && screen.height > 0.0) {
            return Err(PinchError::InvalidScreen);
        }
        let (cx, cy) = center;
        let r_max = (cx - PINCH_MARGIN_PT)
            .min(screen.width - PINCH_MARGIN_PT - cx)
            .min(cy - PINCH_MARGIN_PT)
            .min(screen.height - PINCH_MARGIN_PT - cy);
        if r_max < PINCH_MIN_HALF_PT {
            return Err(PinchError::CenterTooCloseToEdge {
                x: cx,
                y: cy,
                width: screen.width,
                height: screen.height,
                min_inset: PINCH_MARGIN_PT + PINCH_MIN_HALF_PT,
            });
        }
        let r_base = (screen.width.min(screen.height) * 0.18).max(PINCH_MIN_HALF_PT).min(r_max);
        let (r0, r1) = if scale >= 1.0 {
            let candidate_r0 = r_base / scale;
            if candidate_r0 < PINCH_ZOOM_IN_MIN_START_HALF_PT {
                let r0 = PINCH_ZOOM_IN_MIN_START_HALF_PT;
                let r1 = (r0 * scale).min(r_max);
                (r0, r1)
            } else {
                (candidate_r0, r_base)
            }
        } else {
            let candidate_r1 = r_base * scale;
            if candidate_r1 < PINCH_ZOOM_OUT_MIN_END_HALF_PT {
                let r1 = PINCH_ZOOM_OUT_MIN_END_HALF_PT;
                let r0 = (r1 / scale).min(r_max);
                (r0, r1)
            } else {
                (r_base, candidate_r1)
            }
        };
        let steps = (duration_ms / 20).clamp(8, 60) as usize;
        Ok(Self { center, r0, r1, rotation_deg, duration_ms, steps })
    }

    /// Evaluates the two finger coordinates `(finger0, finger1)` at normalized progress `t in [0.0, 1.0]`.
    pub fn pair_at(&self, t: f64) -> ((f64, f64), (f64, f64)) {
        let t = t.clamp(0.0, 1.0);
        let r = self.r0 + (self.r1 - self.r0) * t;
        let theta = self.rotation_deg.to_radians() * t;
        let dx = r * theta.cos();
        let dy = r * theta.sin();
        let (cx, cy) = self.center;
        ((cx - dx, cy - dy), (cx + dx, cy + dy))
    }

    /// Returns all `steps + 1` sampled finger pairs (`i = 0..=steps`), starting at `t = 0.0` and ending at `t = 1.0`.
    pub fn sample_pairs(&self) -> Vec<((f64, f64), (f64, f64))> {
        let denom = self.steps.max(1) as f64;
        (0..=self.steps).map(|i| self.pair_at(i as f64 / denom)).collect()
    }

    /// Returns the starting finger pair `(finger0, finger1)` at `t = 0.0`.
    pub fn start_pair(&self) -> ((f64, f64), (f64, f64)) {
        self.pair_at(0.0)
    }

    /// Returns the ending finger pair `(finger0, finger1)` at `t = 1.0`.
    pub fn end_pair(&self) -> ((f64, f64), (f64, f64)) {
        self.pair_at(1.0)
    }

    /// Returns all logical points touched across the pinch (center + every sampled finger coordinate) for
    /// environment guards (`banner_guard` / `call_guard`).
    pub fn guard_points(&self) -> Vec<(f64, f64)> {
        let mut pts = Vec::with_capacity(1 + 2 * (self.steps + 1));
        pts.push(self.center);
        for (p0, p1) in self.sample_pairs() {
            pts.push(p0);
            pts.push(p1);
        }
        pts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_plan_rejects_invalid_noop_and_edge_centers() {
        let screen = ScreenSize { width: 430.0, height: 932.0 };
        assert_eq!(PinchPlan::compute((f64::NAN, 400.0), screen, 2.0, 0.0, 350), Err(PinchError::NonFinite));
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, f64::INFINITY, 0.0, 350), Err(PinchError::NonFinite));
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, 0.05, 0.0, 350), Err(PinchError::ScaleOutOfRange(0.05)));
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, 10.1, 0.0, 350), Err(PinchError::ScaleOutOfRange(10.1)));
        assert_eq!(
            PinchPlan::compute((200.0, 400.0), screen, 1.0, 361.0, 350),
            Err(PinchError::RotationOutOfRange(361.0))
        );
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, 2.0, 0.0, 99), Err(PinchError::DurationOutOfRange(99)));
        assert_eq!(
            PinchPlan::compute((200.0, 400.0), screen, 2.0, 0.0, 10_001),
            Err(PinchError::DurationOutOfRange(10_001))
        );
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, 1.0, 0.0, 350), Err(PinchError::NoOp));
        assert_eq!(PinchPlan::compute((200.0, 400.0), screen, 1.0005, 0.0005, 350), Err(PinchError::NoOp));
        assert!(matches!(
            PinchPlan::compute((27.0, 400.0), screen, 2.0, 0.0, 350),
            Err(PinchError::CenterTooCloseToEdge { .. })
        ));
        assert!(matches!(
            PinchPlan::compute((403.0, 400.0), screen, 2.0, 0.0, 350),
            Err(PinchError::CenterTooCloseToEdge { .. })
        ));
        assert!(matches!(
            PinchPlan::compute((200.0, 27.0), screen, 2.0, 0.0, 350),
            Err(PinchError::CenterTooCloseToEdge { .. })
        ));
        assert!(matches!(
            PinchPlan::compute((200.0, 905.0), screen, 2.0, 0.0, 350),
            Err(PinchError::CenterTooCloseToEdge { .. })
        ));
        assert_eq!(
            PinchPlan::compute((200.0, 400.0), ScreenSize { width: 0.0, height: 932.0 }, 2.0, 0.0, 350),
            Err(PinchError::InvalidScreen)
        );
    }

    #[test]
    fn pinch_plan_adaptive_radii_rotation_direction_and_bounds() {
        let screen = ScreenSize { width: 430.0, height: 932.0 };

        // Zoom in (scale=2.0, rotation=0): horizontal start -> wider horizontal end, stays inside margins.
        let zoom_in = PinchPlan::compute((215.0, 466.0), screen, 2.0, 0.0, 350).unwrap();
        assert_eq!(zoom_in.steps, 17);
        assert!(zoom_in.r1 > zoom_in.r0 && (zoom_in.r1 / zoom_in.r0 - 2.0).abs() < 1e-6);
        let (s0, s1) = zoom_in.start_pair();
        assert!((s0.1 - 466.0).abs() < 1e-6 && (s1.1 - 466.0).abs() < 1e-6, "starts horizontally symmetric");
        assert!(s0.0 < 215.0 && s1.0 > 215.0);

        // Large scale=10.0 clamps r0 at 14.0 and scales r1 up toward r_max.
        let big_zoom = PinchPlan::compute((215.0, 466.0), screen, 10.0, 0.0, 1000).unwrap();
        assert_eq!(big_zoom.steps, 50);
        assert!((big_zoom.r0 - PINCH_ZOOM_IN_MIN_START_HALF_PT).abs() < 1e-6);
        assert!((big_zoom.r1 - 140.0).abs() < 1e-6);

        // Zoom out (scale=0.5): starts wider, ends narrower.
        let zoom_out = PinchPlan::compute((215.0, 466.0), screen, 0.5, 0.0, 350).unwrap();
        assert!(zoom_out.r0 > zoom_out.r1 && (zoom_out.r1 / zoom_out.r0 - 0.5).abs() < 1e-6);

        // Tiny scale=0.1 clamps r1 at 12.0 and expands r0 up toward r_max.
        let tiny_zoom = PinchPlan::compute((215.0, 466.0), screen, 0.1, 0.0, 2000).unwrap();
        assert_eq!(tiny_zoom.steps, 60, "steps must clamp at 60");
        assert!((tiny_zoom.r1 - PINCH_ZOOM_OUT_MIN_END_HALF_PT).abs() < 1e-6);
        assert!((tiny_zoom.r0 - 120.0).abs() < 1e-6);

        // Pure clockwise 90 deg rotation (scale=1.0): finger0 moves from left to top, finger1 moves from right to bottom.
        let rot_cw = PinchPlan::compute((215.0, 466.0), screen, 1.0, 90.0, 100).unwrap();
        assert_eq!(rot_cw.steps, 8, "steps must clamp at 8");
        assert!((rot_cw.r0 - rot_cw.r1).abs() < 1e-6);
        let (e0, e1) = rot_cw.end_pair();
        assert!((e0.0 - 215.0).abs() < 1e-6 && e0.1 < 466.0, "finger0 rotated clockwise to top: {e0:?}");
        assert!((e1.0 - 215.0).abs() < 1e-6 && e1.1 > 466.0, "finger1 rotated clockwise to bottom: {e1:?}");

        // Boundary center at exact minimum inset (28.0, 28.0) with full 360 rotation stays within [12, W-12]x[12, H-12].
        let corner = PinchPlan::compute((28.0, 28.0), screen, 1.0, 360.0, 400).unwrap();
        for (p0, p1) in corner.sample_pairs() {
            for (px, py) in [p0, p1] {
                assert!(
                    px >= PINCH_MARGIN_PT - 1e-9 && px <= screen.width - PINCH_MARGIN_PT + 1e-9,
                    "x out of safe margin: {px}"
                );
                assert!(
                    py >= PINCH_MARGIN_PT - 1e-9 && py <= screen.height - PINCH_MARGIN_PT + 1e-9,
                    "y out of safe margin: {py}"
                );
            }
        }
    }
}
