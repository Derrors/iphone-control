//! Screen annotation specifications and broadcast event payloads (`2E`) shared across protocol, tasks, daemon, MCP,
//! and web viewer.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Maximum character length allowed for [`AnnotationSpec::label`].
pub const ANNOTATION_MAX_LABEL_CHARS: usize = 120;
/// Minimum display TTL (milliseconds) for a non-`Clear` annotation.
pub const ANNOTATION_MIN_TTL_MS: u64 = 500;
/// Maximum display TTL (milliseconds) for a non-`Clear` annotation.
pub const ANNOTATION_MAX_TTL_MS: u64 = 30_000;
/// Default display TTL (milliseconds) when `ttl_ms` is omitted.
pub const ANNOTATION_DEFAULT_TTL_MS: u64 = 4_000;

/// Geometric shape or control operation for a viewer screen annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    /// Highlight rectangle (`x`, `y`, `width`, `height`) in logical screen points.
    Box,
    /// Target dot / crosshair (`x`, `y`) in logical screen points.
    Point,
    /// Directional arrow from `(x, y)` to `(x2, y2)` in logical screen points.
    Arrow,
    /// Immediately clears active annotations on the controlled device's viewer overlay.
    Clear,
}

impl AnnotationKind {
    /// Canonical wire string (`"box"`, `"point"`, `"arrow"`, `"clear"`).
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Point => "point",
            Self::Arrow => "arrow",
            Self::Clear => "clear",
        }
    }

    /// Parses an annotation kind from its canonical lowercase name.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "box" => Some(Self::Box),
            "point" => Some(Self::Point),
            "arrow" => Some(Self::Arrow),
            "clear" => Some(Self::Clear),
            _ => None,
        }
    }
}

/// Visual presentation style of an [`AnnotationEvent`] rendered on the web viewer overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationStyle {
    /// Amber pulsing callout used by `iphone_annotate` in `Guide`/`Drive` modes.
    #[default]
    Guide,
    /// Blue dashed rehearsal callout emitted automatically for `DryRun` simulated actions.
    DryRun,
}

impl AnnotationStyle {
    /// Canonical wire string (`"guide"` or `"dry_run"`).
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Guide => "guide",
            Self::DryRun => "dry_run",
        }
    }
}

/// Caller-supplied annotation payload carried by `Request::Annotate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationSpec {
    pub kind: AnnotationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
}

/// Validation failure returned by [`AnnotationSpec::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotationError {
    MissingField(&'static str),
    NonFinite(&'static str),
    NegativeDimension(&'static str),
    LabelTooLong { max: usize },
}

impl fmt::Display for AnnotationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "annotation requires `{field}`"),
            Self::NonFinite(field) => write!(f, "annotation `{field}` must be a finite number"),
            Self::NegativeDimension(field) => write!(f, "annotation `{field}` must be non-negative"),
            Self::LabelTooLong { max } => write!(f, "annotation `label` must be at most {max} characters"),
        }
    }
}

impl std::error::Error for AnnotationError {}

impl AnnotationSpec {
    /// Validates all coordinates, non-negative dimensions, required fields per [`AnnotationKind`], and label length.
    pub fn validate(&self) -> Result<(), AnnotationError> {
        let check_finite = |name: &'static str, v: Option<f64>, required: bool| -> Result<(), AnnotationError> {
            match v {
                Some(n) if !n.is_finite() => Err(AnnotationError::NonFinite(name)),
                Some(_) => Ok(()),
                None if required => Err(AnnotationError::MissingField(name)),
                None => Ok(()),
            }
        };
        let check_dim = |name: &'static str, v: Option<f64>, required: bool| -> Result<(), AnnotationError> {
            match v {
                Some(n) if !n.is_finite() => Err(AnnotationError::NonFinite(name)),
                Some(n) if n < 0.0 => Err(AnnotationError::NegativeDimension(name)),
                Some(_) => Ok(()),
                None if required => Err(AnnotationError::MissingField(name)),
                None => Ok(()),
            }
        };

        match self.kind {
            AnnotationKind::Box => {
                check_finite("x", self.x, true)?;
                check_finite("y", self.y, true)?;
                check_dim("width", self.width, true)?;
                check_dim("height", self.height, true)?;
                check_finite("x2", self.x2, false)?;
                check_finite("y2", self.y2, false)?;
            }
            AnnotationKind::Point => {
                check_finite("x", self.x, true)?;
                check_finite("y", self.y, true)?;
                check_dim("width", self.width, false)?;
                check_dim("height", self.height, false)?;
                check_finite("x2", self.x2, false)?;
                check_finite("y2", self.y2, false)?;
            }
            AnnotationKind::Arrow => {
                check_finite("x", self.x, true)?;
                check_finite("y", self.y, true)?;
                check_finite("x2", self.x2, true)?;
                check_finite("y2", self.y2, true)?;
                check_dim("width", self.width, false)?;
                check_dim("height", self.height, false)?;
            }
            AnnotationKind::Clear => {
                check_finite("x", self.x, false)?;
                check_finite("y", self.y, false)?;
                check_dim("width", self.width, false)?;
                check_dim("height", self.height, false)?;
                check_finite("x2", self.x2, false)?;
                check_finite("y2", self.y2, false)?;
            }
        }

        if let Some(label) = self.label.as_deref()
            && label.chars().count() > ANNOTATION_MAX_LABEL_CHARS
        {
            return Err(AnnotationError::LabelTooLong { max: ANNOTATION_MAX_LABEL_CHARS });
        }
        Ok(())
    }

    /// Returns the effective clamped display duration in milliseconds (`0` for [`AnnotationKind::Clear`]).
    #[inline]
    pub fn clamped_ttl_ms(&self) -> u64 {
        if self.kind == AnnotationKind::Clear {
            0
        } else {
            self.ttl_ms.unwrap_or(ANNOTATION_DEFAULT_TTL_MS).clamp(ANNOTATION_MIN_TTL_MS, ANNOTATION_MAX_TTL_MS)
        }
    }
}

