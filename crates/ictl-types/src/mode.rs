//! Progressive safety control modes (`2E`) shared across protocol, tasks, daemon, MCP, viewer, and CLI.
//!
//! Monotonic restriction lattice (most permissive to most restrictive):
//! `Drive (0) < DryRun (1) < Guide (2) < ReadOnly (3)`.
//!
//! Effective control mode is always `ControlMode::stricter(task_mode, request_mode)` so an agent's
//! per-request envelope can only tighten, never loosen or escalate, a task's mode.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Progressive safety control mode governing whether device mutations are executed, rehearsed, guided, or blocked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMode {
    /// Normal autonomous operation (default, backwards compatible with all existing callers).
    #[default]
    Drive,
    /// Rehearsal mode: reads real screen/UI and runs all preflight/security checks, emits a blue dashed preview
    /// annotation on the viewer, and sends zero input/mutations to the phone (`Delivery::NotSent`, `dry_run: true`).
    DryRun,
    /// Human-in-the-loop guidance mode: allows observations and `iphone_annotate` overlays; refuses all device
    /// mutations and directs the agent to guide the user visually while the human controls the phone directly.
    Guide,
    /// Strict observation-only mode: refuses both device mutations and `iphone_annotate` overlays.
    ReadOnly,
}

impl ControlMode {
    /// All supported modes ordered from least restrictive to most restrictive.
    pub const ALL: [Self; 4] = [Self::Drive, Self::DryRun, Self::Guide, Self::ReadOnly];

    /// Numeric restriction rank (`0..=3`) defining the total order `Drive < DryRun < Guide < ReadOnly`.
    #[inline]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Drive => 0,
            Self::DryRun => 1,
            Self::Guide => 2,
            Self::ReadOnly => 3,
        }
    }

    /// Returns the stricter (more restrictive) of two modes on the monotonic lattice.
    ///
    /// Guarantees an agent's per-request mode can never escalate a stricter task mode back to [`Self::Drive`].
    #[inline]
    pub const fn stricter(self, other: Self) -> Self {
        if self.rank() >= other.rank() { self } else { other }
    }

    /// Returns `true` when this mode is the default [`Self::Drive`].
    #[inline]
    pub const fn is_drive(&self) -> bool {
        matches!(self, Self::Drive)
    }

    /// Canonical wire/CLI string (`"drive"`, `"dry_run"`, `"guide"`, `"read_only"`).
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::DryRun => "dry_run",
            Self::Guide => "guide",
            Self::ReadOnly => "read_only",
        }
    }

    /// Parses a control mode from canonical `snake_case` or kebab-case CLI/env forms (case-insensitive, trimmed).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "drive" => Some(Self::Drive),
            "dry_run" | "dry-run" => Some(Self::DryRun),
            "guide" => Some(Self::Guide),
            "read_only" | "read-only" => Some(Self::ReadOnly),
            _ => None,
        }
    }
}

impl fmt::Display for ControlMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an invalid [`ControlMode`] string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseControlModeError(pub String);

impl fmt::Display for ParseControlModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid control mode {:?}: expected one of drive, dry_run, guide, read_only", self.0)
    }
}

impl std::error::Error for ParseControlModeError {}

impl FromStr for ControlMode {
    type Err = ParseControlModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseControlModeError(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lattice_is_monotonic_commutative_and_idempotent() {
        for (i, &a) in ControlMode::ALL.iter().enumerate() {
            assert_eq!(a.rank(), i as u8);
            assert_eq!(a.stricter(a), a);
            for (j, &b) in ControlMode::ALL.iter().enumerate() {
                let s = a.stricter(b);
                assert_eq!(s, b.stricter(a));
                assert_eq!(s, if i >= j { a } else { b });
            }
        }
        assert_eq!(ControlMode::DryRun.stricter(ControlMode::Drive), ControlMode::DryRun);
        assert_eq!(ControlMode::Guide.stricter(ControlMode::DryRun), ControlMode::Guide);
        assert_eq!(ControlMode::ReadOnly.stricter(ControlMode::Guide), ControlMode::ReadOnly);
    }

    #[test]
    fn serde_and_parse_roundtrip() {
        for mode in ControlMode::ALL {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
            let back: ControlMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
            assert_eq!(mode.as_str().parse::<ControlMode>().unwrap(), mode);
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(ControlMode::parse(" DRY-RUN "), Some(ControlMode::DryRun));
        assert_eq!(ControlMode::parse("Read-Only"), Some(ControlMode::ReadOnly));
        assert_eq!(ControlMode::parse("unknown"), None);
        assert!(ControlMode::Drive.is_drive());
        assert!(!ControlMode::DryRun.is_drive());
        assert_eq!(ControlMode::default(), ControlMode::Drive);
    }
}
