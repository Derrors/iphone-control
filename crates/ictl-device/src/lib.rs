//! 设备层：一台 iPhone 的全部底层能力，基于 `idevice`。
//!
//! - 发现：usbmuxd `get_devices` 与 `Listen` 热插拔事件流（[`watch_endpoints`]）；`doctor` 另用 sysfs（Linux）或 IORegistry（macOS）看 USB 上有没有 iPhone/iPad
//! - 配对、设备信息、开发者模式：lockdown / amfi
//! - 隧道：CoreDeviceProxy + jktcp 用户态 TCP 栈（免 root、不建网卡），RSD 握手（[`Tunnel`]）
//! - 开发者镜像：`cryptexd::installed_ddi` / `install_ddi`（个性化 + TSS）；DDI 下载见 [`ddi`]
//! - HID：universalhidservice（触摸）、indigo（按键、键盘）；**必须同时持有显示媒体流**（[`hid::HidSession`]）
//! - 截图：CoreDevice screencaptureservice
//! - 剪贴板：CoreDevice pasteboardservice，HID 粘贴非 ASCII 文字用（[`Tunnel::paste_text`]）
//! - App：installation_proxy（列出时过滤 `SBAppTags` 含 `hidden` 的后台服务，见 [`apps`]）、安装 IPA
//!
//! 不负责：WDA（见 `ictl-wda`）、状态机（见 `ictl-daemon`）。

pub mod apps;
pub mod ax;
pub mod ddi;
pub mod discovery;
pub mod display;
mod endpoint;
pub mod hid;
mod kept;
mod media;
mod pasteboard;
mod watch;

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use idevice::{
    IdeviceError, IdeviceService, RsdService,
    amfi::AmfiClient,
    core_device::{AppServiceClient, ImageFormat, ScreenCaptureServiceClient},
    core_device_proxy::CoreDeviceProxy,
    crashreportcopymobile::CrashReportCopyMobileClient,
    cryptexd::{Cryptex1Assets, install_ddi, installed_ddi},
    installation_proxy::InstallationProxyClient,
    lockdown::LockdownClient,
    misagent::MisagentClient,
    mobile_image_mounter::ImageMounter,
    os_trace_relay::{OsTraceRelayClient, OsTraceRelayReceiver, stream_flags},
    provider::{IdeviceProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    springboardservices::InterfaceOrientation,
    tcp::handle::AdapterHandle,
    usbmuxd::Connection,
};

pub use apps::AppInfo;
pub use endpoint::{Endpoint, Link, list_devices, list_endpoints, list_endpoints_with, usbmuxd_running};
pub use hid::{Button, HidSession};
pub use ictl_types::{DeviceInfo, ScreenSize};
pub use ictl_ui::Rotation;
pub use idevice::usbmuxd::UsbmuxdAddr;
pub use media::{FULL_BITRATE, LOW_BANDWIDTH_BITRATE, ScreenFeed, ScreenFrame, hevc_codec, hevc_has_parameter_sets};
pub use watch::{MuxEvent, watch_endpoints, watch_endpoints_at};

/// A running log stream from the phone; see [`Device::log_stream`]
pub struct LogStream(OsTraceRelayReceiver);

/// One line of the phone's unified log
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub pid: u32,
    /// Path of the process' executable
    pub process: String,
    pub level: LogLevel,
    pub subsystem: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Notice,
    Error,
    Fault,
}

impl LogStream {
    /// The next entry; an error means the stream is gone (phone unplugged, service stopped)
    pub async fn next(&mut self) -> Result<LogEntry> {
        let e = self.0.next().await?;
        Ok(LogEntry {
            pid: e.pid,
            process: e.filename,
            level: match e.level {
                idevice::os_trace_relay::LogLevel::Info => LogLevel::Info,
                idevice::os_trace_relay::LogLevel::Debug => LogLevel::Debug,
                idevice::os_trace_relay::LogLevel::Error => LogLevel::Error,
                idevice::os_trace_relay::LogLevel::Fault => LogLevel::Fault,
                idevice::os_trace_relay::LogLevel::Notice => LogLevel::Notice,
            },
            subsystem: e.label.map(|l| format!("{}:{}", l.subsystem, l.category)),
            message: e.message,
        })
    }
}

/// 连接标签，出现在设备日志里
pub const LABEL: &str = "iphone-control";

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
    #[error("{}", ictl_l10n::tr!("用户在手机上拒绝了配对", "Pairing was declined on the phone"))]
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
    /// 手机上的 axauditd 卡住时就是这样，重连、重建隧道都没用，要结束它（[`Tunnel::restart_ax_daemon`]）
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
    /// 调用方给的参数不合法（例如 HID 不能输入的字符）。与连接无关，不需要重建会话
    #[error("{0}")]
    InvalidInput(ictl_l10n::Text),
    /// Preparing the pasteboard failed before the paste shortcut was sent.
    #[error("{0}")]
    PasteNotSent(ictl_l10n::Text),
    /// 手机拒绝启动 App（[`Tunnel::launch_in_background`] 回了 NSError）。签名证书被吊销时就是这样：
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

/// True when `io` is `jktcp`'s adapter/driver exit signal (`NetworkUnreachable`, or `BrokenPipe` with
/// `"adapter closed"` / `"channel closed"`), distinguishing a dead tunnel from a single-stream peer RST.
pub(crate) fn is_tunnel_closed_io(io: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    match io.kind() {
        ErrorKind::NetworkUnreachable => true,
        ErrorKind::BrokenPipe => {
            let msg = io.to_string();
            msg.contains("adapter closed") || msg.contains("channel closed")
        }
        _ => false,
    }
}

/// [`Device::redial_soon`]: how long idevice then refuses to dial a Wi-Fi phone that dropped a connection before TLS
const WIFI_REDIAL: Duration = Duration::from_millis(500);

/// usbmuxd、lockdown 这类一问一答的查询的时限。idevice 读应答没有超时，对方接了连接不应答会一直等
const QUERY: Duration = Duration::from_secs(15);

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

pub type Result<T> = std::result::Result<T, DeviceError>;

/// SpringBoard 报的界面方向。它的 `LandscapeLeft`（Home 键在左）是顶边转到了右边
fn rotation_from_interface(orientation: InterfaceOrientation) -> Option<Rotation> {
    match orientation {
        InterfaceOrientation::Portrait => Some(Rotation::Portrait),
        InterfaceOrientation::PortraitUpsideDown => Some(Rotation::UpsideDown),
        InterfaceOrientation::LandscapeRight => Some(Rotation::TopToLeft),
        InterfaceOrientation::LandscapeLeft => Some(Rotation::TopToRight),
        InterfaceOrientation::Unknown => None,
    }
}

/// usbmuxd 报告的一台 USB 设备
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub udid: String,
    pub device_id: u32,
}

/// usbmuxd 地址：环境变量 `USBMUXD_SOCKET_ADDRESS` 优先，否则默认 `/var/run/usbmuxd`
pub fn usbmuxd_addr() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

/// sysfs 里 iPhone/iPad/iPod 的台数：厂商号 05ac、产品名以 iPhone/iPad/iPod 开头（Apple 键盘之类的配件不算）。
/// `root` 一般是 `/sys/bus/usb/devices`。
/// 接着几台时和 usbmuxd 认到的台数比，才看得出「新插的那台没被认出来」
pub fn ios_usb_count(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    let read = |p: &Path, f: &str| std::fs::read_to_string(p.join(f)).map(|v| v.trim().to_owned()).unwrap_or_default();
    entries
        .flatten()
        .filter(|e| {
            let p = e.path();
            read(&p, "idVendor") == "05ac"
                && ["iPhone", "iPad", "iPod"].iter().any(|n| read(&p, "product").starts_with(n))
        })
        .count()
}

/// Linux 上 USB 设备在 sysfs 里的目录
pub const SYSFS_USB: &str = "/sys/bus/usb/devices";

/// 宿主机 USB 上有没有 iPhone/iPad：Linux 读 sysfs（[`ios_usb_count`]），macOS 查 IORegistry。
/// 判断不了（其他系统、`ioreg` 运行失败）返回 `None`，调用方应跳过这项检查而不是当成「没有」。
pub async fn host_ios_usb_present() -> Option<bool> {
    if cfg!(target_os = "linux") {
        return Some(ios_usb_count(Path::new(SYSFS_USB)) > 0);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    // Mac 上没有 sysfs；Apple Silicon 自带的 Apple 设备（键盘、触控板）也不在 IOUSB 平面上，但外接的 Apple 配件会在，
    // 所以按节点名认手机而不是只看厂商号
    let out = tokio::process::Command::new("/usr/sbin/ioreg").args(["-p", "IOUSB", "-w0"]).output().await.ok()?;
    out.status.success().then(|| ioreg_has_ios_device(&String::from_utf8_lossy(&out.stdout)))
}

/// `ioreg -p IOUSB` 的输出里有没有 iPhone/iPad/iPod 节点（形如 `+-o iPhone@00100000  <class IOUSBHostDevice, …>`）
fn ioreg_has_ios_device(out: &str) -> bool {
    out.lines().filter_map(|l| l.split("+-o ").nth(1)).any(|node| {
        let name = node.split('@').next().unwrap_or("");
        ["iPhone", "iPad", "iPod"].contains(&name)
    })
}

/// How a [`Device`] reaches its phone: usbmuxd's route (USB through usbmuxd, Wi-Fi straight to the advertised
/// address over paired, pinned TLS), with the pairing record from usbmuxd, or the one [`discovery`] keeps for a
/// phone it found itself (Linux's usbmuxd exits once the last phone is unplugged, and has no network devices)
#[derive(Clone)]
struct Transport {
    mux: UsbmuxdProvider,
    pairing: Option<idevice::pairing_file::PairingFile>,
    /// Warm lockdown session (reused by read-only queries and [`LockdownClient::start_service_stream`]) and
    /// SpringBoardServices connection ([`kept`]); shared by clones
    kept: Arc<std::sync::Mutex<kept::Kept>>,
}

/// Without the pairing record: its `Debug` prints the private keys
impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport")
            .field("mux", &self.mux)
            .field("pairing", &self.pairing.as_ref().map(|_| "<kept>"))
            .finish()
    }
}

impl IdeviceProvider for Transport {
    fn connect(
        &self,
        port: u16,
    ) -> std::pin::Pin<Box<dyn Future<Output = std::result::Result<idevice::Idevice, IdeviceError>> + Send>> {
        self.mux.connect(port)
    }

    fn label(&self) -> &str {
        self.mux.label()
    }

    fn get_pairing_file(
        &self,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = std::result::Result<idevice::pairing_file::PairingFile, IdeviceError>> + Send>,
    > {
        match &self.pairing {
            Some(p) => {
                let p = p.clone();
                Box::pin(async move { Ok(p) })
            }
            None => self.mux.get_pairing_file(),
        }
    }

    fn requires_network_tls(&self) -> bool {
        self.mux.requires_network_tls()
    }
}

/// 一台设备的句柄。持有 usbmuxd provider 与可复用的热 lockdown / SpringBoard 连接（空闲回收见 [`Device::close_idle_queries`]），其余服务按需建连；隧道见 [`Device::open_tunnel`]。
#[derive(Debug, Clone)]
pub struct Device {
    pub udid: String,
    provider: Arc<Transport>,
    link: Link,
    display_wish: display::DisplayWish,
    ax_request_timeout: Duration,
}

impl Device {
    /// `udid` 为空时取 usbmuxd 看到的第一台 USB 设备
    pub async fn find(udid: Option<&str>) -> Result<Self> {
        let devices = list_devices().await?;
        let dev = match udid {
            Some(u) => devices.into_iter().find(|d| d.udid.eq_ignore_ascii_case(u)),
            None => devices.into_iter().next(),
        }
        .ok_or(DeviceError::NotConnected)?;
        Ok(Self::from_usb(&dev))
    }

