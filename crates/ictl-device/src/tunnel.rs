//! Active CoreDevice tunnel session, RSD services (DDI, screenshots, HID, pasteboard, displays), and DVT / AppService
//! process helpers.

use std::path::Path;
use std::time::Duration;

use idevice::{
    IdeviceError, RsdService,
    core_device::{AppServiceClient, ImageFormat, ScreenCaptureServiceClient},
    cryptexd::{Cryptex1Assets, install_ddi, installed_ddi},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};

use crate::{DeviceError, HidSession, QUERY, Result, ScreenSize, ax, display, kept, limit, pasteboard};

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
    pub(crate) adapter: AdapterHandle,
    pub(crate) handshake: RsdHandshake,
    pub(crate) hid: Option<HidSession>,
    /// remoteAXService（[`ax`]），用时才开
    pub(crate) ax: Option<ax::AxSession>,
    /// 本隧道上的 SpringBoard 进程号、应用元素及空树抑制缓存（[`ax::SpringBoardCache`]）
    pub(crate) ax_cache: ax::SpringBoardCache,
    /// 截屏服务的连接，留着复用（[`Tunnel::screenshot_png`]）；每次调用前 `take()` 保证取消安全
    pub(crate) screenshots: Option<kept::Held<ScreenCaptureServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// AppService 的复用连接（[`Tunnel::processes`]、[`Tunnel::launch_foreground`]、[`Tunnel::signal`]）；
    /// 每次调用前 `take()` 保证取消安全
    pub(crate) app_service: Option<kept::Held<AppServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// 剪贴板服务的读写复用连接（[`Tunnel::paste_text`]、[`Tunnel::restore_pasteboard`]）
    pub(crate) pasteboard: pasteboard::PasteboardPool,
    /// The `getdisplayinfo` connection, kept for reuse ([`Tunnel::target_display`]); `take()`n before each call
    pub(crate) display_info:
        Option<kept::Held<idevice::core_device::CoreDeviceServiceClient<Box<dyn idevice::ReadWrite>>>>,
    /// Which display screenshots and HID go to ([`display`])
    pub(crate) display: display::DisplayState,
    /// Configured `IPHONE_CONTROL_DISPLAY` selection for this tunnel
    pub(crate) display_wish: display::DisplayWish,
    /// Per-request reply timeout for `remoteAXService` sessions on this tunnel (`IPHONE_CONTROL_AX_TIMEOUT_MS`)
    pub(crate) ax_request_timeout: Duration,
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
    pub(crate) fn new(
        adapter: AdapterHandle,
        handshake: RsdHandshake,
        display_wish: display::DisplayWish,
        ax_request_timeout: Duration,
    ) -> Self {
        Self {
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
            display_wish,
            ax_request_timeout,
        }
    }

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
        let tunnel = Self::new(
            idevice::tcp::adapter::Adapter::new(Box::new(ours), ip(1), ip(2)).to_async_handle(),
            RsdHandshake {
                services: Default::default(),
                protocol_version: 0,
                properties: Default::default(),
                uuid: String::new(),
            },
            display::DisplayWish::Auto,
            ictl_ax::session::REQUEST_TIMEOUT,
        );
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

    /// 个性化并安装开发者镜像。`restore_dir` 见 [`crate::ddi::ensure_cache`]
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
    #[cfg(feature = "debug-cmds")]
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

    /// Launches `bundle_id` in the background on an already-connected DVT `RemoteServerClient` (ending any existing
    /// instance first via `KillExisting = true`).
    async fn launch_on_dvt(
        dvt: &mut idevice::dvt::remote_server::RemoteServerClient<Box<dyn idevice::ReadWrite>>,
        bundle_id: &str,
        env: &[(&str, &str)],
    ) -> Result<u64> {
        use idevice::dvt::{errors::DvtError, process_control::ProcessControlClient};
        let mut pc = ProcessControlClient::new(dvt).await?;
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
    }

    /// 在后台启动一个 App（DVT processcontrol，选项 `ActivateSuspended`），先结束已在运行的实例，返回进程号。
    ///
    /// 不带启动参数。前台启动（CoreDevice appservice，或 processcontrol 不带 `ActivateSuspended`）
    /// 锁屏时会被 SpringBoard 拒绝（`RequestDenied … Locked`），后台启动不会（iPhone16,2 / iOS 27.0.1 真机）。
    /// 用来启动 WDA 时，runner 自己合成测试配置，不需要主机持有 XCTest 会话（见 `docs/dev/archive/wda-dependency-research.md`）。
    /// `env` 是这个进程的环境变量（WDA 的 `USE_IP` 就靠它）
    pub async fn launch_in_background(&mut self, bundle_id: &str, env: &[(&str, &str)]) -> Result<u64> {
        use idevice::dvt::remote_server::RemoteServerClient;
        limit(ictl_l10n::text!("后台启动 App", "launch an app in the background"), Duration::from_secs(60), async {
            let mut dvt: RemoteServerClient<Box<dyn idevice::ReadWrite>> =
                RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            Self::launch_on_dvt(&mut dvt, bundle_id, env).await
        })
        .await
    }

    /// Like [`Self::launch_in_background`], reusing the same DVT `RemoteServerClient` connection to open a
    /// `DeviceInfoClient` channel and read the launched process's start timestamp (`startDate`), avoiding a second
    /// DVT RSD handshake. A failure or timeout while reading `running_processes` degrades to `(pid, None)` rather
    /// than masking a successful launch.
    pub async fn launch_in_background_with_start(
        &mut self,
        bundle_id: &str,
        env: &[(&str, &str)],
    ) -> Result<(u64, Option<String>)> {
        use idevice::dvt::{device_info::DeviceInfoClient, remote_server::RemoteServerClient};
        limit(ictl_l10n::text!("后台启动 App", "launch an app in the background"), Duration::from_secs(60), async {
            let mut dvt: RemoteServerClient<Box<dyn idevice::ReadWrite>> =
                RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let pid = Self::launch_on_dvt(&mut dvt, bundle_id, env).await?;
            let started = match tokio::time::timeout(Duration::from_secs(20), async {
                let mut info = DeviceInfoClient::new(&mut dvt).await?;
                info.running_processes().await
            })
            .await
            {
                Ok(Ok(procs)) => process_starts_of(&procs).remove(&pid),
                Ok(Err(e)) => {
                    tracing::debug!("reading launched process start time on reused DVT failed: {e}");
                    None
                }
                Err(_) => {
                    tracing::debug!("reading launched process start time on reused DVT timed out");
                    None
                }
            };
            Ok((pid, started))
        })
        .await
    }

    /// When each running process started, as the phone says (DVT deviceinfo `runningProcesses`, `startDate`): by
    /// pid, as a text that is the same for the same process and differs for another one with that pid later (after
    /// the phone restarted, say). A process whose start isn't given is left out
    pub async fn process_starts(&mut self) -> Result<std::collections::HashMap<u64, String>> {
        use idevice::dvt::{device_info::DeviceInfoClient, remote_server::RemoteServerClient};
        limit(ictl_l10n::text!("读进程启动时间", "read when processes started"), Duration::from_secs(20), async {
            let mut dvt: RemoteServerClient<Box<dyn idevice::ReadWrite>> =
                RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let mut info = DeviceInfoClient::new(&mut dvt).await?;
            let procs = info.running_processes().await?;
            Ok(process_starts_of(&procs))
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

/// Seconds between the Unix epoch (1970-01-01T00:00:00Z) and Apple's Core Foundation / `NSDate` reference date
/// (2001-01-01T00:00:00Z).
const APPLE_REFERENCE_EPOCH_SECS: u64 = 978_307_200;

/// Formats `d` as seconds since Apple's 2001 reference epoch (`"{secs:.6}"`), preserving byte-for-byte compatibility
/// with the `NS.time` timestamps persisted in existing `wda-adopt/<UDID>.json` and intent files across daemon upgrades
/// and platforms (Unix/Windows).
fn format_apple_start_date(d: plist::Date) -> String {
    let apple_epoch = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(APPLE_REFERENCE_EPOCH_SECS);
    let secs = match std::time::SystemTime::from(d).duration_since(apple_epoch) {
        Ok(dur) => dur.as_secs_f64(),
        Err(err) => -err.duration().as_secs_f64(),
    };
    format!("{secs:.6}")
}

/// Extracts `(pid, start_stamp)` pairs from [`idevice::dvt::device_info::RunningProcess`] entries for
/// [`Tunnel::process_starts`]; processes without a `start_date` are omitted.
fn process_starts_of(procs: &[idevice::dvt::device_info::RunningProcess]) -> std::collections::HashMap<u64, String> {
    procs.iter().filter_map(|p| p.start_date.map(|d| (u64::from(p.pid), format_apple_start_date(d)))).collect()
}

/// Prefix of `s` at most `max_bytes` long, stopping on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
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
    #[test]
    fn process_starts_are_read_in_every_form() {
        use idevice::dvt::device_info::RunningProcess;
        use std::time::{Duration, SystemTime};

        let apple_epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(APPLE_REFERENCE_EPOCH_SECS);
        let from_apple_secs = |secs: f64| -> plist::Date {
            let st = if secs >= 0.0 {
                apple_epoch + Duration::from_secs_f64(secs)
            } else {
                apple_epoch - Duration::from_secs_f64(-secs)
            };
            st.into()
        };
        let proc = |pid: u32, start_date: Option<plist::Date>| RunningProcess {
            pid,
            name: format!("p{pid}"),
            real_app_name: String::new(),
            is_application: false,
            start_page_count: 0,
            start_date,
        };
        let got = process_starts_of(&[
            // Real persisted `wda-adopt/<UDID>.json` timestamp format (`NS.time` seconds since 2001-01-01T00:00:00Z).
            proc(10, Some(from_apple_secs(819_718_391.669_949))),
            proc(11, Some(from_apple_secs(786_000_000.25))),
            proc(12, None),
            proc(13, Some(SystemTime::UNIX_EPOCH.into())),
            proc(14, Some(apple_epoch.into())),
            proc(15, Some(from_apple_secs(-10.5))),
        ]);
        assert_eq!(got.get(&10).map(String::as_str), Some("819718391.669949"));
        assert_eq!(got.get(&11).map(String::as_str), Some("786000000.250000"));
        assert_ne!(got.get(&10), got.get(&11));
        assert!(!got.contains_key(&12));
        assert_eq!(got.get(&13).map(String::as_str), Some("-978307200.000000"));
        assert_eq!(got.get(&14).map(String::as_str), Some("0.000000"));
        assert_eq!(got.get(&15).map(String::as_str), Some("-10.500000"));
        assert!(process_starts_of(&[]).is_empty());
    }

    #[test]
    fn the_launch_environment_is_a_dictionary_of_strings() {
        let env = environment(&[("USE_IP", "127.0.0.1")]);
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("USE_IP").and_then(plist::Value::as_string), Some("127.0.0.1"));
        assert!(environment(&[]).is_empty());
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
        assert!(first_err.is_tunnel_closed(), "expected TunnelClosed on peer EOF, got {first_err:?}");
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
