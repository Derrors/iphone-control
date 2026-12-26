//! WebDriverAgent：启动 runner、HTTP 客户端。
//!
//! - 启动：[`runner::WdaRunner`]，就绪判定 = 本进程持有的 runner 任务存活 **且** `/status` ready
//! - 访问：[`http::DeviceTransport`] 经 USB 或配对隧道连接设备 8100 端口，本机不监听任何端口

/// WDA's MJPEG server on the phone (`MJPEG_SERVER_PORT`, WDA's default)
pub const MJPEG_PORT: u16 = 9100;

pub mod client;
pub mod http;
pub mod runner;
mod unlock;

pub use client::{
    IdleSettings, Launch, MULTI_TAP_GAP_MS, SEQUENCE_GAP_MS, WdaClient, drag_steps, multi_tap_steps, swipe_steps,
    tap_sequence_body, tap_steps,
};
pub use runner::WdaRunner;

#[derive(Debug, thiserror::Error)]
pub enum WdaError {
    /// 连不上 WDA（runner 没了、端口不通）：可以退到 HID 重做
    #[error("{}", ictl_l10n::trf!("WDA 不可用：{0}", "WDA unavailable: {0}", .0))]
    Unavailable(ictl_l10n::Text),
    /// Writing or flushing failed after the connection opened. Replaying could duplicate input.
    #[error("{}", ictl_l10n::trf!("写入 WDA 请求失败：{0}", "Writing the WDA request failed: {0}", .0))]
    Write(ictl_l10n::Text),
    /// A preparatory WDA call failed before the requested input was dispatched.
    #[error(transparent)]
    BeforeInput(Box<WdaError>),
    /// Invalid caller-supplied argument (e.g. non-finite, negative, or out-of-range duration); rejected before sending
    /// any HTTP request.
    #[error("{0}")]
    InvalidInput(ictl_l10n::Text),
    /// 请求已经发出但没在时限内应答：手机可能还在执行，不能退到 HID 再做一遍
    #[error("{}", ictl_l10n::trf!("WDA 请求超时（请求已发出，手机可能仍在执行，先截图确认）：{0}", "WDA request timed out (it was sent, the phone may still be carrying it out; take a screenshot first): {0}", .0))]
    Timeout(ictl_l10n::Text),
    /// 请求已经发出，之后连接断了或响应不完整：手机可能已经执行，同样不能退到 HID 再做一遍
    #[error("{}", ictl_l10n::trf!("WDA 在请求发出后断开（手机可能已经执行，先截图确认）：{0}", "WDA disconnected after the request was sent (the phone may have carried it out; take a screenshot first): {0}", .0))]
    Interrupted(ictl_l10n::Text),
    /// 手机重启后首次启用 UI 自动化，需要用户在手机上输入锁屏密码
    #[error("{}", ictl_l10n::tr!("WDA 卡在「Enable UI Automation」密码框，请在手机上输入锁屏密码", "WDA is stuck at the “Enable UI Automation” passcode prompt; enter the passcode on the phone"))]
    NeedsAutomationPin,
    #[error("{}", ictl_l10n::trf!("手机上没有安装 WDA（{0}），先运行 iphone-control sign", "WDA is not installed on the phone ({0}); run iphone-control sign first", .0))]
    NotInstalled(String),
    #[error("{}", ictl_l10n::trf!("WDA 启动失败：{0}", "WDA failed to start: {0}", .0))]
    StartFailed(ictl_l10n::Text),
    /// 到时限还没就绪，也没看到在等「Enable UI Automation」密码（[`WdaRunner::start`]、[`WdaRunner::attach`]）
    #[error("{}", ictl_l10n::trf!("WDA 启动失败：{0}", "WDA failed to start: {0}", .0))]
    NotReadyInTime(ictl_l10n::Text),
    #[error("{kind}: {message}")]
    Remote { kind: String, message: String },
}

pub type Result<T> = std::result::Result<T, WdaError>;

impl WdaError {
    pub(crate) fn before_input(self) -> Self {
        match self {
            Self::Unavailable(_) | Self::BeforeInput(_) | Self::InvalidInput(_) => self,
            e => Self::BeforeInput(Box::new(e)),
        }
    }
    /// 请求送到了 WDA，却没有完整的应答（超时，或应答到一半断了）。WDA 回了一个错误不算：它还在办事
    pub fn no_answer(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::Interrupted(_) | Self::Write(_))
    }
}

/// 识别 XCTest 启动失败是否是「等待自动化密码」：密码框 60 秒没输（toolkit 和 iOS 27 真机同一文字），
/// 或手机锁屏时密码框弹不出来、被系统直接取消（LocalAuthentication 错误，如 Code=-4「认证已取消」）
pub fn is_automation_pin_error(message: &str) -> bool {
    message.contains("enabling automation mode") || message.contains("com.apple.LocalAuthentication")
}

#[cfg(test)]
mod tests {
    #[test]
    fn automation_pin_error_detection() {
        assert!(super::is_automation_pin_error(
            "Timed out while enabling automation mode. (Error code: 1000, Domain: com.apple.dt.XCTest.XCTFuture)"
        ));
        // iOS 27.0.1 锁屏时的真机报错
        assert!(super::is_automation_pin_error(
            "Failed to initialize for UI testing: Error Domain=com.apple.LocalAuthentication Code=-4 \"认证已取消。\""
        ));
        assert!(!super::is_automation_pin_error("Failed to load the test bundle (Error code: 103)"));
    }
}
