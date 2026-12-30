//! Device-layer error types, timeout helper, and `jktcp` tunnel-exit classification.

use std::future::Future;
use std::time::Duration;

use idevice::IdeviceError;

/// Why `remoteAXService` looks stuck and may warrant restarting `axauditd` on the phone.
///
/// Distinguished by type so the daemon can apply different retry and cooldown rules without string matching:
/// - [`Self::Unanswered`]: `remoteAXService` timed out on a live request (`frontmost_app`, `attributes`, …) while a
///   session was open; because a busy foreground app's main thread can block `axauditd` for several seconds, the
///   daemon retries once on a fresh session before killing `axauditd` ([`Self::confirm_before_restart`]). Once a
///   subsequent AX call succeeds, a fresh timeout may restart `axauditd` again without waiting out the 60 s cooldown.
/// - [`Self::HandshakeUnanswered`]: `remoteAXService` timed out during the initial handshake (`deviceAPIVersion`),
///   having already waited the full connect budget (`CONNECT_WAIT`); restarts `axauditd` directly without a second
///   handshake wait, using the same post-success cooldown rule as [`Self::Unanswered`].
/// - [`Self::EmptyTree`]: `remoteAXService` replied with an empty element tree (`nothing_read`, already retried once on
///   a fresh session); because iOS's "every app reads empty while SpringBoard/frontmost_app still succeed" failure mode
///   keeps producing successful reads between empty trees, empty-tree restarts always obey the full 60 s cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxStuckKind {
    Unanswered,
    HandshakeUnanswered,
    EmptyTree,
}

impl AxStuckKind {
    /// Whether a single timeout of this kind should be confirmed with one fresh-session retry before killing
    /// `axauditd` on the phone.
    pub fn confirm_before_restart(self) -> bool {
        matches!(self, Self::Unanswered)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("{}", ictl_l10n::tr!("设备未连接", "Device not connected"))]
    NotConnected,
    #[error("{}", ictl_l10n::tr!("设备未配对，需要在手机上点「信任」", "Device not paired: tap “Trust” on the phone"))]
    NotPaired,
    #[error("{}", ictl_l10n::tr!("手机身份校验失败，请插线确认配对", "Device identity verification failed. Connect via USB to verify pairing"))]
    IdentityVerification,
    #[error("{}", ictl_l10n::tr!("此操作需要 USB 连接", "This operation requires a USB connection"))]
    UsbRequired,