    /// 用 [`list_devices`] 列出的一项建句柄（不连 usbmuxd）
    pub fn from_usb(dev: &UsbDevice) -> Self {
        Self::from_endpoint(&Endpoint {
            udid: dev.udid.clone(),
            device_id: dev.device_id,
            link: Link::Usb,
            network_address: None,
        })
    }

    pub fn from_endpoint(dev: &Endpoint) -> Self {
        Self::from_endpoint_with(dev, None)
    }

    /// Creates a handle for `dev`, taking any cached Wi-Fi pairing record from `discovery` when present.
    pub fn from_endpoint_with(dev: &Endpoint, discovery: Option<&discovery::Discovery>) -> Self {
        // a phone found by `discovery` carries the pairing record read for it: usbmuxd may not be there to ask
        let pairing = match dev.link {
            Link::Wifi => discovery.and_then(|d| d.pairing_for(dev)),
            Link::Usb => None,
        };
        Self::build(dev, pairing)
    }

    /// Creates a handle for `dev` using an explicit usbmuxd socket address (for isolated testing or custom mux sockets).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn from_endpoint_at(dev: &Endpoint, addr: UsbmuxdAddr) -> Self {
        Self::build_at(dev, None, addr)
    }

    /// `pairing`: the record to use instead of asking usbmuxd for it
    pub(crate) fn build(dev: &Endpoint, pairing: Option<idevice::pairing_file::PairingFile>) -> Self {
        Self::build_at(dev, pairing, usbmuxd_addr())
    }

    fn build_at(dev: &Endpoint, pairing: Option<idevice::pairing_file::PairingFile>, addr: UsbmuxdAddr) -> Self {
        let provider = UsbmuxdProvider {
            addr,
            tag: dev.device_id,
            udid: dev.udid.clone(),
            device_id: dev.device_id,
            connection_type: match (dev.link, dev.network_address) {
                (Link::Usb, _) => Connection::Usb,
                (Link::Wifi, Some(addr)) => Connection::Network(addr),
                (Link::Wifi, None) => Connection::Unknown("missing network address".into()),
            },
            network_session: Default::default(),
            label: LABEL.into(),
        };
        Self {
            udid: dev.udid.clone(),
            provider: Arc::new(Transport { mux: provider, pairing, kept: Default::default() }),
            link: dev.link,
            display_wish: display::DisplayWish::Auto,
            ax_request_timeout: ictl_ax::session::REQUEST_TIMEOUT,
        }
    }

    /// Sets which display tunnels opened from this handle target (`IPHONE_CONTROL_DISPLAY`).
    pub fn with_display_wish(mut self, wish: display::DisplayWish) -> Self {
        self.display_wish = wish;
        self
    }

