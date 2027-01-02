//! 守护进程控制接口：Unix socket（0600，默认位置见 [`default_socket`]），每行一个 JSON。
//! MCP 进程和 CLI 都通过它访问设备；本机不开 TCP 端口。

mod client;
pub mod env;
mod envelope;
pub mod envfmt;
pub mod instance;
pub mod ipc;
mod line;
pub mod maintenance;
mod paths;
mod request;
mod response;
mod secret;
pub mod snapshot;
pub mod time;

#[cfg(test)]
mod tests;

pub use client::*;
pub use envelope::*;
pub use ictl_fs::FileLock;
pub use ictl_types::Button;
pub use ictl_types::afc::{
    AFC_PULL_TEMP_PREFIX, AFC_PUSH_ALLOWED_DIRS, MAX_AFC_FILE_BYTES, is_sensitive_afc_pull_path,
};
pub use ictl_types::annotate::{
    ANNOTATION_DEFAULT_TTL_MS, ANNOTATION_MAX_LABEL_CHARS, ANNOTATION_MAX_TTL_MS, ANNOTATION_MIN_TTL_MS,
    AnnotationError, AnnotationEvent, AnnotationKind, AnnotationSpec, AnnotationStyle,
};
pub use ictl_types::mode::{ControlMode, ParseControlModeError};
pub use ictl_types::pinch::{
    PINCH_DEFAULT_DURATION_MS, PINCH_HOLD_START_MS, PINCH_MAX_DURATION_MS, PINCH_MAX_ROTATION_DEG, PINCH_MAX_SCALE,
    PINCH_MIN_DURATION_MS, PINCH_MIN_SCALE, PINCH_NOOP_EPS, PinchError, PinchPlan, validate_pinch_params,
};
pub use line::{CappedLineReader, read_line_capped};
pub use paths::*;
pub use request::*;
pub use response::*;
pub use secret::*;
pub use snapshot::*;

/// What SIGTERM is elsewhere: the console window is closed, or the user signs out or shuts Windows down. Windows ends
/// the process about 5 s later
#[cfg(windows)]
pub struct ConsoleEnd(
    tokio::signal::windows::CtrlClose,
    tokio::signal::windows::CtrlLogoff,
    tokio::signal::windows::CtrlShutdown,
);

#[cfg(windows)]
impl ConsoleEnd {
    pub fn new() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_close, ctrl_logoff, ctrl_shutdown};
        Ok(Self(ctrl_close()?, ctrl_logoff()?, ctrl_shutdown()?))
    }

    pub async fn recv(&mut self) {
        tokio::select! {
            _ = self.0.recv() => {}
            _ = self.1.recv() => {}
            _ = self.2.recv() => {}
        }
    }
}

/// Constant-time byte-slice equality backed by `subtle::ConstantTimeEq`.
///
/// Shared across `ictl-daemon` and `ictl-viewer` for task tokens, auth tokens, and session MACs so the workspace keeps
/// a single audited constant-time comparison implementation (unlike `ring::constant_time::verify_slices_are_equal`,
/// which is deprecated in `ring` 0.17).
pub fn constant_time_eq(a: impl AsRef<[u8]>, b: impl AsRef<[u8]>) -> bool {
    use subtle::ConstantTimeEq;
    a.as_ref().ct_eq(b.as_ref()).into()
}