/// Realtime annotation broadcast event streamed from the daemon to connected web viewers via SSE.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationEvent {
    pub id: u64,
    pub udid: String,
    pub style: AnnotationStyle,
    pub kind: AnnotationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub ttl_ms: u64,
    pub ts_ms: u64,
}

impl AnnotationEvent {
    /// Builds a broadcast event from a validated [`AnnotationSpec`].
    pub fn from_spec(id: u64, udid: String, style: AnnotationStyle, spec: &AnnotationSpec, ts_ms: u64) -> Self {
        Self {
            id,
            udid,
            style,
            kind: spec.kind,
            x: spec.x,
            y: spec.y,
            width: spec.width,
            height: spec.height,
            x2: spec.x2,
            y2: spec.y2,
            label: spec.label.clone(),
            ttl_ms: spec.clamped_ttl_ms(),
            ts_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_spec() -> AnnotationSpec {
        AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(100.0),
            height: Some(44.0),
            x2: None,
            y2: None,
            label: Some("Tap here".into()),
            ttl_ms: None,
        }
    }

    #[test]
    fn validates_each_kind_and_rejects_bad_inputs() {
        assert!(box_spec().validate().is_ok());

        let mut missing_w = box_spec();
        missing_w.width = None;
        assert_eq!(missing_w.validate(), Err(AnnotationError::MissingField("width")));

        let mut neg_h = box_spec();
        neg_h.height = Some(-1.0);
        assert_eq!(neg_h.validate(), Err(AnnotationError::NegativeDimension("height")));

        let mut nan_x = box_spec();
        nan_x.x = Some(f64::NAN);
        assert_eq!(nan_x.validate(), Err(AnnotationError::NonFinite("x")));

        let mut inf_y = box_spec();
        inf_y.y = Some(f64::INFINITY);
        assert_eq!(inf_y.validate(), Err(AnnotationError::NonFinite("y")));

        let mut long_label = box_spec();
        long_label.label = Some("a".repeat(ANNOTATION_MAX_LABEL_CHARS + 1));
        assert_eq!(long_label.validate(), Err(AnnotationError::LabelTooLong { max: ANNOTATION_MAX_LABEL_CHARS }));

        let arrow = AnnotationSpec {
            kind: AnnotationKind::Arrow,
            x: Some(10.0),
            y: Some(20.0),
            width: None,
            height: None,
            x2: Some(100.0),
            y2: Some(200.0),
            label: None,
            ttl_ms: Some(100),
        };
        assert!(arrow.validate().is_ok());
        assert_eq!(arrow.clamped_ttl_ms(), ANNOTATION_MIN_TTL_MS);

        let mut arrow_missing = arrow.clone();
        arrow_missing.x2 = None;
        assert_eq!(arrow_missing.validate(), Err(AnnotationError::MissingField("x2")));

        let clear = AnnotationSpec {
            kind: AnnotationKind::Clear,
            x: None,
            y: None,
            width: None,
            height: None,
            x2: None,
            y2: None,
            label: None,
            ttl_ms: Some(99_999),
        };
        assert!(clear.validate().is_ok());
        assert_eq!(clear.clamped_ttl_ms(), 0);
    }

    #[test]
    fn ttl_clamps_to_bounds_and_defaults() {
        let mut s = box_spec();
        assert_eq!(s.clamped_ttl_ms(), ANNOTATION_DEFAULT_TTL_MS);
        s.ttl_ms = Some(10);
        assert_eq!(s.clamped_ttl_ms(), ANNOTATION_MIN_TTL_MS);
        s.ttl_ms = Some(999_999);
        assert_eq!(s.clamped_ttl_ms(), ANNOTATION_MAX_TTL_MS);
    }
}