    #[error("{}", ictl_l10n::tr!("手机上的「信任此电脑」弹窗还在等待确认", "The “Trust This Computer” prompt on the phone is still waiting for an answer"))]
    PairingPending,
    #[error("{}", pairing_denied_message())]
    PairingDenied,
    #[error("{}", ictl_l10n::tr!("开发者模式未开启", "Developer Mode is off"))]
    DeveloperModeOff,
    /// 锁屏且自开机以来从未解锁（BFU），或锁屏时建隧道，都会报这个
    #[error("{}", ictl_l10n::tr!("手机锁屏（PasswordProtected），需要解锁", "The phone is locked (PasswordProtected) and has to be unlocked"))]
    PasswordProtected,
    #[error("{}", ictl_l10n::trf!("下载开发者镜像失败：{0}", "Failed to download the developer disk image: {0}", .0))]
    Download(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{}", ictl_l10n::trf!("idevice：{0}", "idevice: {0}", .0))]
    Idevice(String),
    /// 手机上的服务没在限定时间内应答。调用方应丢掉隧道重建
    #[error("{}", ictl_l10n::trf!("超时：{0}", "Timed out: {0}", .0))]
    Timeout(ictl_l10n::Text),
    /// CoreDevice 用户态 TCP 隧道适配器已退出（例如 Wi-Fi 息屏断连），调用方应丢掉旧隧道并重建一次
    #[error("{}", ictl_l10n::trf!("隧道已断开：{0}", "Tunnel closed: {0}", .0))]
    TunnelClosed(String),
    /// 无障碍服务（remoteAXService）没在限定时间内应答：连接、握手或请求超时。读出来和 [`Self::Timeout`] 一样。
    /// 手机上的 axauditd 卡住时就是这样，重连、重建隧道都没用，要结束它（[`crate::Tunnel::restart_ax_daemon`]）
    #[error("{}", ictl_l10n::trf!("超时：{why}", "Timed out: {why}"))]
    AxUnanswered {
        why: ictl_l10n::Text,
        /// `true` when the timeout happened during the session handshake (`deviceAPIVersion`) rather than a live request.
        handshake: bool,
    },
    /// 无障碍服务有应答但始终读不到前台 App 的任何界面元素（空树），对外文案与 [`Self::Timeout`] 保持一致。
    /// 与 [`Self::AxUnanswered`] 用独立变体区分，避免中间成功的 `frontmost_app` / SpringBoard 读树冲掉空树 60 秒重启冷却
    #[error("{}", ictl_l10n::trf!("超时：{0}", "Timed out: {0}", .0))]
    AxEmpty(ictl_l10n::Text),
    /// The phone's `remoteAXService` rejected an explicit accessibility action (`request::ACTION = 7`, e.g. press) with
    /// a non-zero error code; the AX session itself remains healthy and open.
    #[error(
        "{}",
        ictl_l10n::trf!(
            "无障碍动作 {action} 未生效（错误码 {code}）",
            "Accessibility action {action} failed (error {code})"
        )
    )]
    AxActionFailed { action: i64, code: i64 },
    /// 调用方给的参数不合法（例如 HID 不能输入的字符）。与连接无关，不需要重建会话
    #[error("{0}")]
    InvalidInput(ictl_l10n::Text),
    /// Preparing the pasteboard failed before the paste shortcut was sent.
    #[error("{0}")]
    PasteNotSent(ictl_l10n::Text),
    /// 手机拒绝启动 App（[`crate::Tunnel::launch_in_background_with_start`] 收到手机的报错）。签名证书被吊销时就是这样：
    /// 手机日志里 amfid 报 `The identity used to sign the executable is no longer valid`
    #[error("{}", ictl_l10n::trf!("手机拒绝启动（{0}）", "The phone refused to launch it ({0})", .0))]
    LaunchRefused(String),
}

impl DeviceError {
    /// The phone couldn't be reached or the connection broke, so the same thing may work once the link has settled;
    /// not an answer from the phone, a failed download or something the user has to do
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::NotConnected | Self::Io(_) | Self::Idevice(_) | Self::Timeout(_) | Self::TunnelClosed(_))
    }

    /// Whether the userspace tunnel adapter itself has exited and must be dropped and rebuilt once (never true for
    /// single-stream peer resets such as `axauditd` closing one TCP connection).
    pub fn is_tunnel_closed(&self) -> bool {
        match self {
            Self::TunnelClosed(_) => true,
            Self::Io(io) => is_tunnel_closed_io(io),
            _ => false,
        }
    }

    /// Returns the typed stuck kind and diagnostic reason when this error indicates `axauditd` is stuck
    /// ([`Self::AxUnanswered`] or [`Self::AxEmpty`]), or `None` for tunnel timeouts and other errors.
    pub fn ax_stuck(&self) -> Option<(AxStuckKind, &ictl_l10n::Text)> {
        match self {
            Self::AxUnanswered { why, handshake: true } => Some((AxStuckKind::HandshakeUnanswered, why)),
            Self::AxUnanswered { why, handshake: false } => Some((AxStuckKind::Unanswered, why)),
            Self::AxEmpty(why) => Some((AxStuckKind::EmptyTree, why)),
            _ => None,
        }
    }
}

/// True when `io` carries `jktcp`'s typed [`idevice::tcp::handle::AdapterClosedError`] signal (adapter driver or
/// underlying tunnel transport stopped), distinguishing a dead tunnel from a single-stream peer RST, single-stream
/// timeout, local stream close, or unrelated `BrokenPipe` / `NetworkUnreachable` errors.
pub(crate) fn is_tunnel_closed_io(io: &std::io::Error) -> bool {
    idevice::tcp::handle::is_adapter_closed(io)
}

/// usbmuxd、lockdown 这类一问一答的查询的时限。idevice 读应答没有超时，对方接了连接不应答会一直等
pub(crate) const QUERY: Duration = Duration::from_secs(15);

