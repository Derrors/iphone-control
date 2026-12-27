//! Device handle, transport/pairing wrapper, lockdown queries, app management, and tunnel opening.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use idevice::{
    IdeviceError, IdeviceService,
    amfi::AmfiClient,
    core_device_proxy::CoreDeviceProxy,
    installation_proxy::InstallationProxyClient,
    lockdown::LockdownClient,
    misagent::MisagentClient,
    mobile_image_mounter::ImageMounter,
    provider::{IdeviceProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    springboardservices::InterfaceOrientation,
    usbmuxd::{Connection, UsbmuxdAddr},
};

use crate::{
    AppInfo, DeviceError, DeviceInfo, Endpoint, LABEL, Link, QUERY, Result, Rotation, Tunnel, UsbDevice, apps,
    discovery, display, endpoint, kept, limit, list_devices, usbmuxd_addr,
};

/// [`Device::redial_soon`]: how long idevice then refuses to dial a Wi-Fi phone that dropped a connection before TLS
const WIFI_REDIAL: Duration = Duration::from_millis(500);

/// SpringBoard 报的界面方向。它的 `LandscapeLeft`（Home 键在左）是顶边转到了右边
pub(crate) fn rotation_from_interface(orientation: InterfaceOrientation) -> Option<Rotation> {
    match orientation {
        InterfaceOrientation::Portrait => Some(Rotation::Portrait),
        InterfaceOrientation::PortraitUpsideDown => Some(Rotation::UpsideDown),
        InterfaceOrientation::LandscapeRight => Some(Rotation::TopToLeft),
        InterfaceOrientation::LandscapeLeft => Some(Rotation::TopToRight),
        InterfaceOrientation::Unknown => None,
    }
}

/// How a [`Device`] reaches its phone: usbmuxd's route (USB through usbmuxd, Wi-Fi straight to the advertised
/// address over paired, pinned TLS), with the pairing record from usbmuxd, or the one [`discovery`] keeps for a
/// phone it found itself (Linux's usbmuxd exits once the last phone is unplugged, and has no network devices)
#[derive(Clone)]
pub(crate) struct Transport {
    pub(crate) mux: UsbmuxdProvider,
    pub(crate) pairing: Option<idevice::pairing_file::PairingFile>,
    /// Warm lockdown session (reused by read-only queries and [`LockdownClient::start_service_stream`]) and
    /// SpringBoardServices connection ([`kept`]); shared by clones
    pub(crate) kept: Arc<std::sync::Mutex<kept::Kept>>,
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
    pub(crate) provider: Arc<Transport>,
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