    /// Sets the per-request reply timeout for native `remoteAXService` sessions opened from this handle
    /// (`IPHONE_CONTROL_AX_TIMEOUT_MS`). Zero durations are ignored.
    pub fn with_ax_request_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.ax_request_timeout = timeout;
        }
        self
    }

    /// Lockdown's heartbeat to the phone, on a connection of its own ([`discovery`])
    pub(crate) async fn heartbeat(&self) -> Result<idevice::heartbeat::HeartbeatClient> {
        Ok(idevice::heartbeat::HeartbeatClient::connect(&*self.provider).await?)
    }

    /// usbmuxd 给这次连接分的编号。拔插、USB 重新枚举后会变（UDID 不变），旧编号的连接全部失效
    pub fn device_id(&self) -> u32 {
        self.provider.mux.device_id
    }

    pub fn is_endpoint(&self, dev: &Endpoint) -> bool {
        let network_address = match self.provider.mux.connection_type {
            Connection::Network(address) => Some(address),
            _ => None,
        };
        self.link == dev.link
            && self.udid.eq_ignore_ascii_case(&dev.udid)
            && self.device_id() == dev.device_id
            && network_address == dev.network_address
    }

    pub fn link(&self) -> Link {
        self.link
    }

    /// Clones of a selected device share its transport, including its revocation state.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.provider, &other.provider)
    }

    pub fn identity_failed(&self) -> bool {
        self.provider.mux.network_session.identity_failed()
    }

    /// For a caller that spaces its tries itself (the daemon, for the phone it controls). After a Wi-Fi phone drops a
    /// connection before TLS, idevice doesn't dial it again for 30 s as long as no connection was authenticated: every
    /// try within that time fails without reaching the phone, which may have become reachable long before
    pub fn redial_soon(&self) {
        self.provider.mux.network_session.set_retry_backoff(WIFI_REDIAL);
    }

    /// Close the sockets held by this Wi-Fi attachment and reject work from all existing clones.
    pub fn disconnect_wifi(&self) {
        if self.link == Link::Wifi {
            self.provider.mux.network_session.disconnect();
            self.clear_kept();
        }
    }

    /// Unwrapped usbmuxd sockets are allowed only for physically connected devices.
    pub fn usb_provider(&self) -> Result<Arc<dyn IdeviceProvider>> {
        if self.link != Link::Usb {
            return Err(DeviceError::UsbRequired);
        }
        Ok(self.provider.clone())
    }

    /// usbmuxd 里有没有这台手机的配对记录。只有「没有记录」算 false；连不上 usbmuxd 等错误照常返回，
    /// 免得 usbmuxd 抖一下就让状态变成「请在手机上点信任」
    pub async fn paired(&self) -> Result<bool> {
        if self.provider.pairing.is_some() {
            return Ok(true);
        }
        limit(ictl_l10n::text!("查配对记录", "check the pairing record"), QUERY, async {
            let mut mux = endpoint::connect_mux(&self.provider.mux.addr, 0).await?;
            match mux.get_pair_record(&self.udid).await {
                Ok(_) => Ok(true),
                // 没有记录时 usbmuxd 的应答里没有 PairRecordData；记录损坏同样需要重新配对
                Err(IdeviceError::UnexpectedResponse(_)) => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// 发起配对：手机上弹「信任此电脑」。用户还没点时返回 [`DeviceError::PairingPending`]，调用方应轮询重试。
    /// 成功后配对记录交给 usbmuxd 保存（Linux 上是 `/var/lib/lockdown`，macOS 上是 `/var/db/lockdown`）。
    pub async fn pair(&self, host_name: &str) -> Result<()> {
        self.usb_provider()?;
        limit(ictl_l10n::text!("配对", "pair"), Duration::from_secs(30), async {
            let mut mux = endpoint::connect_mux(&self.provider.mux.addr, 0).await?;
            let buid = mux.get_buid().await?;
            let mut lockdown = LockdownClient::connect(&*self.provider).await?;
            let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
            let record = lockdown.pair_once(host_id, buid, Some(host_name)).await?;
            let mut mux = endpoint::connect_mux(&self.provider.mux.addr, 0).await?;
            mux.save_pair_record(&self.udid, record.serialize()?).await?;
            Ok(())
        })
        .await
    }

    /// iOS 17–26: whether the classic personalized image is mounted (by us, Xcode or `devicectl`). A locked phone
    /// or a dropped connection is an error, not «not mounted»
    pub async fn legacy_ddi_mounted(&self) -> Result<bool> {
        limit(ictl_l10n::text!("查询开发者镜像", "query the developer disk image"), QUERY, async {
            let mut mounter = ImageMounter::connect(&*self.provider).await?;
            match mounter.lookup_image("Personalized").await {
                Ok(_) => Ok(true),
                Err(IdeviceError::NotFound) => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// iOS 17–26: mounts the classic personalized image from `dir` ([`ddi::PERSONALIZED_FILES`], checked by the
    /// caller) through lockdown's `mobile_image_mounter` (cryptexd stalls there)
    pub async fn mount_legacy_ddi(&self, dir: &std::path::Path) -> Result<()> {
        let (image, trustcache, manifest) = (
            tokio::fs::read(dir.join("Image.dmg")).await?,
            tokio::fs::read(dir.join("Image.dmg.trustcache")).await?,
            tokio::fs::read(dir.join("BuildManifest.plist")).await?,
        );
        limit(ictl_l10n::text!("挂载开发者镜像", "mount the developer disk image"), Duration::from_secs(180), async {
            // Drop any idle kept lockdown session first, and close the ECID session before the mounter connects:
            // idevice's ImageMounter note wants no active lockdown session held across opening the mounter
            // (mount_personalized opens its own after).
            self.clear_kept_lockdown();
            let ecid = {
                let mut lockdown = LockdownClient::connect(&*self.provider).await?;
                // asked without a session, lockdown may answer GetProhibited
                let pairing = idevice::provider::IdeviceProvider::get_pairing_file(&*self.provider).await?;
                lockdown.start_session(&pairing).await?;
                lockdown
                    .get_value(Some("UniqueChipID"), None)
                    .await?
                    .as_unsigned_integer()
                    .ok_or_else(|| DeviceError::Idevice("the phone gave no UniqueChipID".into()))?
            };
            let mut mounter = ImageMounter::connect(&*self.provider).await?;
            mounter.mount_personalized(&*self.provider, image, trustcache, &manifest, None, ecid).await?;
            Ok(())
        })
        .await
    }

    /// 名称、型号、iOS 版本（USB 不需要配对；Wi-Fi 需配对并复用热 lockdown 会话）
    pub async fn info(&self) -> Result<DeviceInfo> {
        limit(ictl_l10n::text!("读设备信息", "read device info"), QUERY, self.info_inner()).await
    }

    pub async fn wifi_connections(&self) -> Result<bool> {
        self.query_kept_lockdown(
            async |client| read_wifi_connections(client).await.ok(),
            || {
                limit("EnableWifiConnections", QUERY, async {
                    let mut kept = self.open_paired_lockdown().await?;
                    let enabled = read_wifi_connections(&mut kept.client).await?;
                    Ok((kept, enabled))
                })
            },
        )
        .await
    }

    pub async fn set_wifi_connections(&self, enabled: bool) -> Result<()> {
        self.usb_provider()?;
        limit("EnableWifiConnections", QUERY, async {
            // Mutating RPC: always run once on a fresh lockdown session rather than retrying on kept.
            let mut lockdown = self.open_paired_lockdown().await?.client;
            lockdown.set_value("EnableWifiConnections", enabled.into(), Some(WIRELESS_LOCKDOWN)).await?;
            if read_wifi_connections(&mut lockdown).await? != enabled {
                return Err(DeviceError::Idevice("EnableWifiConnections readback did not match".into()));
            }
            Ok(())
        })
        .await
    }

    async fn info_inner(&self) -> Result<DeviceInfo> {
        match self.link {
            Link::Usb => {
                // Must work on unpaired USB devices without StartSession; never store in Kept::lockdown.
                let mut lockdown = LockdownClient::connect(&*self.provider).await?;
                let (info, _healthy) = read_device_info(&self.udid, &mut lockdown).await?;
                Ok(info)
            }
            Link::Wifi => info_wifi_on(&self.udid, &*self.provider, &self.provider.kept).await,
        }
    }

    /// 手机上装着的全部描述文件（.mobileprovision 原始内容，经 misagent 读）。装 App 时随包带的描述文件会留在这里，
    /// 用它判断「这台手机上的 WDA 还能用多久」：同一个 Apple ID 给几台手机先后签过，每台装的是各自那一次签的
    pub async fn installed_profiles(&self) -> Result<Vec<Vec<u8>>> {
        limit(ictl_l10n::text!("读描述文件", "read provisioning profiles"), QUERY, async {
            Ok(self.connect_service::<MisagentClient>().await?.copy_all().await?)
        })
        .await
    }

    pub async fn developer_mode_enabled(&self) -> Result<bool> {
        limit(ictl_l10n::text!("查开发者模式", "check Developer Mode"), QUERY, async {
            Ok(self.connect_service::<AmfiClient>().await?.get_developer_mode_status().await?)
        })
        .await
    }

    /// 让「设置 → 隐私与安全性」里出现开发者模式开关（打开仍需用户在手机上操作）
    pub async fn reveal_developer_mode(&self) -> Result<()> {
        self.usb_provider()?;
        limit(ictl_l10n::text!("显示开发者模式开关", "reveal the Developer Mode switch"), QUERY, async {
            Ok(self.connect_service::<AmfiClient>().await?.reveal_developer_mode_option_in_ui().await?)
        })
        .await
    }

    /// 建立 CoreDeviceProxy 用户态隧道并完成 RSD 握手。锁屏时报 [`DeviceError::PasswordProtected`]。
    pub async fn open_tunnel(&self) -> Result<Tunnel> {
        self.finish_tunnel(self.connect_service::<CoreDeviceProxy>()).await
    }

    /// Compare the default CDTunnel MTU against the production Wi-Fi cap on a test device.
    #[cfg(feature = "debug-cmds")]
    pub async fn open_tunnel_for_mtu_probe(&self, use_device_mtu: bool) -> Result<Tunnel> {
        if use_device_mtu {
            return self
                .finish_tunnel(async { Ok(CoreDeviceProxy::connect_with_device_mtu(&*self.provider).await?) })
                .await;
        }
        self.open_tunnel().await
    }

    async fn finish_tunnel(&self, connection: impl Future<Output = Result<CoreDeviceProxy>>) -> Result<Tunnel> {
        limit(ictl_l10n::text!("建隧道", "open the tunnel"), Duration::from_secs(30), async {
            let proxy = connection.await?;
            let rsd_port = proxy.tunnel_info().server_rsd_port;
            tracing::debug!("CoreDeviceProxy tunnel: MTU {}", proxy.tunnel_info().mtu);
            let mut adapter = proxy.create_software_tunnel()?.to_async_handle();
            if !matches!(adapter.peer_ip(), std::net::IpAddr::V6(ip) if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_loopback() && ip.to_ipv4_mapped().is_none()) {
                return Err(DeviceError::Idevice("invalid tunnel peer IPv6 address".into()));
            }
            let stream = adapter.connect(rsd_port).await?;
            let handshake = RsdHandshake::new(stream).await?;
            Ok(Tunnel {
                adapter,
                handshake,
                hid: None,
                ax: None,
                ax_cache: ax::SpringBoardCache::default(),
                screenshots: None,
                app_service: None,
                pasteboard: pasteboard::PasteboardPool::default(),
                display_info: None,
                display: display::DisplayState::default(),
                display_wish: self.display_wish.clone(),
                ax_request_timeout: self.ax_request_timeout,
            })
        })
        .await
    }

    /// 已安装的 App。`include_system` 为 false 只列用户 App，为 true 只列系统 App（含 `SBAppTags: ["hidden"]`
    /// 系统服务供进程反查，展示层再过滤）。走 `Browse` + `ReturnAttributes` 仅拉取必需字段，比全量 `Lookup` 快 3–4 倍；
    /// 直接通过 `proxy.idevice` 读分块响应，避免 `idevice::InstallationProxyClient::browse` 在末尾 `Status=Complete`
    /// 刷误报 WARN 并在中途 `Error` 时静默返回截断列表。
    pub async fn list_apps(&self, include_system: bool) -> Result<Vec<AppInfo>> {
        limit(ictl_l10n::text!("列出 App", "list apps"), Duration::from_secs(30), async {
            let mut proxy = self.connect_service::<InstallationProxyClient>().await?;
            let mut cmd = plist::Dictionary::new();
            cmd.insert("Command".into(), plist::Value::String("Browse".into()));
            cmd.insert("ClientOptions".into(), browse_apps_options(include_system));
            send_idevice_plist(&mut proxy.idevice, &plist::Value::Dictionary(cmd)).await?;
            let raw = collect_browse_apps(&mut proxy.idevice).await?;
            Ok(apps::parse_apps_list(raw))
        })
        .await
    }

    /// 经 usbmuxd 直连手机上的 TCP 端口（`iphone-control wda-bridge` 用）
    pub async fn connect_port(&self, port: u16) -> Result<Box<dyn idevice::ReadWrite>> {
        self.usb_provider()?;
        let dev = limit(ictl_l10n::text!("连接手机端口", "connect to a port on the phone"), QUERY, async {
            let mut mux = endpoint::connect_mux(&self.provider.mux.addr, self.device_id()).await?;
            // Use the same mux connection for the lookup and dial. A daemon restart between
            // them closes this socket, so its replacement cannot reinterpret the old number.
            if !mux.get_devices().await?.iter().any(|d| {
                d.connection_type == Connection::Usb
                    && d.device_id == self.device_id()
                    && d.udid.eq_ignore_ascii_case(&self.udid)
            }) {
                return Err(DeviceError::NotConnected);
            }
            Ok(mux.connect_to_device(self.device_id(), port, LABEL).await?)
        })
        .await?;
        dev.get_socket().ok_or_else(|| {
            DeviceError::Idevice(ictl_l10n::tr!("连接没有套接字", "the connection has no socket").into())
        })
    }

    /// 上传并安装 .ipa 或 .app 目录（idevice 每次上传到唯一的 PublicStaging 文件名，支持并发安装）
    pub async fn install(&self, package: &Path) -> Result<()> {
        // 含上传几十 MB 的包，USB 2 上也就一两分钟
        let timeout = Duration::from_secs(if self.link == Link::Wifi { 1200 } else { 600 });
        limit(ictl_l10n::text!("安装", "install"), timeout, async {
            idevice::utils::installation::install_package(&*self.provider, package, None).await?;
            Ok(())
        })
        .await
    }

    /// Removes an app by bundle ID (installation_proxy)
    pub async fn uninstall(&self, bundle_id: &str) -> Result<()> {
        limit(ictl_l10n::text!("卸载", "uninstall"), Duration::from_secs(120), async {
            let mut proxy = self.connect_service::<InstallationProxyClient>().await?;
            proxy.uninstall(bundle_id, None).await?;
            Ok(())
        })
        .await
    }

    /// Triggers `com.apple.crashreportmover` on the kept lockdown session so recent crash logs are
    /// moved into the AFC-accessible directory before listing.
    async fn flush_crash_reports(&self) -> Result<()> {
        let mut idevice = self.start_service_stream("com.apple.crashreportmover").await?;
        let _ = idevice.read_raw(4).await?;
        if let Some(mut socket) = idevice.get_socket() {
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;
        }
        Ok(())
    }

    /// Names of the crash reports in the top directory, after asking the phone to move new ones there
    pub async fn crash_reports(&self) -> Result<Vec<String>> {
        limit(ictl_l10n::text!("列出崩溃报告", "list crash reports"), Duration::from_secs(30), async {
            // without the flush, reports from the last minutes may not be visible yet; it is only a hint
            let _ = self.flush_crash_reports().await;
            let mut c = self.connect_service::<CrashReportCopyMobileClient>().await?;
            Ok(c.ls(None).await?)
        })
        .await
    }

    /// One crash report's content
    pub async fn crash_report(&self, name: &str) -> Result<Vec<u8>> {
        limit(ictl_l10n::text!("读取崩溃报告", "read crash report"), Duration::from_secs(30), async {
            let mut c = self.connect_service::<CrashReportCopyMobileClient>().await?;
            Ok(c.pull(name).await?)
        })
        .await
    }

    /// Opens the Web Inspector service (inspectable pages and WebViews)
    pub async fn web_inspector(&self) -> Result<ictl_webinspector::WebInspector> {
        limit(ictl_l10n::text!("打开 Web Inspector", "open the Web Inspector"), QUERY, async {
            let stream =
                self.start_service_stream_with_tls_io(ictl_webinspector::WebInspector::service_name().as_ref()).await?;
            ictl_webinspector::WebInspector::open_stream(stream).await.map_err(|e| match e {
                ictl_webinspector::Error::Device(e) => e.into(),
                // kept as I/O so the caller can tell the phone closed the connection (Web Inspector off)
                ictl_webinspector::Error::Io(e) => DeviceError::Io(e),
                e => DeviceError::Idevice(e.to_string()),
            })
        })
        .await
    }

    /// Starts the phone's unified log stream (`os_trace_relay`), every process, live only without debug messages
    /// (`stream_flags::LIVE`). Asking for debug messages makes every process on the phone emit them (~650 lines/s
    /// instead of ~80 on an idle iPhone) and visibly slows gestures; asking for historical entries replays past lines
    /// as if they just happened.
    pub async fn log_stream(&self) -> Result<LogStream> {
        let inner = limit(ictl_l10n::text!("打开日志流", "open the log stream"), QUERY, async {
            let client = self.connect_service::<OsTraceRelayClient>().await?;
            Ok(client.start_trace_with_flags(None, 65_535, stream_flags::LIVE).await?)
        })
        .await?;
        Ok(LogStream(inner))
    }
}

const WIRELESS_LOCKDOWN: &str = "com.apple.mobile.wireless_lockdown";

async fn read_wifi_connections(lockdown: &mut LockdownClient) -> Result<bool> {
    let value = lockdown.get_value(Some("EnableWifiConnections"), Some(WIRELESS_LOCKDOWN)).await?;
    value.as_boolean().ok_or_else(|| DeviceError::Idevice("EnableWifiConnections is not a boolean".into()))
}

/// Wi-Fi [`Device::info`]: reuses `kept`'s warm paired lockdown session when fresh, or opens a fresh paired
/// lockdown session and keeps it warm when the read completes cleanly without fallback transport errors.
pub(crate) async fn info_wifi_on(
    udid: &str,
    provider: &dyn IdeviceProvider,
    kept: &std::sync::Mutex<kept::Kept>,
) -> Result<DeviceInfo> {
    // Bind `held` in its own statement so the MutexGuard drops BEFORE awaiting (never hold across `.await`).
    let held = kept.lock().unwrap_or_else(|p| p.into_inner()).take_lockdown(std::time::Instant::now());
    if let Some(mut held) = held {
        if let Ok(Some(info)) = tokio::time::timeout(kept::KEPT_TRY, read_info_kept(udid, &mut held.client)).await {
            kept.lock().unwrap_or_else(|p| p.into_inner()).put_lockdown(held, std::time::Instant::now());
            return Ok(info);
        }
        drop(held);
    }
    let pairing = provider.get_pairing_file().await?;
    let mut fresh = kept::open_paired_lockdown_on(provider, &pairing).await?;
    let (info, healthy) = read_device_info(udid, &mut fresh.client).await?;
    if healthy {
        kept.lock().unwrap_or_else(|p| p.into_inner()).put_lockdown(fresh, std::time::Instant::now());
    }
    Ok(info)
}

/// Fast-path Wi-Fi info probe on a kept lockdown session: returns `Some(info)` only when the root dictionary
/// arrives cleanly with all identity fields.
///
/// On an already-authenticated `LockdownClient`, `get_value` only performs plist framing over the existing TLS
/// stream and never yields `IdeviceError::DeviceIdentityVerification`. If a sibling connection records an identity
/// failure on the shared `NetworkSession`, `NetworkSession` shuts down tracked sockets (so this probe gets EOF and
/// drops the kept client) and the subsequent `open_paired_lockdown_on` immediately fails in
/// `NetworkSession::connect` with `IdentityVerification` without opening a new TCP connection.
async fn read_info_kept(udid: &str, lockdown: &mut LockdownClient) -> Option<DeviceInfo> {
    match lockdown.get_value(None, None).await {
        Ok(plist::Value::Dictionary(dict)) => {
            let info = device_info_from_dict(udid, &dict);
            (!info.name.is_empty() && !info.product_type.is_empty() && !info.product_version.is_empty()).then_some(info)
        }
        Ok(_) | Err(_) => None,
    }
}

/// Reads the root lockdown dictionary in one RPC, falling back to keyed queries if any field is omitted.
/// Returns `(info, healthy)` where `healthy` is `true` iff no fallback RPC errored on the connection.
async fn read_device_info(udid: &str, lockdown: &mut LockdownClient) -> Result<(DeviceInfo, bool)> {
    let mut info = DeviceInfo { udid: udid.to_owned(), ..Default::default() };
    match lockdown.get_value(None, None).await {
        Ok(plist::Value::Dictionary(dict)) => {
            info = device_info_from_dict(udid, &dict);
            if !info.name.is_empty() && !info.product_type.is_empty() && !info.product_version.is_empty() {
                return Ok((info, true));
            }
            tracing::debug!("lockdown root get_value omitted some identity keys, querying missing fields");
        }
        Ok(other) => {
            tracing::debug!(
                "lockdown root get_value returned non-dictionary ({other:?}), falling back to keyed queries"
            );
        }
        Err(e) if matches!(e, IdeviceError::Socket(_) | IdeviceError::DeviceIdentityVerification) => {
            return Err(e.into());
        }
        Err(e) => {
            tracing::debug!("lockdown root get_value failed ({e}), falling back to keyed queries");
        }
    }
    let mut healthy = true;
    let mut get = async |key: &str| -> String {
        match lockdown.get_value(Some(key), None).await {
            Ok(v) => v.as_string().map(str::to_owned).unwrap_or_default(),
            Err(e) => {
                healthy = false;
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!("读设备信息 {key} 失败：{e}", "Reading device info {key} failed: {e}")
                );
                String::new()
            }
        }
    };
    if info.name.is_empty() {
        info.name = get("DeviceName").await;
    }
    if info.product_type.is_empty() {
        info.product_type = get("ProductType").await;
    }
    if info.product_version.is_empty() {
        info.product_version = get("ProductVersion").await;
    }
    Ok((info, healthy))
}

/// [`Tunnel::restore_pasteboard`] 的结果
#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardRestore {
    /// 原来的内容已经写回
    Restored,
    /// 粘贴后剪贴板被别人改过：不覆盖，留着现在的内容
    ChangedMeanwhile,
    Failed(String),
}

/// [`Tunnel::paste_text`] 存下的原剪贴板，等粘贴弹窗答完再写回（[`Tunnel::restore_pasteboard`]）
#[derive(Debug, Clone)]
pub struct PendingRestore {
    items: Vec<pasteboard::Item>,
    /// 粘贴用的文字和写进去后的改动计数：剪贴板还是它，才说明期间没人改过
    text: String,
    change_count: Option<i64>,
}

impl PendingRestore {
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn for_test(text: &str) -> Self {
        Self { items: Vec::new(), text: text.to_owned(), change_count: None }
    }
}

async fn write_back(
    pasteboard: &mut pasteboard::PasteboardPool,
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    items: &[pasteboard::Item],
) -> ClipboardRestore {
    match limit(ictl_l10n::text!("还原剪贴板", "restore the pasteboard"), Duration::from_secs(10), async {
        pasteboard.write(adapter, handshake, items).await
    })
    .await
    {
        Ok(()) => ClipboardRestore::Restored,
        Err(e) => ClipboardRestore::Failed(e.to_string()),
    }
}

/// 一条活着的隧道。HID、截图、cryptexd 都经它访问 RSD 服务；丢掉它隧道就断了。
///
/// HID 会话归隧道所有：它持有屏幕媒体流，必须在隧道断开之前停掉，否则手机端一直挂着这个会话
/// （灵动岛「配对的电脑」图标常驻、不会自动锁屏，进程退出和拔插数据线都清不掉）。
/// 所以不要直接丢掉 `Tunnel`，用 [`Tunnel::close`]。
pub struct Tunnel {
    adapter: AdapterHandle,
    handshake: RsdHandshake,
    hid: Option<HidSession>,
    /// remoteAXService（[`ax`]），用时才开
    ax: Option<ax::AxSession>,
    /// 本隧道上的 SpringBoard 进程号、应用元素及空树抑制缓存（[`ax::SpringBoardCache`]）
    ax_cache: ax::SpringBoardCache,
    /// 截屏服务的连接，留着复用（[`Tunnel::screenshot_png`]）；每次调用前 `take()` 保证取消安全
    screenshots: Option<kept::Held<ScreenCaptureServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// AppService 的复用连接（[`Tunnel::processes`]、[`Tunnel::launch_foreground`]、[`Tunnel::signal`]）；
    /// 每次调用前 `take()` 保证取消安全
    app_service: Option<kept::Held<AppServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// 剪贴板服务的读写复用连接（[`Tunnel::paste_text`]、[`Tunnel::restore_pasteboard`]）
    pasteboard: pasteboard::PasteboardPool,
    /// The `getdisplayinfo` connection, kept for reuse ([`Tunnel::target_display`]); `take()`n before each call
    display_info: Option<kept::Held<idevice::core_device::CoreDeviceServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// Which display screenshots and HID go to ([`display`])
    display: display::DisplayState,
    /// Configured `IPHONE_CONTROL_DISPLAY` selection for this tunnel
    display_wish: display::DisplayWish,
    /// Per-request reply timeout for `remoteAXService` sessions on this tunnel (`IPHONE_CONTROL_AX_TIMEOUT_MS`)
    ax_request_timeout: Duration,
}

/// TCP to the phone's side of one authenticated tunnel: how WDA is reached over Wi-Fi, listening on that address only
/// (docs/dev/wifi.md 5.5). Dead once the tunnel is closed
#[derive(Debug, Clone)]
pub struct TunnelConnector(AdapterHandle);

impl TunnelConnector {
    pub async fn connect(&self, port: u16) -> Result<Box<dyn idevice::ReadWrite>> {
        limit(ictl_l10n::text!("经隧道连接", "connect through the tunnel"), QUERY, async {
            Ok(Box::new(self.0.clone().connect(port).await?) as Box<dyn idevice::ReadWrite>)
        })
        .await
    }
}

impl Tunnel {
    /// The phone's address inside the tunnel: what a WDA reached over Wi-Fi listens on (`USE_IP`). A new tunnel may
    /// have another one
    pub fn server_address(&self) -> std::net::IpAddr {
        self.adapter.peer_ip()
    }

    pub fn connector(&self) -> TunnelConnector {
        TunnelConnector(self.adapter.clone())
    }

    /// Whether the underlying userspace TCP/TUN adapter driver task has already exited.
    pub fn is_closed(&self) -> bool {
        self.adapter.is_closed()
    }

    /// Test-only tunnel backed by an in-memory duplex transport; dropping the returned peer ends the
    /// underlying `jktcp` adapter driver so [`Self::is_closed`] flips to `true`.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn for_test_duplex() -> (Self, tokio::io::DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(4096);
        let ip = |n: u16| std::net::IpAddr::V6(std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, n));
        let tunnel = Self {
            adapter: idevice::tcp::adapter::Adapter::new(Box::new(ours), ip(1), ip(2)).to_async_handle(),
            handshake: RsdHandshake {
                services: Default::default(),
                protocol_version: 0,
                properties: Default::default(),
                uuid: String::new(),
            },
            hid: None,
            ax: None,
            ax_cache: ax::SpringBoardCache::default(),
            screenshots: None,
            app_service: None,
            pasteboard: pasteboard::PasteboardPool::default(),
            display_info: None,
            display: display::DisplayState::default(),
            display_wish: display::DisplayWish::Auto,
            ax_request_timeout: ictl_ax::session::REQUEST_TIMEOUT,
        };
        (tunnel, theirs)
    }

    /// Sets which display this tunnel targets (`IPHONE_CONTROL_DISPLAY`).
    pub fn set_display_wish(&mut self, wish: display::DisplayWish) {
        self.display_wish = wish;
    }

    /// Test-only helper to seed the tunnel's cached display listing without a live CoreDevice peer.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn seed_displays_for_test(&mut self, list: &[display::DeviceDisplay]) {
        self.display.listed(std::time::Instant::now(), list, &self.display_wish);
    }

    /// RSD 里是否提供某个服务（例如 iOS 27 的 `com.apple.coredevice.hid.universalhidservice`）
    pub fn has_service(&self, name: &str) -> bool {
        self.handshake.services.contains_key(name)
    }

    /// 已挂载的开发者镜像版本，未挂载返回 None
    pub async fn ddi_mounted(&mut self) -> Result<Option<String>> {
        limit(ictl_l10n::text!("查询开发者镜像", "query the developer disk image"), Duration::from_secs(20), async {
            Ok(installed_ddi(&mut self.adapter, &mut self.handshake).await?.map(|c| c.version))
        })
        .await
    }

    /// 个性化并安装开发者镜像。`restore_dir` 见 [`ddi::ensure_cache`]
    pub async fn mount_ddi(&mut self, restore_dir: &Path) -> Result<String> {
        let assets = Cryptex1Assets::load(restore_dir).await?;
        // 含 TSS 联网签票
        limit(ictl_l10n::text!("挂载开发者镜像", "mount the developer disk image"), Duration::from_secs(180), async {
            Ok(install_ddi(&mut self.adapter, &mut self.handshake, &assets).await?.version)
        })
        .await
    }

    /// The screen in the format the phone calls `format` (`requestedFormat`). Probed on iOS 27.2.1 (iPhone 15 Pro Max)
    /// and iPadOS 26.7.3: Apple's `ScreenshotImageFormat` enum only accepts `"png"` and rejects `jpeg`, `jpg`, `heic`,
    /// `heif`, `tiff`, `bmp`, `webp`, `avif`, and `raw` with `Cannot initialize ScreenshotImageFormat from invalid String value`.
    pub async fn screenshot_as(&mut self, format: &str) -> Result<Vec<u8>> {
        limit(ictl_l10n::text!("截图", "screenshot"), Duration::from_secs(30), async {
            let port = self
                .handshake
                .services
                .get("com.apple.coredevice.screencaptureservice")
                .map(|s| s.port)
                .ok_or_else(|| DeviceError::Idevice("the phone offers no screencaptureservice".into()))?;
            let stream: Box<dyn idevice::ReadWrite> = Box::new(self.adapter.connect(port).await?);
            let mut c = idevice::core_device::CoreDeviceServiceClient::new(stream).await?;
            let mut req = plist::Dictionary::new();
            req.insert("requestedFormat".into(), format.into());
            let res = c
                .invoke_with_plist_action(
                    "com.apple.coredevice.feature.capturescreenshot",
                    req,
                    "com.apple.coredevice.action.capturescreenshot",
                )
                .await?;
            match res.as_dictionary().and_then(|d| d.get("image")) {
                Some(plist::Value::Data(image)) => Ok(image.clone()),
                _ => Err(DeviceError::Idevice("the screenshot came without an image".into())),
            }
        })
        .await
    }

    /// The screen as PNG, on the screen capture service's connection kept from the last time: the first request on
    /// a new one does the service's handshake too (0.82 s against 0.30 s for the next ones on a simple screen).
    ///
    /// Cancellation safety: the kept connection is `take()`n out *before* awaiting and only restored after a complete
    /// `Ok` round-trip, so an outer timeout never leaves a half-read RemoteXPC stream in the pool.
    pub async fn screenshot_png(&mut self) -> Result<Vec<u8>> {
        // the display in use on a phone with more than one (a foldable); None: the primary one, as before
        let target = self.target_display().await.map(|d| d.unique_id);
        let target = target.as_deref();
        limit(ictl_l10n::text!("截图", "screenshot"), Duration::from_secs(30), async {
            if let Some(mut h) = self.screenshots.take().filter(kept::Held::fresh) {
                match h.client.take_screenshot(target, ImageFormat::Png).await {
                    Ok(png) => {
                        self.screenshots = Some(kept::Held::new(h.client));
                        return Ok(png);
                    }
                    Err(e) => {
                        tracing::debug!("screenshot on the kept connection failed, connecting again: {e}");
                    }
                }
            }
            let mut c = ScreenCaptureServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let png = c.take_screenshot(target, ImageFormat::Png).await?;
            self.screenshots = Some(kept::Held::new(c));
            Ok(png)
        })
        .await
    }

    /// HID 会话；没有就开一个：先启动显示媒体流（HID 的授权闸门，码率上限 `max_bitrate`，见 media.rs），再连
    /// universalhidservice 和 indigo。已经开着就照旧用，不管它的码率上限
    pub async fn hid(&mut self, screen: ScreenSize, max_bitrate: u32) -> Result<&mut HidSession> {
        if self.hid.is_none() {
            // the HID gate's screen stream must be for the display in use, or touches go nowhere (a foldable)
            let display = self.target_display().await;
            // 各步自带时限（见 HidSession::open）：不能在这里整体取消，否则起来一半的媒体流没人停
            let h = HidSession::open(&mut self.adapter, &mut self.handshake, screen, max_bitrate, display).await?;
            self.hid = Some(h);
        }
        let h = self.hid.as_mut().expect("刚建好");
        h.screen = screen.portrait();
        Ok(h)
    }

    pub fn hid_open(&self) -> bool {
        self.hid.is_some()
    }

    /// The display screenshots and HID go to on a phone with more than one ([`display`]): the active one, or the one
    /// `IPHONE_CONTROL_DISPLAY` names. Asked at most every 1.5 s (`DISPLAY_TTL`); `None` on a phone with one display (old behaviour)
    pub async fn target_display(&mut self) -> Option<display::DeviceDisplay> {
        let wish = self.display_wish.clone();
        if let display::Next::Known(d) = self.display.next(std::time::Instant::now(), &wish) {
            return d;
        }
        if self.display_info_port().is_none() {
            if self.display.no_service(std::time::Instant::now()) {
                tracing::info!("The phone offers no {}: using its primary display", display::DISPLAY_INFO_FEATURE);
            }
            return None;
        }
        match self.list_displays().await {
            Ok(list) => match self.display.listed(std::time::Instant::now(), &list, &wish) {
                Some((summary, true)) => tracing::warn!("Displays: {summary}"),
                Some((summary, false)) => tracing::info!("Displays: {summary}"),
                None => {}
            },
            Err(e) => {
                if self.display.failed(std::time::Instant::now(), &wish) {
                    tracing::warn!(
                        "Listing the phone's displays failed (keeping the last choice, asking less often): {e}"
                    );
                }
            }
        }
        self.display.chosen().cloned()
    }

    /// The size of each of the phone's own displays (portrait points), from the last listing; empty before one
    pub fn display_sizes(&self) -> &[ScreenSize] {
        self.display.sizes()
    }

    /// The display [`Self::target_display`] chose last, without asking the phone
    pub fn current_display(&self) -> Option<&display::DeviceDisplay> {
        self.display.chosen()
    }

    /// The port of the RSD service that offers [`display::DISPLAY_INFO_FEATURE`]
    fn display_info_port(&self) -> Option<u16> {
        self.handshake
            .services
            .values()
            .find(|s| s.features.as_ref().is_some_and(|f| f.iter().any(|x| x == display::DISPLAY_INFO_FEATURE)))
            .map(|s| s.port)
    }

    /// The phone's displays (CoreDevice `getdisplayinfo`), on the connection kept from the last time
    pub async fn list_displays(&mut self) -> Result<Vec<display::DeviceDisplay>> {
        let started = std::time::Instant::now();
        let mut kept_connection = false;
        let raw = limit(ictl_l10n::text!("查询显示屏", "list the displays"), Duration::from_secs(5), async {
            if let Some(mut h) = self.display_info.take().filter(kept::Held::fresh) {
                match h
                    .client
                    .invoke_with_plist_action(
                        display::DISPLAY_INFO_FEATURE,
                        plist::Dictionary::new(),
                        display::DISPLAY_INFO_ACTION,
                    )
                    .await
                {
                    Ok(v) => {
                        self.display_info = Some(kept::Held::new(h.client));
                        kept_connection = true;
                        return Ok(v);
                    }
                    Err(e) => tracing::debug!("display info on the kept connection failed, connecting again: {e}"),
                }
            }
            let port = self
                .display_info_port()
                .ok_or_else(|| DeviceError::Idevice("the phone offers no display info service".into()))?;
            let stream: Box<dyn idevice::ReadWrite> = Box::new(self.adapter.connect(port).await?);
            let mut c = idevice::core_device::CoreDeviceServiceClient::new(stream).await?;
            let v = c
                .invoke_with_plist_action(
                    display::DISPLAY_INFO_FEATURE,
                    plist::Dictionary::new(),
                    display::DISPLAY_INFO_ACTION,
                )
                .await?;
            self.display_info = Some(kept::Held::new(c));
            Ok(v)
        })
        .await?;
        tracing::debug!(
            "display info in {} ms ({} connection)",
            started.elapsed().as_millis(),
            if kept_connection { "kept" } else { "new" }
        );
        let list = display::parse_displays(&raw);
        if list.is_empty() {
            let text = format!("{raw:?}");
            let text = truncate_utf8(&text, 2000);
            // an iPad (iPadOS 27.2.1) lists its one display without IDs: nothing to choose, so no warning there
            if display::listed_entries(&raw) > 1 {
                tracing::warn!("The phone's display info lists several displays but names none: {text}");
            } else {
                tracing::debug!("The phone's display info names no display (one display): {text}");
            }
        } else {
            tracing::debug!("display info: {raw:?}");
        }
        Ok(list)
    }

    /// Where the open HID session has a finger down (HID coordinates), if it has
    pub fn hid_contact(&self) -> Option<(u16, u16)> {
        self.hid.as_ref().and_then(HidSession::contact)
    }

    /// The HID session if it is already open (no request to the phone)
    pub fn open_hid(&mut self) -> Option<&mut HidSession> {
        self.hid.as_mut()
    }

    /// 经剪贴板输入文字（HID 后备路线输入中文等非 ASCII 用），HID 会话要已经开着（[`Self::hid`]）：
    ///
    /// 1. 存下原来的剪贴板（读不出来、或有不能原样写回的内容时照样粘贴，只是不还原：返回 None）
    /// 2. 写入 `text`，读回核对；对不上就不粘贴，报错
    /// 3. 按 Cmd-V。整段一次粘贴，中文输入法不会把它当成拼音
    ///
    /// iOS 把经 `dtpasteboardd` 写入的内容当成别的 App 的，Cmd-V 也要用户确认：App 弹出「“备忘录”想从“dtpasteboardd”
    /// 粘贴」，点「允许粘贴」才粘进去（iPhone16,2 / iOS 27.2.1 的备忘录，每次都弹）。剪贴板一改，这个弹窗就消失，什么也
    /// 不粘，所以这里不还原：调用方等弹窗答完再用返回的 [`PendingRestore`] 调 [`Self::restore_pasteboard`]。
    /// 手机不确认按键，没有输入框获得焦点时什么也粘不上，结果要看屏幕
    pub async fn paste_text(&mut self, text: &str) -> Result<Option<PendingRestore>> {
        let Tunnel { adapter, handshake, hid, pasteboard, .. } = self;
        let Some(hid) = hid.as_mut() else {
            return Err(DeviceError::InvalidInput(ictl_l10n::text!("HID 会话没开", "The HID session isn't open")));
        };
        if !pasteboard::supported(handshake) {
            return Err(DeviceError::InvalidInput(ictl_l10n::text!(
                "手机没有提供剪贴板服务，HID 不能输入非 ASCII 文字",
                "The phone offers no pasteboard service, so HID can't type non-ASCII text"
            )));
        }
        // 读不出来不影响粘贴；连接卡住时别等太久
        let saved = limit(ictl_l10n::text!("读剪贴板", "read the pasteboard"), Duration::from_secs(5), async {
            pasteboard.read(adapter, handshake).await
        })
        .await
        .ok()
        .and_then(|c| c.items);
        let ours = pasteboard::text_items(text);
        let written = limit(ictl_l10n::text!("写剪贴板", "write the pasteboard"), Duration::from_secs(10), async {
            pasteboard.write(adapter, handshake, &ours).await?;
            pasteboard.read(adapter, handshake).await
        })
        .await
        .map_err(|e| {
            DeviceError::PasteNotSent(ictl_l10n::textf!(
                "文字写不进剪贴板，没有粘贴：{e}",
                "The text couldn't be put on the pasteboard; nothing was pasted: {e}"
            ))
        })?;
        if written.text.as_deref() != Some(text) {
            // 还没粘贴，马上写回
            if let Some(items) = &saved {
                write_back(pasteboard, adapter, handshake, items).await;
            }
            return Err(DeviceError::PasteNotSent(ictl_l10n::text!(
                "文字写进剪贴板后读回来对不上，没有粘贴",
                "The text read back from the pasteboard didn't match what was written; nothing was pasted"
            )));
        }
        hid.paste_shortcut().await.map_err(|e| {
            DeviceError::Idevice(ictl_l10n::trf!(
                "按 Cmd-V 失败（可能已经按下，先截图确认）：{e}",
                "Pressing Cmd-V failed (it may have gone through; take a screenshot first): {e}"
            ))
        })?;
        Ok(saved.map(|items| PendingRestore { items, text: text.to_owned(), change_count: written.change_count }))
    }

    /// 把 [`Self::paste_text`] 存下的原剪贴板写回去。剪贴板已经不是粘贴的那段文字（期间有人复制了别的）就不动它
    pub async fn restore_pasteboard(&mut self, p: PendingRestore) -> ClipboardRestore {
        let Tunnel { adapter, handshake, pasteboard, .. } = self;
        let now = limit(ictl_l10n::text!("读剪贴板", "read the pasteboard"), Duration::from_secs(5), async {
            pasteboard.read(adapter, handshake).await
        })
        .await;
        match now {
            Ok(now) if now.text.as_deref() != Some(p.text.as_str()) || now.change_count != p.change_count => {
                ClipboardRestore::ChangedMeanwhile
            }
            Ok(_) => write_back(pasteboard, adapter, handshake, &p.items).await,
            Err(e) => ClipboardRestore::Failed(e.to_string()),
        }
    }

    /// 停掉 HID 会话（含屏幕媒体流），隧道保留
    pub async fn close_hid(&mut self) -> bool {
        if let Some(h) = self.hid.take() {
            // boxed: the future holds the whole session, and callers that may close it would carry that
            return tokio::time::timeout(Duration::from_secs(3), Box::pin(h.close())).await.unwrap_or(false);
        }
        false
    }

    /// Closes kept tunnel RemoteXPC connections (pasteboard, screen capture, app service) idle for `kept::KEEP_FOR`.
    pub fn close_idle(&mut self) {
        self.pasteboard.drop_idle();
        let now = std::time::Instant::now();
        if self.screenshots.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.screenshots = None;
        }
        if self.app_service.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.app_service = None;
        }
        if self.display_info.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.display_info = None;
        }
    }

    /// 在后台启动一个 App（DVT processcontrol，选项 `ActivateSuspended`），先结束已在运行的实例，返回进程号。
    ///
    /// 不带启动参数。前台启动（CoreDevice appservice，或 processcontrol 不带 `ActivateSuspended`）
    /// 锁屏时会被 SpringBoard 拒绝（`RequestDenied … Locked`），后台启动不会（iPhone16,2 / iOS 27.0.1 真机）。
    /// 用来启动 WDA 时，runner 自己合成测试配置，不需要主机持有 XCTest 会话（见 `docs/dev/wda-dependency-research.md`）。
    /// `env` 是这个进程的环境变量（WDA 的 `USE_IP` 就靠它）
    pub async fn launch_in_background(&mut self, bundle_id: &str, env: &[(&str, &str)]) -> Result<u64> {
        use idevice::dvt::{
            errors::DvtError, process_control::ProcessControlClient, remote_server::RemoteServerClient,
        };
        limit(ictl_l10n::text!("后台启动 App", "launch an app in the background"), Duration::from_secs(60), async {
            let mut dvt: RemoteServerClient<Box<dyn idevice::ReadWrite>> =
                RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let mut pc = ProcessControlClient::new(&mut dvt).await?;
            let mut opts = plist::Dictionary::new();
            opts.insert("StartSuspendedKey".into(), plist::Value::Boolean(false));
            opts.insert("ActivateSuspended".into(), plist::Value::Boolean(true));
            opts.insert("KillExisting".into(), plist::Value::Boolean(true));
            match pc.launch_with_options(bundle_id, environment(env), Vec::new(), opts).await {
                Ok(pid) => Ok(pid),
                Err(IdeviceError::Dvt(DvtError::LaunchFailed(info))) => {
                    Err(DeviceError::LaunchRefused(format_launch_error(&info)))
                }
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// When each running process started, as the phone says (DVT deviceinfo `runningProcesses`, `startDate`): by
    /// pid, as a text that is the same for the same process and differs for another one with that pid later (after
    /// the phone restarted, say). A process whose start isn't given is left out
    pub async fn process_starts(&mut self) -> Result<std::collections::HashMap<u64, String>> {
        use idevice::dvt::remote_server::RemoteServerClient;
        limit(ictl_l10n::text!("读进程启动时间", "read when processes started"), Duration::from_secs(20), async {
            let mut dvt: RemoteServerClient<Box<dyn idevice::ReadWrite>> =
                RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let mut ch = dvt.make_channel("com.apple.instruments.server.services.deviceinfo").await?;
            ch.call_method(Some(plist::Value::String("runningProcesses".into())), None, true).await?;
            let reply = ch.read_message().await?;
            Ok(process_starts_of(reply.data.as_ref()))
        })
        .await
    }

    /// Launches an app in front (a running one comes to the front without restarting), with `url` for it to open;
    /// returns its process. SpringBoard refuses while the phone is locked. Reuses the kept `AppServiceClient`
    /// connection (cancel-safe via `take()`, retrying once on a fresh connection only for transport failures).
    pub async fn launch_foreground(&mut self, bundle_id: &str, url: Option<&str>) -> Result<u64> {
        limit(ictl_l10n::text!("启动 App", "launch the app"), Duration::from_secs(30), async {
            if let Some(mut h) = self.app_service.take().filter(kept::Held::fresh) {
                match h
                    .client
                    .launch_application_with_payload_url(bundle_id, &[], false, false, None, None, None, url)
                    .await
                {
                    Ok(resp) => {
                        self.app_service = Some(kept::Held::new(h.client));
                        return Ok(u64::from(resp.pid));
                    }
                    Err(e) if is_app_service_device_error(&e) => {
                        self.app_service = Some(kept::Held::new(h.client));
                        return Err(e.into());
                    }
                    Err(e) if is_app_service_transport_error(&e) => {
                        tracing::debug!("appservice launch on kept connection failed, reconnecting: {e}");
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let mut c = AppServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            match c.launch_application_with_payload_url(bundle_id, &[], false, false, None, None, None, url).await {
                Ok(resp) => {
                    self.app_service = Some(kept::Held::new(c));
                    Ok(u64::from(resp.pid))
                }
                Err(e) if is_app_service_device_error(&e) => {
                    self.app_service = Some(kept::Held::new(c));
                    Err(e.into())
                }
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// Sends `pid` a signal (9 ends it) through CoreDevice AppService, reusing the kept connection.
    pub async fn signal(&mut self, pid: u64, signal: u32) -> Result<()> {
        limit(ictl_l10n::text!("结束进程", "end a process"), Duration::from_secs(20), async {
            if let Some(mut h) = self.app_service.take().filter(kept::Held::fresh) {
                match h.client.send_signal(pid as u32, signal).await {
                    Ok(_) => {
                        self.app_service = Some(kept::Held::new(h.client));
                        return Ok(());
                    }
                    Err(e) if is_app_service_device_error(&e) => {
                        self.app_service = Some(kept::Held::new(h.client));
                        return Err(e.into());
                    }
                    Err(e) if is_app_service_transport_error(&e) => {
                        tracing::debug!("appservice signal on kept connection failed, reconnecting: {e}");
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let mut c = AppServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            match c.send_signal(pid as u32, signal).await {
                Ok(_) => {
                    self.app_service = Some(kept::Held::new(c));
                    Ok(())
                }
                Err(e) if is_app_service_device_error(&e) => {
                    self.app_service = Some(kept::Held::new(c));
                    Err(e.into())
                }
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// 手机上正在运行的进程：（进程号，可执行文件路径）。复用 `AppServiceClient` 长连接（断线自动重连一次），
    /// 顺带刷新缓存的 SpringBoard 进程号
    pub async fn processes(&mut self) -> Result<Vec<(u64, String)>> {
        let out = limit(ictl_l10n::text!("列出进程", "list processes"), Duration::from_secs(20), async {
            if let Some(mut h) = self.app_service.take().filter(kept::Held::fresh) {
                match h.client.list_processes().await {
                    Ok(procs) => {
                        self.app_service = Some(kept::Held::new(h.client));
                        return Ok(procs
                            .into_iter()
                            .map(|p| (u64::from(p.pid), p.executable_url.map(|u| u.relative).unwrap_or_default()))
                            .collect::<Vec<_>>());
                    }
                    Err(e) => {
                        tracing::debug!("appservice list_processes on kept connection failed, reconnecting: {e}");
                    }
                }
            }
            let mut c = AppServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let procs = c.list_processes().await?;
            self.app_service = Some(kept::Held::new(c));
            Ok(procs
                .into_iter()
                .map(|p| (u64::from(p.pid), p.executable_url.map(|u| u.relative).unwrap_or_default()))
                .collect::<Vec<_>>())
        })
        .await?;
        self.ax_cache.observe_processes(&out, std::time::Instant::now());
        Ok(out)
    }

    /// 关掉隧道：先停 HID 的屏幕媒体流与无障碍会话，再在时限内关闭隧道适配器（超时直接丢弃句柄，
    /// 避免 Wi-Fi 静默掉线且内核发送缓冲写满时卡死持锁调用方）
    pub async fn close(mut self) -> bool {
        let stopped = self.close_hid().await;
        self.close_ax().await;
        if !close_adapter_bounded(self.adapter.close(), ADAPTER_CLOSE_TIMEOUT).await {
            tracing::warn!(
                "tunnel adapter close timed out after {}s; dropping handle",
                ADAPTER_CLOSE_TIMEOUT.as_secs()
            );
        }
        stopped
    }
}

/// Upper bound on waiting for the userspace TCP/TUN adapter (`jktcp`) to flush and shut down on teardown.
/// When a wireless device disappears without sending RST and the peer socket send buffer is full, `adapter.close()`
/// can block indefinitely in `flush_outbox`; capping it prevents callers holding the daemon device lock from wedging.
/// Note: on timeout, dropping the handle unblocks the caller immediately, but the `jktcp` driver task can remain
/// parked in `flush_outbox` (`self.peer.write(...).await`) holding its socket fd until the write errors out; the
/// root fix is bounding `flush_outbox` in `Derrors/jktcp` (tracked in Track F3).
const ADAPTER_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Awaits `close` for at most `limit`, returning `true` if it finished in time and `false` on timeout.
async fn close_adapter_bounded<F, T>(close: F, limit: Duration) -> bool
where
    F: std::future::Future<Output = T>,
{
    tokio::time::timeout(limit, close).await.is_ok()
}

/// [`Tunnel::process_starts`] from `runningProcesses`' reply: an array of dictionaries with `pid` and `startDate`
/// (an NSDate, decoded as a date, a number of seconds, or a dictionary holding `NS.time`)
fn process_starts_of(data: Option<&plist::Value>) -> std::collections::HashMap<u64, String> {
    use plist::Value;
    let start = |v: &Value| -> Option<String> {
        match v {
            Value::Date(d) => Some(format!("{:?}", std::time::SystemTime::from(*d))),
            Value::Real(r) => Some(format!("{r:.6}")),
            Value::Integer(i) => i.as_signed().map(|i| i.to_string()),
            Value::Dictionary(d) => match d.get("NS.time")? {
                Value::Real(r) => Some(format!("{r:.6}")),
                Value::Integer(i) => i.as_signed().map(|i| i.to_string()),
                _ => None,
            },
            _ => None,
        }
    };
    data.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let d = p.as_dictionary()?;
                    let pid = d.get("pid")?.as_unsigned_integer()?;
                    Some((pid, start(d.get("startDate")?)?))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Maximum single plist payload accepted from `installation_proxy` `Browse` (matches `idevice::Idevice::read_plist`).
const MAX_BROWSE_PLIST_LEN: usize = 64 * 1024 * 1024;

/// Sends a length-prefixed XML plist over an established [`idevice::Idevice`] service connection.
async fn send_idevice_plist(idevice: &mut idevice::Idevice, msg: &plist::Value) -> Result<()> {
    let mut body = Vec::new();
    msg.to_writer_xml(&mut body).map_err(|e| DeviceError::Idevice(e.to_string()))?;
    let len = u32::try_from(body.len()).map_err(|_| DeviceError::Idevice("browse request too large".into()))?;
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&body);
    idevice.send_raw(&framed).await?;
    Ok(())
}

/// Reads one length-prefixed XML/binary plist dictionary over an established [`idevice::Idevice`] service connection.
async fn read_idevice_plist(idevice: &mut idevice::Idevice) -> Result<plist::Dictionary> {
    let hdr = idevice.read_raw(4).await?;
    let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    if len > MAX_BROWSE_PLIST_LEN {
        return Err(DeviceError::Idevice(format!("oversized plist response ({len} bytes)")));
    }
    let body = idevice.read_raw(len).await?;
    let val: plist::Value =
        plist::from_bytes(&body).map_err(|e| DeviceError::Idevice(format!("invalid plist response: {e}")))?;
    val.into_dictionary().ok_or_else(|| DeviceError::Idevice("unexpected non-dictionary plist response".into()))
}

trait BrowseReader: Send {
    fn read_response(&mut self) -> impl std::future::Future<Output = Result<plist::Dictionary>> + Send;
}

impl BrowseReader for idevice::Idevice {
    async fn read_response(&mut self) -> Result<plist::Dictionary> {
        read_idevice_plist(self).await
    }
}

/// Reads chunked `installation_proxy` `Browse` responses until `Status == "Complete"`.
///
/// Unlike `idevice::InstallationProxyClient::browse` (which warns and breaks on any chunk lacking `CurrentList`,
/// emitting a spurious `WARN` on the final `{"Status": "Complete"}` frame and silently returning truncated lists on
/// `{"Error": ...}`), this checks `Error` first, appends any `CurrentList` entries, finishes cleanly on
/// `Status == "Complete"` (including when the final frame also carries `CurrentList`), and rejects unexpected frames.
async fn collect_browse_apps<R: BrowseReader>(reader: &mut R) -> Result<Vec<plist::Value>> {
    let mut values = Vec::new();
    loop {
        let mut res = reader.read_response().await?;
        if let Some(err) = res.get("Error") {
            let code = match err {
                plist::Value::String(s) => s.clone(),
                plist::Value::Integer(n) => res
                    .get("ErrorString")
                    .and_then(plist::Value::as_string)
                    .map(str::to_owned)
                    .unwrap_or_else(|| n.to_string()),
                other => format!("{other:?}"),
            };
            if matches!(code.as_str(), "PasswordProtected" | "DeviceLocked") {
                return Err(DeviceError::PasswordProtected);
            }
            let msg = match res.get("ErrorDescription").and_then(plist::Value::as_string) {
                Some(desc) if !desc.is_empty() => format!("{code} ({desc})"),
                _ => code,
            };
            return Err(DeviceError::Idevice(format!("installation_proxy Browse failed: {msg}")));
        }
        let has_list = if let Some(list) = res.remove("CurrentList").and_then(plist::Value::into_array) {
            values.extend(list);
            true
        } else {
            false
        };
        if res.get("Status").and_then(plist::Value::as_string) == Some("Complete") {
            return Ok(values);
        }
        if !has_list {
            return Err(DeviceError::Idevice(format!(
                "UnexpectedResponse: installation_proxy Browse frame lacked CurrentList and Status=Complete (keys: {:?})",
                res.keys().collect::<Vec<_>>()
            )));
        }
    }
}

/// `ClientOptions` passed to `installation_proxy`'s `Browse` command so the phone only serializes the 7 fields
/// `ictl-device` actually uses instead of 40+ full Info.plist keys per app.
fn browse_apps_options(include_system: bool) -> plist::Value {
    let mut opts = plist::Dictionary::new();
    opts.insert("ApplicationType".into(), plist::Value::String(if include_system { "System" } else { "User" }.into()));
    opts.insert(
        "ReturnAttributes".into(),
        plist::Value::Array(
            [
                "CFBundleIdentifier",
                "CFBundleDisplayName",
                "CFBundleName",
                "CFBundleExecutable",
                "Path",
                "SBAppTags",
                "CFBundleURLTypes",
            ]
            .into_iter()
            .map(|k| plist::Value::String(k.into()))
            .collect(),
        ),
    );
    plist::Value::Dictionary(opts)
}

/// Prefix of `s` at most `max_bytes` long, stopping on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Extracts [`DeviceInfo`] from a single root lockdown dictionary (`get_value(None, None)`).
fn device_info_from_dict(udid: &str, dict: &plist::Dictionary) -> DeviceInfo {
    let get = |k: &str| dict.get(k).and_then(plist::Value::as_string).map(str::to_owned).unwrap_or_default();
    DeviceInfo {
        udid: udid.to_owned(),
        name: get("DeviceName"),
        product_type: get("ProductType"),
        product_version: get("ProductVersion"),
    }
}

/// Application-level CoreDevice error cleanly delivered over a live RemoteXPC stream (e.g. device locked, ESRCH):
/// the connection stayed in sync and mutating RPCs must not be retried.
fn is_app_service_device_error(e: &IdeviceError) -> bool {
    matches!(e, IdeviceError::CoreDevice(idevice::core_device::CoreDeviceError::DeviceError(_)))
}

/// Transport/stream error on an idle kept `AppServiceClient` where reconnecting once is safe.
fn is_app_service_transport_error(e: &IdeviceError) -> bool {
    matches!(
        e,
        IdeviceError::Socket(_)
            | IdeviceError::NoEstablishedConnection
            | IdeviceError::SessionInactive
            | IdeviceError::Xpc(
                idevice::xpc::errors::XpcError::HttpStreamReset | idevice::xpc::errors::XpcError::HttpGoAway(_)
            )
    )
}

/// Formats a structured `NSError` from `ProcessControlClient::launch_with_options`, keeping the numeric
/// `NSError code` visible whenever present alongside any decoded domain/description.
fn format_launch_error(info: &idevice::utils::ns_error::NsErrorInfo) -> String {
    match (info.format_message(), info.code) {
        (Some(msg), Some(code)) if !msg.contains(&format!("code {code}")) => format!("NSError code {code}: {msg}"),
        (Some(msg), _) => msg,
        (None, Some(code)) => format!("NSError code {code}"),
        (None, None) => "NSError".into(),
    }
}

/// A launch's environment as processcontrol takes it
fn environment(env: &[(&str, &str)]) -> plist::Dictionary {
    env.iter().map(|(k, v)| ((*k).to_owned(), plist::Value::String((*v).to_owned()))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process's start in any of the forms an NSDate is decoded to; one without a start is left out
    /// Regression case 334: a phone that drops a connection before TLS isn't dialled again for 30 s, so tries within
    /// seconds of a switch to Wi-Fi never reached it
    #[tokio::test]
    async fn a_wifi_phone_is_dialled_again_soon_when_asked() {
        use idevice::lockdown::LockdownClient;
        let phone = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = phone.local_addr().unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::default().self_signed(&key).unwrap().der().clone();
        let record = idevice::pairing_file::PairingFile {
            device_certificate: cert.clone(),
            host_private_key: key.serialize_pem().into_bytes(),
            host_certificate: cert.clone(),
            root_private_key: vec![],
            root_certificate: cert,
            system_buid: "test".into(),
            host_id: "test".into(),
            escrow_bag: None,
            wifi_mac_address: String::new(),
            udid: None,
        };
        for soon in [true, false] {
            let ep = Endpoint { udid: "TEST".into(), device_id: 1, link: Link::Wifi, network_address: Some(addr) };
            let d = Device::from_endpoint(&ep);
            if soon {
                d.redial_soon();
            }
            let (socket, peer) = tokio::join!(d.provider.connect(addr.port()), phone.accept());
            drop(peer);
            assert!(LockdownClient::new(socket.unwrap()).start_session(&record).await.is_err());
            assert!(d.provider.connect(addr.port()).await.is_err(), "held up at first either way");
            tokio::time::sleep(WIFI_REDIAL + Duration::from_millis(100)).await;
            let again = d.provider.connect(addr.port()).await;
            assert_eq!(again.is_ok(), soon, "{:?}", again.err());
            if soon {
                phone.accept().await.unwrap();
            }
        }
    }

    #[test]
    fn process_starts_are_read_in_every_form() {
        use plist::{Dictionary, Value};
        let p = |pid: u64, start: Option<Value>| {
            let mut d = Dictionary::new();
            d.insert("pid".into(), Value::Integer(pid.into()));
            if let Some(s) = start {
                d.insert("startDate".into(), s);
            }
            Value::Dictionary(d)
        };
        let mut ns = Dictionary::new();
        ns.insert("NS.time".into(), Value::Real(786_000_000.25));
        let list = Value::Array(vec![
            p(10, Some(Value::Real(786_000_000.5))),
            p(11, Some(Value::Dictionary(ns))),
            p(12, None),
            p(13, Some(Value::Date(std::time::SystemTime::UNIX_EPOCH.into()))),
        ]);
        let got = process_starts_of(Some(&list));
        assert_eq!(got.get(&10).map(String::as_str), Some("786000000.500000"));
        assert_eq!(got.get(&11).map(String::as_str), Some("786000000.250000"));
        assert!(!got.contains_key(&12));
        assert!(got.contains_key(&13));
        assert!(process_starts_of(None).is_empty());
    }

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
    fn the_launch_environment_is_a_dictionary_of_strings() {
        let env = environment(&[("USE_IP", "127.0.0.1")]);
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("USE_IP").and_then(plist::Value::as_string), Some("127.0.0.1"));
        assert!(environment(&[]).is_empty());
    }

    #[test]
    fn springboard_interface_orientation_preserves_all_four_directions() {
        use InterfaceOrientation::*;
        assert_eq!(rotation_from_interface(Portrait), Some(Rotation::Portrait));
        assert_eq!(rotation_from_interface(PortraitUpsideDown), Some(Rotation::UpsideDown));
        assert_eq!(rotation_from_interface(LandscapeRight), Some(Rotation::TopToLeft));
        assert_eq!(rotation_from_interface(LandscapeLeft), Some(Rotation::TopToRight));
        assert_eq!(rotation_from_interface(Unknown), None);
    }

    #[cfg(unix)]
    #[test]
    fn ios_usb_count_counts_iphones_and_ipads_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let dev = |name: &str, vendor: &str, product: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("idVendor"), format!("{vendor}\n")).unwrap();
            std::fs::write(d.join("product"), format!("{product}\n")).unwrap();
        };
        dev("5-1", "05ac", "iPhone");
        dev("7-1", "05ac", "iPad");
        dev("3-1", "05ac", "Magic Keyboard");
        dev("1-1", "2109", "USB2.0 Hub");
        // 接口目录没有 idVendor
        std::fs::create_dir_all(root.join("5-1:1.0")).unwrap();
        assert_eq!(ios_usb_count(&root), 2);
        drop(tmp);
        assert_eq!(ios_usb_count(&root), 0);
    }

    #[test]
    fn same_udid_new_mux_id_is_new_connection() {
        let first = UsbDevice { udid: "00008130-00AA00AA00AA00AA".into(), device_id: 2 };
        let ep = |udid: &str, device_id: u32| Endpoint {
            udid: udid.into(),
            device_id,
            link: Link::Usb,
            network_address: None,
        };
        let d = Device::from_usb(&first);
        assert_eq!(d.device_id(), 2);
        assert!(d.same_session(&d.clone()));
        assert!(!d.same_session(&Device::from_usb(&first)), "separate sessions may reuse the same mux ID");
        assert!(d.is_endpoint(&ep(&first.udid, first.device_id)));
        // 拔插后 usbmuxd 重新编号：UDID 相同也要当成新连接
        assert!(!d.is_endpoint(&ep(&first.udid, 3)));
        assert!(!d.is_endpoint(&ep("other", first.device_id)));
    }

    #[test]
    fn ioreg_finds_phone_node() {
        let with = "+-o Root  <class IORegistryEntry, id 0x100000100, retain 35>
  +-o AppleT8122USBXHCI@00000000  <class AppleT8122USBXHCI, id 0x1000003f8, registered>
  | +-o iPhone@00100000  <class IOUSBHostDevice, id 0x10009fe32, registered, matched>
  +-o AppleT8122USBXHCI@02000000  <class AppleT8122USBXHCI, id 0x100000424, registered>";
        assert!(ioreg_has_ios_device(with));
        let without = "+-o Root  <class IORegistryEntry>
  +-o AppleT8122USBXHCI@00000000  <class AppleT8122USBXHCI>
  | +-o Magic Keyboard@00100000  <class IOUSBHostDevice>";
        assert!(!ioreg_has_ios_device(without));
    }

    /// Neither debug messages (they slow the phone) nor the past (it was read as new)
    #[test]
    fn the_stream_is_live_only() {
        use idevice::os_trace_relay::stream_flags::*;
        assert_eq!(LIVE & (DEBUG | HISTORICAL), 0);
        assert_eq!(LIVE, PAYLOAD | CALLSTACK);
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

    #[test]
    fn device_info_is_extracted_from_single_root_dictionary() {
        let mut dict = plist::Dictionary::new();
        dict.insert("DeviceName".into(), "Test iPhone".into());
        dict.insert("ProductType".into(), "iPhone16,2".into());
        dict.insert("ProductVersion".into(), "27.2.1".into());
        let info = device_info_from_dict("00008130-TEST", &dict);
        assert_eq!(info.udid, "00008130-TEST");
        assert_eq!(info.name, "Test iPhone");
        assert_eq!(info.product_type, "iPhone16,2");
        assert_eq!(info.product_version, "27.2.1");

        let empty = device_info_from_dict("00008130-TEST", &plist::Dictionary::new());
        assert_eq!((empty.name.as_str(), empty.product_type.as_str(), empty.product_version.as_str()), ("", "", ""));
    }

    #[test]
    fn app_service_errors_distinguish_device_rejection_from_dropped_transport() {
        let locked = IdeviceError::CoreDevice(idevice::core_device::CoreDeviceError::DeviceError("locked".into()));
        assert!(is_app_service_device_error(&locked));
        assert!(!is_app_service_transport_error(&locked));

        let reset = IdeviceError::Xpc(idevice::xpc::errors::XpcError::HttpStreamReset);
        assert!(is_app_service_transport_error(&reset));
        assert!(!is_app_service_device_error(&reset));

        let io = IdeviceError::Socket(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"));
        assert!(is_app_service_transport_error(&io));

        let unexpected = IdeviceError::UnexpectedResponse("bad".into());
        assert!(!is_app_service_device_error(&unexpected));
        assert!(!is_app_service_transport_error(&unexpected));
    }

    #[tokio::test]
    async fn close_adapter_bounded_returns_on_completion_and_timeout() {
        assert!(close_adapter_bounded(async { Ok::<(), std::io::Error>(()) }, Duration::from_secs(1)).await);

        let started = std::time::Instant::now();
        let completed = close_adapter_bounded(std::future::pending::<()>(), Duration::from_millis(40)).await;
        assert!(!completed, "stalled adapter close must time out instead of blocking forever");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn truncate_utf8_stops_on_char_boundary() {
        assert_eq!(truncate_utf8("abc", 10), "abc");
        assert_eq!(truncate_utf8("abc", 2), "ab");
        // "中" is 3 UTF-8 bytes, "😀" is 4 UTF-8 bytes
        assert_eq!(truncate_utf8("a中文", 0), "");
        assert_eq!(truncate_utf8("a中文", 1), "a");
        assert_eq!(truncate_utf8("a中文", 2), "a");
        assert_eq!(truncate_utf8("a中文", 3), "a");
        assert_eq!(truncate_utf8("a中文", 4), "a中");
        assert_eq!(truncate_utf8("😀x", 3), "");
        assert_eq!(truncate_utf8("😀x", 4), "😀");
    }

    #[test]
    fn launch_refused_formats_structured_ns_error_info() {
        use idevice::utils::ns_error::NsErrorInfo;

        let code_only = NsErrorInfo {
            domain: None,
            code: Some(3),
            localized_description: None,
            localized_failure_reason: None,
            underlying: None,
        };
        assert_eq!(format_launch_error(&code_only), "NSError code 3");

        let with_desc = NsErrorInfo {
            domain: Some("FBSOpenApplicationServiceErrorDomain".into()),
            code: Some(1),
            localized_description: Some("The request to open failed.".into()),
            localized_failure_reason: None,
            underlying: None,
        };
        assert_eq!(format_launch_error(&with_desc), "NSError code 1: The request to open failed.");

        let domain_and_code = NsErrorInfo {
            domain: Some("DTXErrorDomain".into()),
            code: Some(7),
            localized_description: None,
            localized_failure_reason: None,
            underlying: None,
        };
        assert_eq!(format_launch_error(&domain_and_code), "DTXErrorDomain (code 7)");

        let err = DeviceError::LaunchRefused(format_launch_error(&with_desc));
        let zh = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || err.to_string());
        assert_eq!(zh, "手机拒绝启动（NSError code 1: The request to open failed.）");
    }

    /// B1-15: `jktcp` driver-exit I/O errors map to `DeviceError::TunnelClosed` (`is_tunnel_closed() == true`),
    /// whereas single-stream peer resets (`ConnectionReset`, `"stream closed"`) do not.
    #[test]
    fn tunnel_closed_distinguishes_dead_adapter_from_single_stream_reset() {
        let net_unreach = DeviceError::from(IdeviceError::Socket(std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            "adapter closed",
        )));
        assert!(matches!(net_unreach, DeviceError::TunnelClosed(_)), "{net_unreach:?}");
        assert!(net_unreach.is_tunnel_closed());
        assert!(net_unreach.is_connection());

        let broken_adapter = DeviceError::from(IdeviceError::Socket(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "adapter closed",
        )));
        assert!(matches!(broken_adapter, DeviceError::TunnelClosed(_)));
        assert!(broken_adapter.is_tunnel_closed());

        let broken_channel = DeviceError::from(IdeviceError::Socket(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "channel closed",
        )));
        assert!(matches!(broken_channel, DeviceError::TunnelClosed(_)));
        assert!(broken_channel.is_tunnel_closed());

        // Single-stream errors must NOT trigger tunnel teardown.
        let peer_rst = DeviceError::from(IdeviceError::Socket(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "socket error",
        )));
        assert!(!peer_rst.is_tunnel_closed());
        let stream_closed = DeviceError::from(IdeviceError::Socket(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "stream closed",
        )));
        assert!(!stream_closed.is_tunnel_closed());
        let eof = DeviceError::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"));
        assert!(!eof.is_tunnel_closed());
    }

    #[test]
    fn browse_apps_options_sets_type_and_return_attributes() {
        for (system, want_ty) in [(false, "User"), (true, "System")] {
            let v = browse_apps_options(system);
            let d = v.as_dictionary().unwrap();
            assert_eq!(d.get("ApplicationType").and_then(plist::Value::as_string), Some(want_ty));
            let attrs: Vec<&str> = d
                .get("ReturnAttributes")
                .and_then(plist::Value::as_array)
                .unwrap()
                .iter()
                .filter_map(plist::Value::as_string)
                .collect();
            for req in [
                "CFBundleIdentifier",
                "CFBundleDisplayName",
                "CFBundleName",
                "CFBundleExecutable",
                "Path",
                "SBAppTags",
                "CFBundleURLTypes",
            ] {
                assert!(attrs.contains(&req), "missing attribute {req} in {attrs:?}");
            }
        }
    }

    /// B2-7: `collect_browse_apps` handles chunked `CurrentList` + `Status=Complete` (with or without a final
    /// `CurrentList`), empty `Complete`-only responses, mid-stream `Error` (failing instead of returning partial
    /// results), `PasswordProtected`, unexpected frames, and framed plist round-trip over `idevice::Idevice`.
    #[tokio::test]
    async fn browse_apps_collects_chunks_and_fails_on_error_or_unexpected_frame() {
        use std::collections::VecDeque;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct VecReader(VecDeque<plist::Dictionary>);
        impl BrowseReader for VecReader {
            async fn read_response(&mut self) -> Result<plist::Dictionary> {
                self.0.pop_front().ok_or_else(|| DeviceError::Idevice("unexpected EOF in test reader".into()))
            }
        }

        let app_val = |bid: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("CFBundleIdentifier".into(), plist::Value::String(bid.into()));
            d.insert("CFBundleDisplayName".into(), plist::Value::String(bid.into()));
            plist::Value::Dictionary(d)
        };
        let chunk = |apps: Vec<plist::Value>, status: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("CurrentList".into(), plist::Value::Array(apps));
            d.insert("Status".into(), plist::Value::String(status.into()));
            d
        };
        let status_only = |status: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("Status".into(), plist::Value::String(status.into()));
            d
        };

        // 1. Normal multi-chunk response ending with `{"Status": "Complete"}` (no CurrentList on final frame).
        let mut r = VecReader(VecDeque::from([
            chunk(vec![app_val("com.a"), app_val("com.b")], "Browsing"),
            chunk(vec![app_val("com.c")], "Browsing"),
            status_only("Complete"),
        ]));
        let got = collect_browse_apps(&mut r).await.unwrap();
        let bids: Vec<_> = apps::parse_apps_list(got).into_iter().map(|a| a.bundle_id).collect();
        assert_eq!(bids, vec!["com.a", "com.b", "com.c"]);

        // 2. Final `Status=Complete` frame also carrying a `CurrentList` appends it before completing.
        let mut r = VecReader(VecDeque::from([chunk(vec![app_val("com.only")], "Complete")]));
        let got = collect_browse_apps(&mut r).await.unwrap();
        let bids: Vec<_> = apps::parse_apps_list(got).into_iter().map(|a| a.bundle_id).collect();
        assert_eq!(bids, vec!["com.only"]);

        // 3. Empty list: single `{"Status": "Complete"}` frame returns Ok(empty).
        let mut r = VecReader(VecDeque::from([status_only("Complete")]));
        assert!(collect_browse_apps(&mut r).await.unwrap().is_empty());

        // 4. Mid-stream Error frame MUST return Err carrying Error + ErrorDescription, NEVER truncated Ok(partial).
        let mut err_frame = plist::Dictionary::new();
        err_frame.insert("Error".into(), plist::Value::String("APIInternalError".into()));
        err_frame.insert("ErrorDescription".into(), plist::Value::String("browse aborted mid-stream".into()));
        let mut r = VecReader(VecDeque::from([chunk(vec![app_val("com.partial")], "Browsing"), err_frame]));
        let err = collect_browse_apps(&mut r).await.unwrap_err().to_string();
        assert!(err.contains("APIInternalError") && err.contains("browse aborted mid-stream"), "{err}");

        // 4b. Device-locked Error maps to DeviceError::PasswordProtected.
        let mut locked = plist::Dictionary::new();
        locked.insert("Error".into(), plist::Value::String("PasswordProtected".into()));
        let mut r = VecReader(VecDeque::from([locked]));
        assert!(matches!(collect_browse_apps(&mut r).await, Err(DeviceError::PasswordProtected)));

        // 5. Unexpected frame (neither CurrentList nor Complete nor Error) fails with UnexpectedResponse.
        let mut r = VecReader(VecDeque::from([status_only("Browsing")]));
        let err = collect_browse_apps(&mut r).await.unwrap_err().to_string();
        assert!(err.contains("UnexpectedResponse"), "{err}");

        // 6. Wire round-trip over real `idevice::Idevice` framing (`send_idevice_plist` + `collect_browse_apps`).
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut dev = idevice::Idevice::new(Box::new(ours), "test-browse");
        let server = tokio::spawn(async move {
            let mut len_buf = [0u8; 4];
            theirs.read_exact(&mut len_buf).await.unwrap();
            let req_len = u32::from_be_bytes(len_buf) as usize;
            let mut req_bytes = vec![0u8; req_len];
            theirs.read_exact(&mut req_bytes).await.unwrap();
            let req: plist::Value = plist::from_bytes(&req_bytes).unwrap();
            assert_eq!(
                req.as_dictionary().and_then(|d| d.get("Command")).and_then(plist::Value::as_string),
                Some("Browse")
            );

            for frame in [chunk(vec![app_val("com.wire")], "Browsing"), status_only("Complete")] {
                let mut body = Vec::new();
                plist::Value::Dictionary(frame).to_writer_binary(&mut body).unwrap();
                theirs.write_all(&(body.len() as u32).to_be_bytes()).await.unwrap();
                theirs.write_all(&body).await.unwrap();
            }
            theirs.flush().await.unwrap();
        });
        let mut cmd = plist::Dictionary::new();
        cmd.insert("Command".into(), plist::Value::String("Browse".into()));
        cmd.insert("ClientOptions".into(), browse_apps_options(true));
        send_idevice_plist(&mut dev, &plist::Value::Dictionary(cmd)).await.unwrap();
        let raw = collect_browse_apps(&mut dev).await.unwrap();
        server.await.unwrap();
        let bids: Vec<_> = apps::parse_apps_list(raw).into_iter().map(|a| a.bundle_id).collect();
        assert_eq!(bids, vec!["com.wire"]);
    }

    #[tokio::test]
    async fn tunnel_is_closed_tracks_adapter_driver_exit() {
        let (tunnel, peer) = Tunnel::for_test_duplex();
        assert!(!tunnel.is_closed(), "live tunnel must report is_closed() == false");

        // Closing the peer ends the jktcp driver; awaiting a connect attempt guarantees the driver
        // has closed its command channel and exited before we inspect `is_closed()`.
        drop(peer);
        let first_err = tokio::time::timeout(Duration::from_secs(2), tunnel.connector().connect(1))
            .await
            .expect("connect must fail promptly once peer transport hits EOF")
            .unwrap_err();
        assert!(first_err.is_connection(), "expected connection error after peer EOF, got {first_err:?}");
        assert!(tunnel.is_closed(), "closed tunnel adapter must report is_closed() == true");

        // Any subsequent connect on the dead adapter reports `TunnelClosed` immediately.
        let second_err = tokio::time::timeout(Duration::from_secs(2), tunnel.connector().connect(1))
            .await
            .expect("connect on closed adapter must fail immediately")
            .unwrap_err();
        assert!(second_err.is_tunnel_closed(), "expected TunnelClosed on dead adapter, got {second_err:?}");

        tokio::time::timeout(Duration::from_secs(2), tunnel.close())
            .await
            .expect("closing an already-closed tunnel must finish promptly");
    }
}