/// 给对手机的一次调用加时限：卡住的服务不能把调用方（守护进程持锁时）一起卡死
pub(crate) async fn limit<T>(
    what: impl Into<ictl_l10n::Text>,
    d: Duration,
    f: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(d, f).await.map_err(|_| DeviceError::Timeout(what.into().with_secs(d.as_secs())))?
}

impl From<IdeviceError> for DeviceError {
    fn from(e: IdeviceError) -> Self {
        match e {
            // lockdown says PasswordProtected, mobile_image_mounter DeviceLocked
            IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => Self::PasswordProtected,
            IdeviceError::DeviceNotFound => Self::NotConnected,
            IdeviceError::DeviceIdentityVerification => Self::IdentityVerification,
            IdeviceError::InvalidHostID => Self::NotPaired,
            IdeviceError::PairingDialogResponsePending => Self::PairingPending,
            IdeviceError::UserDeniedPairing => Self::PairingDenied,
            IdeviceError::DeveloperModeNotEnabled => Self::DeveloperModeOff,
            IdeviceError::Socket(io) if is_tunnel_closed_io(&io) => Self::TunnelClosed(io.to_string()),
            other => Self::Idevice(other.to_string()),
        }
    }
}

fn pairing_denied_message() -> &'static str {
    if cfg!(target_os = "macos") {
        ictl_l10n::tr!(
            "手机拒绝了配对（UserDeniedPairing）。如果手机没有弹出「信任此电脑」，请拔插数据线、确认手机已解锁且未开启 iPhone 镜像，或在 Finder 中先点「信任」后再重试",
            "The phone refused pairing (UserDeniedPairing). If no “Trust This Computer” prompt appeared, replug the USB cable, make sure the phone is unlocked and iPhone Mirroring isn't holding it, or trust it in Finder first and retry"
        )
    } else {
        ictl_l10n::tr!(
            "手机拒绝了配对（UserDeniedPairing）。如果手机没有弹出「信任此电脑」，请拔插数据线、确认手机已解锁后再重试",
            "The phone refused pairing (UserDeniedPairing). If no “Trust This Computer” prompt appeared, replug the USB cable, make sure the phone is unlocked, and retry"
        )
    }
}

