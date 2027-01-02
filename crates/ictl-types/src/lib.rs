//! Pure shared value types across workspace crates (zero I/O, `serde` only).
//!
//! Houses cross-crate value DTOs that are consumed by at least two crates across the device, UI, and protocol layers:
//! [`Link`], [`DeviceInfo`] (with offline DeviceKit model lookups in [`models`]), [`ScreenSize`], [`DisplayGeometry`],
//! [`ImageRegion`], and [`ImageGeometry`].

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod afc;
pub mod annotate;
pub mod mode;
pub mod models;
pub mod pinch;

pub use afc::{AFC_PULL_TEMP_PREFIX, AFC_PUSH_ALLOWED_DIRS, MAX_AFC_FILE_BYTES, is_sensitive_afc_pull_path};
pub use annotate::{
    ANNOTATION_DEFAULT_TTL_MS, ANNOTATION_MAX_LABEL_CHARS, ANNOTATION_MAX_TTL_MS, ANNOTATION_MIN_TTL_MS,
    AnnotationError, AnnotationEvent, AnnotationKind, AnnotationSpec, AnnotationStyle,
};
pub use mode::{ControlMode, ParseControlModeError};

pub use pinch::{
    PINCH_DEFAULT_DURATION_MS, PINCH_HOLD_START_MS, PINCH_MARGIN_PT, PINCH_MAX_DURATION_MS, PINCH_MAX_ROTATION_DEG,
    PINCH_MAX_SCALE, PINCH_MIN_DURATION_MS, PINCH_MIN_HALF_PT, PINCH_MIN_SCALE, PINCH_NOOP_EPS, PinchError, PinchPlan,
    validate_pinch_params,
};

/// Hardware buttons accepted by `iphone_press_button` and HID/WDA button handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
}

impl Button {
    /// Canonical names advertised in tool schemas.
    pub const CANONICAL_NAMES: &'static [&'static str] = &["home", "volume_up", "volume_down", "lock"];

    /// Parses a hardware button name, including hyphenated spellings (`volume-up`, `volume-down`).
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "home" => Self::Home,
            "lock" => Self::Lock,
            "volume_up" | "volume-up" => Self::VolumeUp,
            "volume_down" | "volume-down" => Self::VolumeDown,
            _ => return None,
        })
    }
}

/// Device link type reported by usbmuxd or Wi-Fi discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Usb,
    Wifi,
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
        })
    }
}

/// Screen dimensions in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenSize {
    pub width: f64,
    pub height: f64,
}

impl ScreenSize {
    /// Returns the portrait orientation `(min, max)`.
    pub fn portrait(self) -> Self {
        Self { width: self.width.min(self.height), height: self.width.max(self.height) }
    }
}

/// Basic device metadata read from lockdown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: String,
    pub product_type: String,
    pub product_version: String,
}

impl DeviceInfo {
    /// iOS major version, or `0` if unparseable.
    pub fn major_version(&self) -> u32 {
        self.product_version.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0)
    }
}

/// Logical points measured on this connection. A different id invalidates queued coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    pub id: String,
    pub width: f64,
    pub height: f64,
    pub rotation: u16,
}

/// A rectangular region in screen points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ImageRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Structured coordinate geometry for screenshot images (`Response::Image`).
/// An image pixel `(u, v)` corresponds to screen point `(region.x + u / coordinate_scale, region.y + v / coordinate_scale)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageGeometry {
    pub width: u32,
    pub height: u32,
    pub point_width: f64,
    pub point_height: f64,
    pub region: ImageRegion,
    pub coordinate_scale: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins exact wire JSON representations (field names, lowercase rename, and `#[serde(default)]`) for every
    /// migrated value type so moving them into `ictl-types` preserves byte-for-byte wire compatibility.
    #[test]
    fn wire_serde_format_matches_snapshot() {
        assert_eq!(serde_json::to_string(&Link::Usb).unwrap(), r#""usb""#);
        assert_eq!(serde_json::to_string(&Link::Wifi).unwrap(), r#""wifi""#);
        assert_eq!(serde_json::from_str::<Link>(r#""usb""#).unwrap(), Link::Usb);
        assert_eq!(serde_json::from_str::<Link>(r#""wifi""#).unwrap(), Link::Wifi);
        assert_eq!((Link::Usb.to_string(), Link::Wifi.to_string()), ("USB".into(), "Wi-Fi".into()));

        let size = ScreenSize { width: 932.0, height: 430.0 };
        let size_wire = r#"{"width":932.0,"height":430.0}"#;
        assert_eq!(serde_json::to_string(&size).unwrap(), size_wire);
        assert_eq!(serde_json::from_str::<ScreenSize>(size_wire).unwrap(), size);
        assert_eq!(size.portrait(), ScreenSize { width: 430.0, height: 932.0 });

        let dev = DeviceInfo {
            udid: "PHONE-UDID-1".into(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.2.1".into(),
        };
        let dev_wire =
            r#"{"udid":"PHONE-UDID-1","name":"iPhone","product_type":"iPhone16,2","product_version":"27.2.1"}"#;
        assert_eq!(serde_json::to_string(&dev).unwrap(), dev_wire);
        assert_eq!(serde_json::from_str::<DeviceInfo>(dev_wire).unwrap(), dev);
        assert_eq!(dev.major_version(), 27);
        assert_eq!(serde_json::from_str::<DeviceInfo>("{}").unwrap(), DeviceInfo::default());
        assert_eq!(
            serde_json::from_str::<DeviceInfo>(r#"{"udid":"A"}"#).unwrap(),
            DeviceInfo { udid: "A".into(), ..Default::default() }
        );

        let disp = DisplayGeometry { id: "disp-1".into(), width: 430.0, height: 932.0, rotation: 90 };
        let disp_wire = r#"{"id":"disp-1","width":430.0,"height":932.0,"rotation":90}"#;
        assert_eq!(serde_json::to_string(&disp).unwrap(), disp_wire);
        assert_eq!(serde_json::from_str::<DisplayGeometry>(disp_wire).unwrap(), disp);

        let region = ImageRegion { x: 10.0, y: 20.0, width: 100.0, height: 200.0 };
        let region_wire = r#"{"x":10.0,"y":20.0,"width":100.0,"height":200.0}"#;
        assert_eq!(serde_json::to_string(&region).unwrap(), region_wire);
        assert_eq!(serde_json::from_str::<ImageRegion>(region_wire).unwrap(), region);

        let geo = ImageGeometry {
            width: 430,
            height: 932,
            point_width: 430.0,
            point_height: 932.0,
            region,
            coordinate_scale: 2.0,
        };
        let geo_wire = r#"{"width":430,"height":932,"point_width":430.0,"point_height":932.0,"region":{"x":10.0,"y":20.0,"width":100.0,"height":200.0},"coordinate_scale":2.0}"#;
        assert_eq!(serde_json::to_string(&geo).unwrap(), geo_wire);
        assert_eq!(serde_json::from_str::<ImageGeometry>(geo_wire).unwrap(), geo);
    }
}
