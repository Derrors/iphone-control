//! 守护进程控制接口：Unix socket（0600，默认位置见 [`default_socket`]），每行一个 JSON。
//! MCP 进程和 CLI 都通过它访问设备；本机不开 TCP 端口。

mod client;
pub mod env;
mod envelope;
pub mod envfmt;
pub mod instance;
pub mod ipc;
pub mod maintenance;
mod paths;
mod request;
mod response;
pub mod snapshot;
pub mod time;

#[cfg(test)]
mod tests;

pub use client::*;
pub use envelope::*;
pub use ictl_fs::FileLock;
pub use paths::*;
pub use request::*;
pub use response::*;
pub use snapshot::*;

/// Constant-time byte-slice equality backed by `subtle::ConstantTimeEq`.
///
/// Shared across `ictl-daemon` and `ictl-viewer` for task tokens, auth tokens, and session MACs so the workspace keeps
/// a single audited constant-time comparison implementation (unlike `ring::constant_time::verify_slices_are_equal`,
/// which is deprecated in `ring` 0.17).
pub fn constant_time_eq(a: impl AsRef<[u8]>, b: impl AsRef<[u8]>) -> bool {
    use subtle::ConstantTimeEq;
    a.as_ref().ct_eq(b.as_ref()).into()
}