    /// iOS 17–26: mounts the classic personalized image from `dir` ([`crate::ddi::PERSONALIZED_FILES`], checked by the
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
            Ok(Tunnel::new(adapter, handshake, self.display_wish.clone(), self.ax_request_timeout))
        })
        .await
    }

    /// 已安装的 App。`include_system` 为 false 只列用户 App，为 true 只列系统 App（含 `SBAppTags: ["hidden"]`
    /// 系统服务供进程反查，展示层再过滤）。走 `InstallationProxyClient::browse` + `ReturnAttributes` 仅拉取必需字段，
    /// 比全量 `Lookup` 快 3–4 倍。
    pub async fn list_apps(&self, include_system: bool) -> Result<Vec<AppInfo>> {
        limit(ictl_l10n::text!("列出 App", "list apps"), Duration::from_secs(30), async {
            let mut proxy = self.connect_service::<InstallationProxyClient>().await?;
            let raw = proxy.browse(Some(browse_apps_options(include_system))).await?;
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
pub(crate) async fn read_info_kept(udid: &str, lockdown: &mut LockdownClient) -> Option<DeviceInfo> {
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
pub(crate) async fn read_device_info(udid: &str, lockdown: &mut LockdownClient) -> Result<(DeviceInfo, bool)> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn springboard_interface_orientation_preserves_all_four_directions() {
        use InterfaceOrientation::*;
        assert_eq!(rotation_from_interface(Portrait), Some(Rotation::Portrait));
        assert_eq!(rotation_from_interface(PortraitUpsideDown), Some(Rotation::UpsideDown));
        assert_eq!(rotation_from_interface(LandscapeRight), Some(Rotation::TopToLeft));
        assert_eq!(rotation_from_interface(LandscapeLeft), Some(Rotation::TopToRight));
        assert_eq!(rotation_from_interface(Unknown), None);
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

    /// B2-7 / PR-3C: `InstallationProxyClient::browse` (with `browse_apps_options`) handles chunked `CurrentList` +
    /// `Status=Complete` (with or without a final `CurrentList`), empty `Complete`-only responses, mid-stream `Error`
    /// (failing instead of returning partial results), `PasswordProtected` / `DeviceLocked` -> `DeviceError::PasswordProtected`,
    /// and non-`Complete` frames missing `CurrentList` over real `idevice::Idevice` framing.
    #[tokio::test]
    async fn browse_apps_collects_chunks_and_fails_on_error_or_unexpected_frame() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn run_browse(include_system: bool, frames: Vec<plist::Dictionary>) -> Result<Vec<plist::Value>> {
            let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
            let mut proxy = InstallationProxyClient::new(idevice::Idevice::new(Box::new(ours), "test-browse"));
            let want_ty = if include_system { "System" } else { "User" };
            let server = tokio::spawn(async move {
                let mut len_buf = [0u8; 4];
                theirs.read_exact(&mut len_buf).await.unwrap();
                let req_len = u32::from_be_bytes(len_buf) as usize;
                let mut req_bytes = vec![0u8; req_len];
                theirs.read_exact(&mut req_bytes).await.unwrap();
                let req: plist::Value = plist::from_bytes(&req_bytes).unwrap();
                let d = req.as_dictionary().unwrap();
                assert_eq!(d.get("Command").and_then(plist::Value::as_string), Some("Browse"));
                assert_eq!(
                    d.get("ClientOptions")
                        .and_then(plist::Value::as_dictionary)
                        .and_then(|o| o.get("ApplicationType"))
                        .and_then(plist::Value::as_string),
                    Some(want_ty)
                );

                for frame in frames {
                    let mut body = Vec::new();
                    plist::Value::Dictionary(frame).to_writer_binary(&mut body).unwrap();
                    theirs.write_all(&(body.len() as u32).to_be_bytes()).await.unwrap();
                    theirs.write_all(&body).await.unwrap();
                }
                theirs.flush().await.unwrap();
            });
            let res = proxy.browse(Some(browse_apps_options(include_system))).await.map_err(DeviceError::from);
            server.await.unwrap();
            res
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
        let got = run_browse(
            false,
            vec![
                chunk(vec![app_val("com.a"), app_val("com.b")], "Browsing"),
                chunk(vec![app_val("com.c")], "Browsing"),
                status_only("Complete"),
            ],
        )
        .await
        .unwrap();
        let bids: Vec<_> = apps::parse_apps_list(got).into_iter().map(|a| a.bundle_id).collect();
        assert_eq!(bids, vec!["com.a", "com.b", "com.c"]);

        // 2. Final `Status=Complete` frame also carrying a `CurrentList` appends it before completing.
        let got = run_browse(true, vec![chunk(vec![app_val("com.only")], "Complete")]).await.unwrap();
        let bids: Vec<_> = apps::parse_apps_list(got).into_iter().map(|a| a.bundle_id).collect();
        assert_eq!(bids, vec!["com.only"]);

        // 3. Empty list: single `{"Status": "Complete"}` frame returns Ok(empty).
        assert!(run_browse(false, vec![status_only("Complete")]).await.unwrap().is_empty());

        // 4. Mid-stream Error frame MUST return Err carrying Error + ErrorDescription, NEVER truncated Ok(partial).
        let mut err_frame = plist::Dictionary::new();
        err_frame.insert("Error".into(), plist::Value::String("APIInternalError".into()));
        err_frame.insert("ErrorDescription".into(), plist::Value::String("browse aborted mid-stream".into()));
        let err = run_browse(false, vec![chunk(vec![app_val("com.partial")], "Browsing"), err_frame])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("APIInternalError") && err.contains("browse aborted mid-stream"), "{err}");

        // 4b. Device-locked / PasswordProtected Error maps to DeviceError::PasswordProtected.
        for code in ["PasswordProtected", "DeviceLocked"] {
            let mut locked = plist::Dictionary::new();
            locked.insert("Error".into(), plist::Value::String(code.into()));
            assert!(
                matches!(run_browse(false, vec![locked]).await, Err(DeviceError::PasswordProtected)),
                "{code} must map to DeviceError::PasswordProtected"
            );
        }

        // 5. Unexpected frame (neither CurrentList nor Complete nor Error) fails instead of silently truncating.
        let err = run_browse(false, vec![chunk(vec![app_val("com.wire")], "Browsing"), status_only("Browsing")])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("CurrentList") || err.contains("unexpected"), "{err}");
    }
}