pub type Result<T> = std::result::Result<T, DeviceError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdapterClosedError;

    /// A time limit hit while an English request was handled reads in Chinese in the daemon's Chinese log, the
    /// thing that timed out included: it came out «超时：read device info (15 s)»
    #[tokio::test]
    async fn a_timeout_reads_in_the_language_it_is_shown_in() {
        let e = ictl_l10n::scope(ictl_l10n::Lang::En, async {
            limit(
                ictl_l10n::text!("读设备信息", "read device info"),
                Duration::ZERO,
                std::future::pending::<Result<()>>(),
            )
            .await
            .unwrap_err()
        })
        .await;
        let zh = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || e.to_string());
        let en = ictl_l10n::with_lang(ictl_l10n::Lang::En, || e.to_string());
        assert_eq!((zh.as_str(), en.as_str()), ("超时：读设备信息（0 秒）", "Timed out: read device info (0 s)"));
    }

    #[test]
    fn a_coredevice_error_says_what_it_says() {
        let mut dict_class = plist::Dictionary::new();
        dict_class.insert("$classname".into(), "NSDictionary".into());
        let mut ui = plist::Dictionary::new();
        ui.insert("$class".into(), plist::Value::Uid(plist::Uid::new(2)));
        ui.insert("NS.keys".into(), plist::Value::Array(vec![plist::Value::Uid(plist::Uid::new(3))]));
        ui.insert("NS.objects".into(), plist::Value::Array(vec![plist::Value::Uid(plist::Uid::new(4))]));

        let mut top = plist::Dictionary::new();
        top.insert("root".into(), plist::Value::Uid(plist::Uid::new(1)));
        let mut archive = plist::Dictionary::new();
        archive.insert("$version".into(), 100000u64.into());
        archive.insert("$archiver".into(), "NSKeyedArchiver".into());
        archive.insert("$top".into(), plist::Value::Dictionary(top));
        archive.insert(
            "$objects".into(),
            plist::Value::Array(vec![
                "$null".into(),
                plist::Value::Dictionary(ui),
                plist::Value::Dictionary(dict_class),
                "NSLocalizedDescription".into(),
                "The process identifier of the launched application could not be determined.".into(),
            ]),
        );
        let mut bytes = Vec::new();
        plist::Value::Dictionary(archive).to_writer_binary(&mut bytes).unwrap();

        let mut envelope = plist::Dictionary::new();
        envelope.insert("code".into(), plist::Value::Integer(1i64.into()));
        envelope.insert("userInfoWithNSSecureCoding".into(), plist::Value::Data(bytes));
        let formatted = idevice::utils::ns_error::format_ns_error(&plist::Value::Dictionary(envelope)).unwrap();
        assert_eq!(formatted, "The process identifier of the launched application could not be determined.");

        let err = DeviceError::from(IdeviceError::CoreDevice(idevice::core_device::CoreDeviceError::DeviceError(
            formatted.clone(),
        )));
        assert!(err.to_string().contains(&formatted), "{err}");
    }

    /// B1-15 / PR-3C: `jktcp` driver-exit I/O errors carrying [`AdapterClosedError`] map to
    /// `DeviceError::TunnelClosed` (`is_tunnel_closed() == true`), whereas single-stream peer resets and bare-string
    /// `BrokenPipe` / `NetworkUnreachable` errors without `AdapterClosedError` do not.
    #[test]
    fn tunnel_closed_distinguishes_dead_adapter_from_single_stream_reset() {
        for (kind, detail) in [
            (std::io::ErrorKind::NetworkUnreachable, "adapter closed"),
            (std::io::ErrorKind::BrokenPipe, "adapter closed"),
            (std::io::ErrorKind::UnexpectedEof, "transport closed"),
            (std::io::ErrorKind::TimedOut, "transport write timed out"),
        ] {
            let err =
                DeviceError::from(IdeviceError::Socket(std::io::Error::new(kind, AdapterClosedError::new(detail))));
            assert!(matches!(err, DeviceError::TunnelClosed(_)), "{kind:?}: {err:?}");
            assert!(err.is_tunnel_closed(), "{kind:?}");
            assert!(err.is_connection(), "{kind:?}");
        }

        // Bare-string errors without `AdapterClosedError` (including legacy `"adapter closed"` / `"channel closed"`
        // strings) and single-stream errors must NOT trigger tunnel teardown.
        for (kind, msg) in [
            (std::io::ErrorKind::BrokenPipe, "adapter closed"),
            (std::io::ErrorKind::BrokenPipe, "channel closed"),
            (std::io::ErrorKind::NetworkUnreachable, "adapter closed"),
            (std::io::ErrorKind::ConnectionReset, "socket error"),
            (std::io::ErrorKind::BrokenPipe, "stream closed"),
            (std::io::ErrorKind::UnexpectedEof, "eof"),
        ] {
            let from_idevice = DeviceError::from(IdeviceError::Socket(std::io::Error::new(kind, msg)));
            assert!(
                !from_idevice.is_tunnel_closed(),
                "untyped {kind:?}({msg:?}) via IdeviceError must not classify as TunnelClosed: {from_idevice:?}"
            );
            let from_io = DeviceError::Io(std::io::Error::new(kind, msg));
            assert!(
                !from_io.is_tunnel_closed(),
                "untyped {kind:?}({msg:?}) via DeviceError::Io must not classify as TunnelClosed"
            );
        }
    }

    #[test]
    fn pairing_denied_includes_error_token_and_recovery_hints() {
        let zh = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || DeviceError::PairingDenied.to_string());
        let en = ictl_l10n::with_lang(ictl_l10n::Lang::En, || DeviceError::PairingDenied.to_string());
        assert!(zh.contains("UserDeniedPairing"), "{zh}");
        assert!(en.contains("UserDeniedPairing"), "{en}");
        if cfg!(target_os = "macos") {
            assert!(zh.contains("Finder") && zh.contains("iPhone 镜像"), "{zh}");
            assert!(en.contains("Finder") && en.contains("iPhone Mirroring"), "{en}");
        } else {
            assert!(!zh.contains("Finder") && !zh.contains("iPhone 镜像"), "{zh}");
            assert!(!en.contains("Finder") && !en.contains("iPhone Mirroring"), "{en}");
        }
    }
}
