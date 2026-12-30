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

pub mod afc;
pub mod apps;
pub mod ax;
pub mod ddi;
mod device;
pub mod discovery;
pub mod display;
mod endpoint;
mod error;
pub mod hid;
mod host_usb;
mod kept;
mod logs;
mod media;
mod pasteboard;
mod tunnel;
mod watch;

/// 连接标签，出现在设备日志里
pub const LABEL: &str = "iphone-control";

pub use apps::AppInfo;
pub use device::Device;
pub use endpoint::{Endpoint, Link, list_devices, list_endpoints, list_endpoints_with, usbmuxd_running};
pub use error::{AxStuckKind, DeviceError, Result};
pub use hid::{Button, HidSession};
pub use host_usb::{SYSFS_USB, UsbDevice, host_ios_usb_present, ios_usb_count, usbmuxd_addr};
pub use ictl_types::{DeviceInfo, ScreenSize};
pub use ictl_ui::Rotation;
#[cfg(any(test, feature = "test-hooks"))]
pub use idevice::tcp::handle::AdapterClosedError;
pub use idevice::usbmuxd::UsbmuxdAddr;
pub use logs::{LogEntry, LogLevel, LogStream};
pub use media::{
    FULL_BITRATE, LOW_BANDWIDTH_BITRATE, MediaMode, ScreenFeed, ScreenFrame, effective_media_mode, hevc_codec,
    hevc_has_parameter_sets,
};
pub use tunnel::{ClipboardRestore, PendingRestore, Tunnel, TunnelConnector};
pub use watch::{MuxEvent, watch_endpoints, watch_endpoints_at};

pub(crate) use device::rotation_from_interface;
#[cfg(all(test, unix))]
pub(crate) use device::{info_wifi_on, read_device_info, read_info_kept};
pub(crate) use error::{QUERY, is_tunnel_closed_io, limit};
