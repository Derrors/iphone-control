//! 巡检和后台任务：每 10 秒推进状态机、后台启动 WDA、重签（含证书出问题时自动重签）、Apple ID 会话检查。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ictl_device::{Device, DeviceError, Endpoint, Link, LogStream, Rotation, ScreenSize, Tunnel};
use ictl_wda::{WdaClient, WdaError, WdaRunner, http::DeviceTransport};

use crate::core::{Daemon, DeviceProfile, Inner, Route, close_hid, drop_tunnel};
use crate::detached::{self, StoppedWda};
use crate::machine::DeviceState;
use crate::notify::Event;

/// Three 10-second supervisor intervals. A missing background sample within this
/// window can leave a verified gesture running, but can never authorize a new one.
const DISPLAY_SAMPLE_GRACE: Duration = Duration::from_secs(30);
/// How long after an action an old screen size isn't measured again ([`Daemon::sample_display`]): someone tapping
/// or swiping may well go on, and the measurement would sit in WDA's queue before their next gesture
const ACTION_QUIET: Duration = Duration::from_secs(3);
/// 正常 2～10 秒就绪。手机重启后未授权 automation 时，testmanagerd 握手每次卡 30 秒、要重试一两次，
/// 60 秒常常等不到 runner 启动，也就认不出「需要输入密码」
const WDA_START_TIMEOUT: Duration = Duration::from_secs(120);
/// Waiting for the “Enable UI Automation” passcode: how long one launch waits for the prompt to come up. The prompt
/// stays about 45 s and only some launches show it, so short attempts close together keep it on the phone most of
/// the time (it was up for about 45 s in every 3 minutes, and the user had to catch it). A launch that shows it
/// waits for the passcode as long as the prompt stays
const PIN_ATTEMPT: Duration = Duration::from_secs(25);
/// HID 会话空闲这么久就关掉。它持有屏幕媒体流，开着时 iOS 当作屏幕被远程查看：不会自动锁屏，
/// 还会弹「viewed remotely」通知。重开约 0.5 秒
pub(crate) const HID_IDLE: Duration = Duration::from_secs(30);
/// 原生控制：无障碍会话空闲这么久就关掉。开着时手机为我们开着无障碍运行时，每次界面变化都推一棵树；重开约 1 秒
pub(crate) const AX_IDLE: Duration = Duration::from_secs(60);
/// 连续这么多轮列不出设备才当作离线
const LIST_ERRORS_OFFLINE: u32 = 3;
/// 开发者镜像连续挂载失败这么多次就清缓存重新下载
const DDI_FAILURES_INVALIDATE: u32 = 3;
/// 整个重签（登录会话、注册设备、签名、上传安装）的时限：苹果服务器或安装卡住时不能永远「正在重签」
const RESIGN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Apple ID 会话检查的时限
const SESSION_CHECK_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// 换了设备或重新接上后，这么久内就检查一次要不要重签（离线期间可能过期了，不能等满 RESIGN_CHECK_HOURS）
const RESIGN_CHECK_AFTER_CONNECT: Duration = Duration::from_secs(60);
/// 因为证书自动重签同一台设备的最短间隔：重签也治不好时（例如其实是没信任开发者）不反复签
pub(crate) const CERT_HEAL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// 接上已在运行的后台 WDA 时等 `/status` 的时限。它本该马上应答，等不到就当它坏了，下一次重新启动
const ADOPT_TIMEOUT: Duration = Duration::from_secs(15);

/// 这次的 WDA 是怎么来的（守护进程总在后台启动它、不持有 XCTest 会话，见 [`crate::detached`]）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detached {
    /// 之前后台启动的、还在运行，直接接上
    Adopted(u64),
    /// 这次后台启动的
    Launched(u64),
}

impl Detached {
    fn pid(self) -> u64 {
        match self {
            Self::Adopted(p) | Self::Launched(p) => p,
        }
    }
}

/// 后台启动 WDA 的结果
pub(crate) enum StartOutcome {
    Ready {
        runner: WdaRunner,
        client: Box<WdaClient<DeviceTransport>>,
        mounted: Option<String>,
        /// 后台 WDA 是接上的还是新启动的
        detached: Detached,
        tunnel: Option<Box<Tunnel>>,
        verified_executable: Option<String>,
    },
    NeedsUnlock,
    UnverifiedWifiRunner,
    /// 开发者镜像没准备好。`mount_failed`：是挂载这一步失败（才可能是缓存坏了）；
    /// 建隧道、查询、下载失败都是 false
    Ddi {
        error: String,
        mount_failed: bool,
    },
    Wda {
        error: WdaError,
        /// If a verified pre-marker binary was relaunched before attach failed, keep its new pid so retries can still identify it.
        verified: Option<(u64, String)>,
    },
    /// 后台启动：手机拒绝后台启动 WDA（多半是证书被吊销或还没信任开发者）。和 XCTest 会话启动时的
    /// `unexpected response` 一样处理：查证书，有问题就自动重签
    Refused(String),
}

/// `work`, then a supervision round right away ([`Daemon::wake`])
async fn then_wake<T>(wake: Arc<tokio::sync::Notify>, work: impl std::future::Future<Output = T>) -> T {
    let r = work.await;
    wake.notify_one();
    r
}

impl Daemon {
    // ------------------------------------------------------------------ 状态机

    /// 每 10 秒一次。有请求在用设备就跳过这一轮（巡检不排队，下一轮再来）。返回这一轮跑了没有（拿不到设备锁时
    /// 没跑：被唤醒的一轮就再来，见 `lib.rs` 的主循环）
    pub async fn tick(self: Arc<Self>) -> bool {
        let Ok(_lease) = crate::maintenance::shared() else {
            self.heartbeat.beat();
            return true;
        };
        let Ok(mut g) = self.inner.try_lock() else { return false };
        let g = &mut *g;
        self.maybe_block_identity(g).await;

        if g.tunnel.as_ref().is_some_and(Tunnel::hid_open)
            && g.screen_viewers == 0
            && g.hid_used.is_none_or(|t| t.elapsed() >= HID_IDLE)
        {
            close_hid(g).await;
            tracing::info!(
                "{}",
                ictl_l10n::log_tr!(
                    "HID 会话空闲，已关闭（停止屏幕媒体流）",
                    "HID session idle, closed it (screen media stream stopped)"
                )
            );
        }
        if g.ax_used.is_none_or(|t| t.elapsed() >= AX_IDLE)
            && let Some(t) = g.tunnel.as_mut().filter(|t| t.ax_open())
        {
            t.close_ax().await;
            tracing::info!("{}", ictl_l10n::log_tr!("无障碍会话空闲，已关闭", "Accessibility session idle, closed it"));
        }
        if g.missing.is_none() {
            self.restore_pasteboard(g, true).await;
            self.poll_start(g).await;
        }

        let devices = match ictl_device::list_endpoints().await {
            Ok(d) => {
                g.list_errors = 0;
                d
            }
            Err(e) => {
                // usbmuxd 抖一下就当离线会拆掉整个会话：连续几轮都失败才算
                g.list_errors += 1;
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "列设备失败（第 {} 次）：{e}",
                        "Listing devices failed (attempt {}): {e}",
                        g.list_errors
                    )
                );
                if g.list_errors < LIST_ERRORS_OFFLINE {
                    self.publish(g);
                    return true;
                }
                Vec::new()
            }
        };
        self.maybe_block_identity(g).await;
        self.note_connected(g, devices).await;
        match self.next_connection(g, Instant::now()) {
            crate::devices::Next::Waiting => {
                let m = g.missing.as_ref().expect("waiting for a missing phone");
                let sleeping = m.link == Link::Wifi;
                let enter = if sleeping {
                    !g.offline_wifi || g.state != DeviceState::Absent
                } else {
                    g.handoff.is_none() || g.state != DeviceState::Absent
                };
                if enter {
                    self.tasks.connection_changed(&m.udid);
                    g.connected_at = Instant::now();
                    g.handoff = (!sleeping).then_some(Link::Wifi);
                    g.offline_wifi = sleeping;
                    self.set_state(g, DeviceState::Absent);
                    g.dev.display = None;
                    self.publish(g);
                    if sleeping {
                        // Network advertisements can vanish briefly during sleep. Keep the paired
                        // tunnel and WDA session until the endpoint changes or the grace period ends.
                        close_hid(g).await;
                        self.mjpeg_route.send_modify(|_| {});
                        g.elements_cache = None;
                        g.swiped_tree = None;
                        g.dev.seen = Default::default();
                    } else {
                        self.forget_device(g).await;
                    }
                }
                self.publish(g);
                return true;
            }
            crate::devices::Next::Offline => self.offline(g).await,
            crate::devices::Next::Online(d) => {
                self.online(g, &d).await;
                self.adopt_legacy_passcode(g);
                self.clear_left_viewed(g).await;
            }
        }

        let now = Instant::now();
        let upkeep = wda_upkeep(g.device.is_some(), self.native(g), g.persisted.wda_bundle.is_some());
        // 不该做的这一轮不算数：换到用 WDA 的设备后下一轮就做，不用再等一个周期
        if now >= g.next_resign && upkeep.resign {
            g.next_resign = now + self.cfg.resign_check;
            let d = self.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = d.resign_now(false).await {
                    let mut g = d.inner.lock().await;
                    d.notify(&mut g, Event::ResignFailed(e.to_string()));
                }
            });
        }
        if now >= g.next_session_check && upkeep.session {
            g.next_session_check = now + self.cfg.session_check;
            tokio::task::spawn_local(self.clone().check_session());
        }
        self.web_housekeeping(g.device.as_ref());
        Self::log_housekeeping(g);
        self.publish(g);
        true
    }

    /// Returns the rotation actually observed in this sample and whether the published view changed.
    pub(crate) async fn sample_display(&self, g: &mut Inner, gesture_start: bool) -> (Option<Rotation>, bool) {
        let previous = g.dev.display.as_ref().map(|v| v.rotation);
        let device = g.device.clone();
        // an old size is measured again only while nobody acts: on an iPad mini 5 that takes WDA 0.95 s
        let refresh = !gesture_start && !self.acting_now(ACTION_QUIET);
        let wda = match self.route(g) {
            Route::Wda(w) => w,
            // 原生控制：方向问 SpringBoard（lockdown 服务），尺寸是读界面时记下的（竖放）
            Route::Native => {
                let rotation = self.native_rotation(g).await;
                let size = g.persisted.screen_for(device.as_ref().map(|d| d.udid.as_str()));
                let changed = self.record_display_sample(g, size, rotation, gesture_start).await;
                return (rotation, changed);
            }
            Route::Hid | Route::Unavailable => return (None, self.update_display(g, None).await),
        };
        let (size, rotation) = Box::pin(
            wda.display_sample(previous, refresh, async { device?.interface_rotation().await.ok().flatten() }),
        )
        .await;
        let changed = self.record_display_sample(g, size, rotation, gesture_start).await;
        (rotation, changed)
    }

    async fn record_display_sample(
        &self,
        g: &mut Inner,
        size: Option<ScreenSize>,
        rotation: Option<Rotation>,
        gesture_start: bool,
    ) -> bool {
        if let Some(r) = rotation {
            g.dev.last_rotation = Some((Instant::now(), r));
        }
        // Other clients use the last known size for HID even on WDA versions without /rotation.
        if let (Some(size), Some(device)) = (size, &g.device) {
            let udid = device.udid.clone();
            if g.persisted.record_screen(&udid, size) {
                g.persisted.save(&self.cfg.state_file());
            }
        }
        let sample = size.zip(rotation);
        if sample.is_none()
            && !gesture_start
            && g.dev.display_verified_at.is_some_and(|at| at.elapsed() < DISPLAY_SAMPLE_GRACE)
            && let Some(view) = &g.dev.display
            && size.is_none_or(|s| (s.width, s.height) == (view.width, view.height))
            && rotation.is_none_or(|r| r.degrees() == view.rotation)
        {
            return false;
        }
        self.update_display(g, sample).await
    }

    async fn update_display(&self, g: &mut Inner, sample: Option<(ScreenSize, Rotation)>) -> bool {
        g.dev.display_verified_at = sample.map(|_| Instant::now());
        if !crate::core::DisplayGeometry::update(&mut g.dev.display, sample) {
            return false;
        }
        if g.dev.touch_rotation.is_some() {
            close_hid(g).await;
        } else if let Some((size, _)) = sample
            && let Some(hid) = g.tunnel.as_mut().and_then(Tunnel::open_hid)
        {
            hid.screen = size;
        }
        true
    }

    pub(crate) async fn offline(&self, g: &mut Inner) {
        let now = Instant::now();
        g.handoff = None;
        let since = g.missing.as_ref().map_or(now, |m| m.since);
        // A sleeping wireless phone can disappear for minutes. Keep its logical selection.
        if !g.missing.as_ref().is_some_and(|m| m.link == Link::Wifi) {
            g.missing = None;
        }
        if let Some(d) = g.device.take() {
            d.disconnect_wifi();
            g.connected_at = now;
            g.offline_wifi = d.link() == Link::Wifi;
            self.tasks.connection_changed(&d.udid);
            self.log.log(ictl_l10n::log_tr!("手机离线", "Phone offline"));
            g.offline_target = Some(ictl_l10n::in_own_lang(|| crate::notify::Target::of(g.info.as_ref())));
            // 名字、型号、iOS 版本是这台的：留着的话状态、提示文字会把它当成还在控制的设备
            g.info = None;
            self.forget_device(g).await;
            g.offline_since = Some(since);
        }
        self.set_state(g, DeviceState::Absent);
        let since = *g.offline_since.get_or_insert(now);
        let alert = self.cfg.offline_alert;
        if !alert.is_zero() && now.duration_since(since) >= alert {
            let minutes = alert.as_secs() / 60;
            self.notify(
                g,
                if g.offline_wifi { Event::WifiOffline { minutes } } else { Event::DeviceOffline { minutes } },
            );
        }
    }

    pub(crate) async fn online(&self, g: &mut Inner, seen: &Endpoint) {
        g.info = g.infos.get(&seen.udid).and_then(|entry| entry.value.clone());
        // 只比 UDID 不够：断开几秒又接上（短于离线判定、落在两轮巡检之间）时 UDID 不变，
        // usbmuxd 却换了编号，旧句柄的每个连接都报 bad device，永远恢复不了
        let missing = g.missing.take();
        let returning = missing.is_some();
        let resume_native = missing.is_some_and(|m| m.was_ready && m.link == Link::Wifi)
            && seen.link == Link::Wifi
            && g.device.as_ref().is_some_and(|d| d.is_endpoint(seen))
            && g.tunnel.is_some();
        if returning {
            g.offline_wifi = false;
        }
        if !g.device.as_ref().is_some_and(|d| d.is_endpoint(seen)) || (returning && seen.link == Link::Usb) {
            g.connected_at = Instant::now();
            g.offline_wifi = false;
            let same_phone = g.device.as_ref().is_some_and(|d| d.udid == seen.udid);
            g.handoff = if same_phone && (returning || g.device.as_ref().is_some_and(|d| d.link() != seen.link)) {
                self.tasks.connection_changed(&seen.udid);
                let label = crate::devices::link_label(seen.link, &[]);
                self.log.log(&ictl_l10n::log_trf!("改经 {label} 控制", "Switched connection: {label}"));
                Some(seen.link)
            } else {
                None
            };
            self.set_state(g, DeviceState::Absent);
            g.dev.display = None;
            if same_phone {
                self.publish(g);
            }
            if let Some(old) = &g.device {
                old.disconnect_wifi();
            }
            match g.device.take() {
                Some(old) if old.udid == seen.udid => self.log.log(&ictl_l10n::log_trf!(
                    "手机重新接入（usbmuxd 编号 {} → {}），重建连接",
                    "Phone reconnected (usbmuxd id {} → {}), reconnecting",
                    old.device_id(),
                    seen.device_id
                )),
                Some(old) => self.log.log(&ictl_l10n::log_trf!(
                    "改为控制 {}（原来是 {}）",
                    "Now controlling {} (was {})",
                    seen.udid,
                    old.udid
                )),
                None => {}
            }
            // 同一台重新接入也清（App 列表重读很便宜，日志流经的旧连接已经断了）
            self.forget_device(g).await;
            let d = Device::from_endpoint(seen);
            let model =
                g.info.as_ref().map(|i| format!(" {} iOS {}", i.product_type, i.product_version)).unwrap_or_default();
            self.log.log(&ictl_l10n::log_trf!("手机在线{model}", "Phone online{model}"));
            g.device = Some(d);
            g.backoff.reset();
            g.next_resign = g.next_resign.min(Instant::now() + RESIGN_CHECK_AFTER_CONNECT);
            if let Some(since) = g.offline_since.take()
                && g.dedup.was_sent("offline")
            {
                g.dedup.clear("offline");
                self.notify(g, Event::DeviceOnline { minutes: since.elapsed().as_secs() / 60 });
            }
        }
        let device = g.device.clone().expect("刚设置过");

        match device.paired().await {
            Ok(true) => {
                if g.dev.device_profile == DeviceProfile::NotChecked {
                    self.refresh_device_profile(g).await;
                }
            }
            Ok(false) => {
                self.update_display(g, None).await;
                return self.set_state(g, DeviceState::NeedsTrust);
            }
            // usbmuxd 出错：这一轮不下结论
            Err(e) => {
                return tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!("查配对记录失败：{e}", "Checking the pairing record failed: {e}")
                );
            }
        }
        if g.state != DeviceState::Ready && !device.developer_mode_enabled().await.unwrap_or(true) {
            return self.set_state(g, DeviceState::DeveloperModeOff);
        }
        // iOS 27 起默认原生控制：不签名、不启动 WDA（docs/dev/ios27-native.md）
        if self.native(g) {
            if resume_native {
                if Box::pin(self.native_check(g, &device)).await.is_ok() {
                    self.set_state(g, DeviceState::Ready);
                    self.sample_display(g, false).await;
                    return;
                }
                drop_tunnel(g).await;
            }
            return Box::pin(self.native_online(g, device)).await;
        }
        let Some(bundle) = g.persisted.wda_bundle.clone() else {
            return self.set_state(g, DeviceState::NeedsSigning);
        };

        // WDA 健康：本进程的 runner 还活着，且 /status ready
        let runner_alive = g.runner.as_ref().is_some_and(|r| r.alive());
        let ready = match (&g.wda, runner_alive) {
            (Some(w), true) => w.ready().await.unwrap_or(false),
            _ => false,
        };
        // /status 不经 XCTest：WDA 半死时它照样 ready。经 XCTest 的请求（工具调用的、这里探测的）接连没有应答就当它卡死
        if ready && self.xctest_stalled(g).await {
            return self.restart_stalled_wda(g).await;
        }
        if ready && g.wda.as_ref().is_some_and(|w| w.unanswered() > 0) {
            // 刚有请求没应答、还没到判定卡死：先不采样屏幕（同样经 XCTest，每次还要白等 10 秒）
            return;
        }
        if ready {
            g.wda_misses.reset();
            self.sample_display(g, false).await;
            if g.state != DeviceState::Ready {
                if g.state == DeviceState::NeedsAutomationPin || g.dedup.was_sent("pin") {
                    g.dedup.clear("pin");
                    self.notify(g, Event::WdaRecovered);
                }
                self.set_state(g, DeviceState::Ready);
                g.backoff.reset();
            }
            return;
        }
        if !self.confirm_wda_loss(g, runner_alive).await {
            return;
        }
        if g.runner.is_some() {
            self.log.log(ictl_l10n::log_tr!("WDA 不可用", "WDA unavailable"));
            // 隧道和 HID 也一起丢：WDA 掉线常常是底层连接断了（例如 usbmuxd 重启），
            // 留着旧隧道，下次查镜像就报 socket io failed 并白白退避 60 秒
            self.drop_session(g).await;
        }
        g.wda_misses.reset();
        if g.starting.is_some() || !g.backoff.ready(Instant::now()) {
            return;
        }
        self.spawn_start(g, device, bundle);
    }

    /// [`Self::online`] for a phone driven natively: the developer disk image mounted in the background (as before
    /// WDA starts), then the accessibility service's handshake and a first read of the screen
    async fn native_online(&self, g: &mut Inner, device: Device) {
        if g.preparing.as_ref().is_some_and(|h| h.is_finished()) {
            let h = g.preparing.take().expect("刚检查过");
            let r = h.await.unwrap_or_else(|e| {
                Err((DeviceError::Idevice(ictl_l10n::trf!("准备任务异常：{e}", "Preparing task failed: {e}")), false))
            });
            match r {
                Ok((mounted, stopped)) => {
                    g.dev.ddi_failures = 0;
                    if let Some((udid, s)) = stopped {
                        self.detached_stopped(g, &udid, s);
                    }
                    if let Some(v) = mounted {
                        self.log.log(&ictl_l10n::log_trf!("开发者镜像已挂载 {v}", "Developer disk image mounted {v}"));
                        // a tunnel opened before the image was mounted doesn't list the accessibility service
                        drop_tunnel(g).await;
                    }
                    match Box::pin(self.native_check(g, &device)).await {
                        Ok(()) => {
                            self.log.log(ictl_l10n::log_tr!(
                                "原生控制就绪（无障碍服务、HID，不用 WDA）",
                                "Native control ready (accessibility service and HID, no WDA)"
                            ));
                            g.backoff.reset();
                            self.set_state(g, DeviceState::Ready);
                            self.sample_display(g, false).await;
                        }
                        Err(e) => {
                            self.log.log(&ictl_l10n::log_trf!("准备手机失败：{e}", "Preparing the phone failed: {e}"));
                            g.backoff.failed(Instant::now());
                            self.set_state(g, DeviceState::Preparing { last_error: Some(e) });
                        }
                    }
                }
                Err((DeviceError::PasswordProtected, _)) => {
                    g.backoff.retry_after(Instant::now(), crate::machine::UNLOCK_RETRY);
                    self.set_state(g, DeviceState::NeedsUnlock);
                }
                Err((e, mount_failed)) => {
                    self.ddi_failed(g, mount_failed);
                    g.backoff.failed(Instant::now());
                    let e = ictl_l10n::trf!("开发者镜像：{e}", "Developer disk image: {e}");
                    self.log.log(&ictl_l10n::log_trf!("准备手机失败：{e}", "Preparing the phone failed: {e}"));
                    self.set_state(g, DeviceState::Preparing { last_error: Some(e) });
                }
            }
            return;
        }
        if g.state == DeviceState::Ready {
            self.sample_display(g, false).await;
            return;
        }
        if g.preparing.is_some() || !g.backoff.ready(Instant::now()) {
            return;
        }
        // retrying: the last error stays up until this round's outcome
        if !matches!(g.state, DeviceState::Preparing { .. }) {
            self.set_state(g, DeviceState::Preparing { last_error: None });
        }
        let legacy = ictl_device::ddi::legacy(g.info.as_ref().map_or(0, |i| i.major_version()));
        let (cache, url, user_dir) =
            (self.cfg.ddi_cache_for(legacy), self.cfg.ddi_url.clone(), self.cfg.ddi_dir.clone());
        // a WDA launched in the background before (WDA control earlier): not wanted now, ended once the image is up
        // (AppService needs it)
        let known = g.persisted.detached_for(&device.udid);
        let Ok(lease) = crate::maintenance::shared() else { return };
        let wake = self.wake.clone();
        g.preparing = Some(tokio::task::spawn_local(then_wake(wake, async move {
            let _lease = lease;
            let mut t = device.open_tunnel().await.map_err(|e| (e, false))?;
            let r = ensure_ddi(&device, &mut t, legacy, &cache, &url, user_dir.as_deref()).await;
            let stopped = match (&r, known) {
                (Ok(_), Some(pid)) => Some((device.udid.clone(), detached::stop(&mut t, pid).await)),
                _ => None,
            };
            t.close().await;
            r.map(|m| (m, stopped))
        })));
    }

    /// What became of the WDA launched in the background earlier on `udid`, a phone driven natively: forgotten once
    /// it is gone; one that may still run stays recorded (tried again the next time the phone is prepared)
    fn detached_stopped(&self, g: &mut Inner, udid: &str, s: StoppedWda) {
        let pid = match s {
            StoppedWda::Ended(pid) => {
                self.log.log(&ictl_l10n::log_trf!(
                    "已结束之前后台启动的 WDA（进程 {pid}）：原生控制不用它",
                    "Stopped the WDA launched in the background earlier (pid {pid}): native control doesn't use it"
                ));
                pid
            }
            StoppedWda::NotRunning(pid) => pid,
            StoppedWda::Failed(pid, e) => {
                self.log.log(&ictl_l10n::log_trf!(
                    "结束之前后台启动的 WDA（进程 {pid}）失败：{e}",
                    "Stopping the WDA launched in the background earlier (pid {pid}) failed: {e}"
                ));
                return;
            }
        };
        if g.persisted.forget_detached(udid, Some(pid)) {
            g.persisted.save(&self.cfg.state_file());
        }
    }

    /// The accessibility service answers and the screen can be read (which records its size)
    async fn native_check(&self, g: &mut Inner, device: &Device) -> Result<(), String> {
        for attempt in 0..2 {
            let t = self.ensure_tunnel(g, device).await.map_err(|e| e.to_string())?;
            if t.ax_supported() {
                break;
            }
            // the tunnel lists the services as they were when it was opened
            drop_tunnel(g).await;
            if attempt == 1 {
                return Err(ictl_l10n::tr!(
                    "手机没有提供无障碍服务（remoteAXService）：开发者镜像可能没挂上",
                    "The phone offers no accessibility service (remoteAXService): the developer disk image may not be mounted"
                )
                .into());
            }
        }
        Box::pin(self.ax_read(g, crate::tools::AX_WAIT)).await.map(|_| ()).map_err(|e| e.to_string())
    }

    /// A mount that failed may be a broken cache: after a few in a row it is downloaded again (`ICTL_DDI_DIR` is the
    /// user's own and never deleted)
    fn ddi_failed(&self, g: &mut Inner, mount_failed: bool) {
        if mount_failed && self.cfg.ddi_dir.is_none() {
            g.dev.ddi_failures += 1;
            if g.dev.ddi_failures >= DDI_FAILURES_INVALIDATE {
                self.log.log(&ictl_l10n::log_trf!("开发者镜像连续 {} 次挂载失败，清掉缓存，下次重新下载", "Mounting the developer disk image failed {} times in a row, clearing the cache to download it again", g.dev.ddi_failures));
                // the cache of the image this phone takes (the classic personalized one on iOS 17–18)
                let legacy = ictl_device::ddi::legacy(g.info.as_ref().map_or(0, |i| i.major_version()));
                ictl_device::ddi::invalidate(&self.cfg.ddi_cache_for(legacy), ictl_device::ddi::files_for(legacy));
                g.dev.ddi_failures = 0;
            }
        }
    }

    /// 按客户端记录的连续无应答或长请求后的失败短探测判断是否需恢复。
    /// 尚未判定时再探测一次；正常回答或远端错误都表明仍有响应，会清零计数。
    async fn xctest_stalled(&self, g: &mut Inner) -> bool {
        let Some(w) = g.wda.as_ref() else { return false };
        if !w.stalled()
            && let Err(e) = w.xctest_responsive().await
            && e.no_answer()
        {
            tracing::debug!(
                "{}",
                ictl_l10n::log_trf!(
                    "WDA 经 XCTest 的探测没有应答：{e}",
                    "WDA did not answer a probe that goes through XCTest: {e}"
                )
            );
        }
        w.stalled()
    }

    /// WDA 卡死（[`WdaClient::stalled`]）：丢掉会话，重新启动。巡检和每个工具请求开头都会检查：
    /// 工具调用接连不断时巡检抢不到设备，不能只靠它
    pub(crate) async fn restart_stalled_wda(&self, g: &mut Inner) {
        let Some(reason) = g.wda.as_ref().and_then(|w| w.stall_reason()) else { return };
        let why = reason.describe();
        // 请求入口也会走这里，未必刚检查过 /status，不宣称它此刻正常。
        self.log.log(&ictl_l10n::log_trf!(
            "WDA 卡死判定：{why}，重新启动 WDA",
            "WDA is considered stuck: {why}; restarting WDA"
        ));
        // 后台启动的那个不能再接上：忘掉它，重新后台启动时会先结束它
        self.forget_detached_here(g);
        self.update_display(g, None).await;
        self.drop_session(g).await;
        let (Some(device), Some(bundle)) = (g.device.clone(), g.persisted.wda_bundle.clone()) else { return };
        if g.starting.is_none() && g.backoff.ready(Instant::now()) {
            self.spawn_start(g, device, bundle);
        }
    }

    /// Forgets the background WDA recorded for the device in use (it didn't answer): the next background launch
    /// replaces it
    fn forget_detached_here(&self, g: &mut Inner) {
        if let Some(udid) = g.device.as_ref().map(|d| d.udid.clone())
            && g.persisted.forget_detached(&udid, None)
        {
            g.persisted.save(&self.cfg.state_file());
        }
    }

    /// The phone in use was left "viewed remotely" by an earlier daemon that ended with a HID session open
    /// ([`crate::hidmark`]): once it is ready, a session opened and closed clears that. A session open now clears it
    /// when it closes; after [`crate::hidmark::TRIES`] failed tries it is left alone
    async fn clear_left_viewed(&self, g: &mut Inner) {
        let Some(udid) = g.device.as_ref().map(|d| d.udid.clone()) else { return };
        let Some(&tries) = g.hid_orphans.get(&udid) else { return };
        if g.state != DeviceState::Ready
            || !crate::core::hid_supported(g.info.as_ref())
            || g.tunnel.as_ref().is_some_and(Tunnel::hid_open)
        {
            return;
        }
        match Box::pin(self.hid(g)).await {
            Ok(_) => {
                // removes the marker and the entry (`close_hid`)
                close_hid(g).await;
                self.log.log(ictl_l10n::log_tr!(
                    "上次守护进程退出时没有停掉屏幕媒体流（卡死或被结束）：已清掉手机上残留的「正在被查看」",
                    "The last daemon ended without stopping the screen media stream (stuck or killed): cleared the phone's leftover \"viewed remotely\""
                ));
            }
            Err(e) => {
                tracing::warn!("clearing the leftover HID state of {udid} failed: {e}");
                if tries + 1 >= crate::hidmark::TRIES {
                    g.hid_orphans.remove(&udid);
                    crate::hidmark::clear(&self.cfg.hid_marker_dir(), &udid);
                } else {
                    g.hid_orphans.insert(udid, tries + 1);
                }
            }
        }
    }

    /// Keep an active view and finger through the same transient status misses as the runner.
    pub(crate) async fn confirm_wda_loss(&self, g: &mut Inner, runner_alive: bool) -> bool {
        if runner_alive && !g.wda_misses.hit() {
            return false;
        }
        self.update_display(g, None).await;
        true
    }

    /// 在后台启动 WDA：挂开发者镜像（单独开一条隧道，用完关掉）→ 启动 runner 等就绪。
    /// 最长约 2 分钟（等「Enable UI Automation」密码时），期间不持锁：工具调用照常走 HID 后备路线
    fn spawn_start(&self, g: &mut Inner, device: Device, bundle: String) {
        // 正在等密码、等解锁时保持这个状态，免得每次重试都在两个状态间来回切、刷日志
        let waiting_pin = g.state == DeviceState::NeedsAutomationPin;
        if !matches!(g.state, DeviceState::NeedsAutomationPin | DeviceState::NeedsUnlock) {
            self.set_state(g, DeviceState::WdaStarting { last_error: None });
        }
        let start_timeout = if waiting_pin { PIN_ATTEMPT } else { WDA_START_TIMEOUT };
        // while waiting for the passcode it is launched again every half minute: once in the event log is enough
        if !waiting_pin {
            self.log.log(ictl_l10n::log_tr!(
                "启动 WDA（后台启动，不持有 XCTest 会话）",
                "Starting WDA (launched in the background, no XCTest session)"
            ));
        }
        let known = g.persisted.detached_binding(&device.udid);
        let verified = g.persisted.verified_wda_for(&device.udid);
        let legacy = ictl_device::ddi::legacy(g.info.as_ref().map_or(0, |i| i.major_version()));
        let (cache, url, user_dir) =
            (self.cfg.ddi_cache_for(legacy), self.cfg.ddi_url.clone(), self.cfg.ddi_dir.clone());
        let Ok(lease) = crate::maintenance::shared() else { return };
        let wake = self.wake.clone();
        g.starting = Some(tokio::task::spawn_local(then_wake(wake, async move {
            let _lease = lease;
            // 手机重启后开发者镜像可能掉了；已挂载时只是一次查询。错误带上「是不是挂载这一步」。
            // 镜像好了再在同一条隧道上处理后台 WDA（见 prepare_detached）
            let ddi = async {
                let mut tunnel = device.open_tunnel().await.map_err(|e| (e, false))?;
                let mounted = ensure_ddi(&device, &mut tunnel, legacy, &cache, &url, user_dir.as_deref()).await?;
                if mounted.is_some() {
                    // The pre-mount RSD handshake has no dtservicehub.
                    tunnel.close().await;
                    tunnel = device.open_tunnel().await.map_err(|e| (e, false))?;
                }
                let transport = DeviceTransport::for_device(&device, &tunnel).map_err(|e| (e, false))?;
                Ok((mounted, tunnel, transport))
            }
            .await;
            let (mounted, mut tunnel, transport) = match ddi {
                Ok(v) => v,
                Err((DeviceError::PasswordProtected, _)) => return StartOutcome::NeedsUnlock,
                Err((e, mount_failed)) => return StartOutcome::Ddi { error: e.to_string(), mount_failed },
            };
            let mut verified_executable = None;
            if device.link() == Link::Wifi {
                match device.installed_build(&bundle).await {
                    Ok(Some(build)) if build == ictl_sign::ipa::WIFI_WDA_BUILD => {}
                    Ok(_) => {
                        if let Some((pid, path)) = verified {
                            match tunnel.processes().await {
                                Ok(processes) if processes.contains(&(pid, path.clone())) => {
                                    verified_executable = Some(path)
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tunnel.close().await;
                                    return StartOutcome::Wda {
                                        error: WdaError::StartFailed(e.to_string()),
                                        verified: None,
                                    };
                                }
                            }
                        }
                        if verified_executable.is_none() {
                            tunnel.close().await;
                            return StartOutcome::UnverifiedWifiRunner;
                        }
                    }
                    Err(e) => {
                        tunnel.close().await;
                        return StartOutcome::Wda { error: WdaError::StartFailed(e.to_string()), verified: None };
                    }
                }
            }
            let log = open_log(&device).await;
            let prepared = match prepare_detached(&mut tunnel, known, transport.bind_address(), &bundle).await {
                Ok(p) => p,
                Err(e @ DeviceError::LaunchRefused(_)) => {
                    tunnel.close().await;
                    return StartOutcome::Refused(ictl_l10n::trf!(
                        "后台启动 WDA 失败：{e}（第一次在这台设备上装 WDA 的：到 设置 → 通用 → VPN 与设备管理 里信任你的 Apple ID 开发者；已经信任过的，多半是签名证书被吊销了：运行 iphone-control sign 重签这台）",
                        "Launching WDA in the background failed: {e} (first WDA install on this device: trust your Apple ID developer under Settings → General → VPN & Device Management; already trusted: the signing certificate was most likely revoked, run iphone-control sign to re-sign this device)"
                    ));
                }
                Err(e) => {
                    tunnel.close().await;
                    return StartOutcome::Wda {
                        error: WdaError::StartFailed(ictl_l10n::trf!(
                            "后台启动 WDA 失败：{e}",
                            "Launching WDA in the background failed: {e}"
                        )),
                        verified: None,
                    };
                }
            };
            let (timeout, log) = match prepared {
                Detached::Adopted(_) => (ADOPT_TIMEOUT, None),
                Detached::Launched(_) => (start_timeout, log),
            };
            match WdaRunner::attach(transport, timeout, log).await {
                Ok((runner, client, status)) => {
                    let tunnel = if device.link() == Link::Wifi {
                        Some(Box::new(tunnel))
                    } else {
                        if crate::wda_pkg::official_usb_build(&status)
                            && let Ok(processes) = tunnel.processes().await
                            && detached::is_wda(&processes, prepared.pid())
                        {
                            verified_executable =
                                processes.into_iter().find(|(pid, _)| *pid == prepared.pid()).map(|(_, path)| path);
                        }
                        tunnel.close().await;
                        None
                    };
                    StartOutcome::Ready {
                        runner,
                        client: Box::new(client),
                        mounted,
                        detached: prepared,
                        tunnel,
                        verified_executable,
                    }
                }
                Err(e) => {
                    let verified = if let Some(path) = verified_executable {
                        let pid = prepared.pid();
                        tunnel
                            .processes()
                            .await
                            .ok()
                            .is_some_and(|procs| procs.contains(&(pid, path.clone())))
                            .then_some((pid, path))
                    } else {
                        None
                    };
                    tunnel.close().await;
                    // still waiting for the passcode; this launch just didn't bring the prompt up: try again soon
                    let error = match e {
                        WdaError::NotReadyInTime(_) if waiting_pin => WdaError::NeedsAutomationPin,
                        other => other,
                    };
                    StartOutcome::Wda { error, verified }
                }
            }
        })));
    }

    /// 后台启动做完了就收结果
    async fn poll_start(self: &Arc<Self>, g: &mut Inner) {
        if !g.starting.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let h = g.starting.take().expect("刚检查过");
        let outcome = h.await.unwrap_or_else(|e| StartOutcome::Wda {
            error: WdaError::StartFailed(ictl_l10n::trf!("启动任务异常：{e}", "Start task failed: {e}")),
            verified: None,
        });
        // 后台启动被拒绝和 XCTest 会话启动被拒绝（unexpected response）走同一条路：记失败，查证书
        match outcome {
            StartOutcome::Ready { runner, mut client, mounted, detached, tunnel, verified_executable } => {
                if let Some(v) = mounted {
                    self.log.log(&ictl_l10n::log_trf!("开发者镜像已挂载 {v}", "Developer disk image mounted {v}"));
                }
                match detached {
                    Detached::Adopted(pid) => self.log.log(&ictl_l10n::log_trf!(
                        "接上手机上已在运行的后台 WDA（进程 {pid}），没有重新启动",
                        "Attached to the background WDA already running on the phone (pid {pid}) without restarting it"
                    )),
                    Detached::Launched(pid) => self.log.log(&ictl_l10n::log_trf!(
                        "已在后台启动 WDA（进程 {pid}，不持有 XCTest 会话）",
                        "Launched WDA in the background (pid {pid}, no XCTest session)"
                    )),
                }
                // this device's record only: the other devices' background WDAs keep running and are attached to
                // again when switched back to
                if let Some(tunnel) = tunnel {
                    drop_tunnel(g).await;
                    g.tunnel = Some(*tunnel);
                }
                if let Some(device) = &g.device {
                    let transport = client.transport();
                    let key = &device.udid;
                    let record = verified_executable.map(|p| (detached.pid(), p));
                    let changed = g.persisted.set_verified_wda(key, record);
                    if g.persisted.record_detached(key, detached.pid(), transport.bind_address()) || changed {
                        g.persisted.save(&self.cfg.state_file());
                    }
                    self.mjpeg_route.send_replace(Some((device.udid.clone(), transport.clone())));
                }
                g.dev.ddi_failures = 0;
                g.runner = Some(runner);
                // the live viewer's picture at 60 fps, so it follows the pointer (see `WdaClient::fast_stream`)
                client.fast_stream();
                g.wda = Some(*client);
                // 状态在下面 online() 的健康检查里变成 Ready
            }
            StartOutcome::UnverifiedWifiRunner => {
                self.log.log(ictl_l10n::log_tr!(
                    "无法确认此 WDA 的画面端口支持安全绑定。请先经 USB 启动官方 WDA，或运行 iphone-control sign 安装内置版本",
                    "Cannot verify that this WDA confines its picture port. Start the official runner once over USB, or run iphone-control sign with the bundled WDA"
                ));
                g.backoff.failed(Instant::now());
                self.set_state(g, DeviceState::NeedsSigning);
            }
            StartOutcome::NeedsUnlock => {
                // 不退避的话，紧接着的 online() 会立刻重新启动，状态被改回「正在启动」，用户看不到要解锁
                g.backoff.retry_after(Instant::now(), crate::machine::UNLOCK_RETRY);
                self.set_state(g, DeviceState::NeedsUnlock);
            }
            StartOutcome::Ddi { error: e, mount_failed } => {
                // 只有挂载失败才可能是缓存坏了；ICTL_DDI_DIR 是用户自己的文件，从不删
                self.ddi_failed(g, mount_failed);
                g.backoff.failed(Instant::now());
                self.set_state(
                    g,
                    DeviceState::WdaStarting {
                        last_error: Some(ictl_l10n::trf!("开发者镜像：{e}", "Developer disk image: {e}")),
                    },
                );
            }
            StartOutcome::Wda { error: WdaError::NeedsAutomationPin, verified } => {
                if let (Some(record), Some(udid)) = (verified, g.device.as_ref().map(|d| d.udid.clone()))
                    && g.persisted.set_verified_wda(&udid, Some(record))
                {
                    g.persisted.save(&self.cfg.state_file());
                }
                g.backoff.waiting_for_pin(Instant::now());
                self.set_state(g, DeviceState::NeedsAutomationPin);
                self.notify(g, Event::NeedsAutomationPin);
            }
            failed @ (StartOutcome::Wda { .. } | StartOutcome::Refused(_)) => {
                // 后台启动被拒绝和 XCTest 会话启动被拒绝（unexpected response）走同一条路：记失败，查证书
                let (e, refused_in_background, verified) = match failed {
                    StartOutcome::Refused(m) => (WdaError::StartFailed(m), true, None),
                    StartOutcome::Wda { error, verified } => (error, false, verified),
                    _ => unreachable!("上面只匹配了这两种"),
                };
                if let (Some(record), Some(udid)) = (verified, g.device.as_ref().map(|d| d.udid.clone()))
                    && g.persisted.set_verified_wda(&udid, Some(record))
                {
                    g.persisted.save(&self.cfg.state_file());
                }
                g.backoff.failed(Instant::now());
                // 接上的后台 WDA 没应答：忘掉它，下一次重新后台启动（会先结束它）
                self.forget_detached_here(g);
                // StartFailed 自己就以「WDA 启动失败：」开头，日志和状态里再加一遍就重复了
                let e = match e {
                    WdaError::StartFailed(m) | WdaError::NotReadyInTime(m) => m,
                    e => e.to_string(),
                };
                self.log.log(&ictl_l10n::log_trf!("WDA 启动失败：{e}", "WDA failed to start: {e}"));
                let refused = refused_in_background || ictl_wda::runner::launch_refused(&e);
                self.set_state(g, DeviceState::WdaStarting { last_error: Some(e) });
                if refused {
                    self.maybe_heal_certificate(g);
                }
            }
        }
    }

    /// 设备拒绝启动 WDA（只报 unexpected response）时，看是不是证书的问题，是就自动重签这台（见 `ictl_sign` 的模块说明）：
    /// 设备上的 WDA 不是本机的证书签的（别的机器、旧的数据目录签的，签它的证书多半被吊销了），或本机的证书已不在团队里
    /// （别处新建证书时把它吊销了）。都不是就多半是还没信任开发者，留给用户（状态里有提示）。
    /// 同一台 [`CERT_HEAL_EVERY`] 内只自动重签一次
    fn maybe_heal_certificate(self: &Arc<Self>, g: &mut Inner) {
        let Some(udid) = g.device.as_ref().map(|d| d.udid.clone()) else { return };
        if g.resigning || g.persisted.wda_bundle.is_none() {
            return;
        }
        if g.cert_heals.get(&udid).is_some_and(|t| t.elapsed() < CERT_HEAL_EVERY) {
            return;
        }
        g.cert_heals.insert(udid.clone(), Instant::now());
        tokio::task::spawn_local(self.clone().heal_certificate(udid, g.dev.foreign_wda));
    }

    async fn heal_certificate(self: Arc<Self>, udid: String, foreign: Option<bool>) {
        let Ok(_lease) = crate::maintenance::shared() else { return };
        if self.account().selected_email().await.is_err() {
            return;
        }
        let why = if foreign == Some(true) {
            ictl_l10n::tr!(
                "这台设备上的 WDA 不是本机的签名证书签的（别的机器或旧的数据目录签的，签它的证书多半已被吊销）",
                "the WDA on this device wasn't signed with this machine's certificate (another machine or an old data directory signed it, and that certificate was most likely revoked)"
            )
        } else {
            match self.check_own_certificate().await {
                Some(false) => ictl_l10n::tr!(
                    "本机的签名证书已不在 Apple ID 的团队里（别处新建证书时把它吊销了）",
                    "this machine's signing certificate is no longer in the Apple ID's team (it was revoked when a certificate was created elsewhere)"
                ),
                // 证书没问题（或查不了）：多半是还没信任开发者
                _ => return,
            }
        };
        {
            let mut g = self.inner.lock().await;
            // 查证书期间切到了别的设备，或用户已经在重签了
            if g.device.as_ref().map(|d| d.udid.as_str()) != Some(udid.as_str()) || g.resigning {
                return;
            }
            self.log.log(&ictl_l10n::log_trf!(
                "WDA 起不来：{why}，自动重签这台设备",
                "WDA won't start: {why}; re-signing this device automatically"
            ));
            self.set_state(
                &mut g,
                DeviceState::WdaStarting {
                    last_error: Some(ictl_l10n::trf!(
                        "{why}。正在自动重签这台设备，约 1–2 分钟，保持设备解锁",
                        "{why}. Re-signing this device automatically, about 1–2 minutes; keep it unlocked"
                    )),
                },
            );
            self.publish(&g);
        }
        if let Err(e) = self.resign_now(true).await {
            let mut g = self.inner.lock().await;
            self.notify(&mut g, Event::ResignFailed(e.to_string()));
        }
    }

    /// 联网查本机的签名证书还在不在团队里，记进 `own_cert`（doctor 显示）。登录不了、查不了返回 None
    async fn check_own_certificate(&self) -> Option<bool> {
        let account = self.account();
        // plume_core 的 future 不是 Send，放到阻塞线程里 block_on（同重签）；也不持锁
        let r = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async move {
                tokio::time::timeout(SESSION_CHECK_TIMEOUT, async {
                    account.session().await?.own_certificate_listed().await
                })
                .await
            })
        })
        .await;
        match r {
            Ok(Ok(Ok(Some(listed)))) => {
                self.inner.lock().await.own_cert = Some((Instant::now(), listed));
                Some(listed)
            }
            Ok(Ok(Err(e))) => {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "查本机的签名证书失败：{e}",
                        "Checking this machine's signing certificate failed: {e}"
                    )
                );
                None
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------ 重签与会话

    async fn check_session(self: Arc<Self>) {
        let Ok(_lease) = crate::maintenance::shared() else { return };
        let account = self.account();
        // plume_core 的 future 不是 Send，放到阻塞线程里 block_on（同重签）；也不持锁
        // 会话好的话顺便查本机的签名证书还在不在团队里（同一次登录）
        let r: Result<Option<bool>, Option<String>> = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async move {
                let check = async {
                    let s = account.session().await?;
                    Ok::<_, ictl_sign::SignError>(match s.own_certificate_listed().await {
                        Ok(listed) => listed,
                        // 会话是好的，只是这一步没查成：不算会话失效，记一笔
                        Err(e) => {
                            tracing::warn!(
                                "{}",
                                ictl_l10n::log_trf!(
                                    "查本机的签名证书失败：{e}",
                                    "Checking this machine's signing certificate failed: {e}"
                                )
                            );
                            None
                        }
                    })
                };
                match tokio::time::timeout(SESSION_CHECK_TIMEOUT, check).await {
                    Ok(Ok(listed)) => Ok(listed),
                    Ok(Err(ictl_sign::SignError::NotLoggedIn)) => Err(None),
                    Ok(Err(e)) => Err(Some(e.to_string())),
                    Err(_) => Err(Some(ictl_l10n::trf!(
                        "{} 分钟内没有完成",
                        "not finished within {} minutes",
                        SESSION_CHECK_TIMEOUT.as_secs() / 60
                    ))),
                }
            })
        })
        .await
        .unwrap_or_else(|e| Err(Some(ictl_l10n::trf!("会话检查任务异常：{e}", "Session check task failed: {e}"))));
        let mut g = self.inner.lock().await;
        match r {
            Ok(listed) => {
                g.dedup.clear("session");
                if let Some(l) = listed {
                    g.own_cert = Some((Instant::now(), l));
                    if !l {
                        self.log.log(ictl_l10n::log_tr!(
                            "本机的签名证书已不在 Apple ID 的团队里（别处新建证书时把它吊销了）：用它签的 WDA 起不来，会自动重签",
                            "This machine's signing certificate is no longer in the Apple ID's team (revoked when a certificate was created elsewhere): WDA signed with it won't start and gets re-signed automatically"
                        ));
                    }
                }
            }
            Err(None) => {}
            Err(Some(e)) => {
                self.log
                    .log(&ictl_l10n::trf!("Apple ID 会话检查失败：{e}", "Checking the Apple ID session failed: {e}"));
                self.notify(&mut g, Event::SessionExpired(e));
            }
        }
    }

    /// 检查描述文件并按需重签（`force` 立即重签）。分三段：持锁取参数 → 不持锁签名、安装（几十秒）→ 持锁写结果
    pub(crate) async fn resign_now(self: &Arc<Self>, force: bool) -> crate::error::Result<String> {
        let _lease = crate::maintenance::shared()?;
        let (device, name) = {
            let mut g = self.inner.lock().await;
            let g = &mut *g;
            if g.missing.is_some() || g.device.as_ref().is_some_and(Device::identity_failed) {
                return Err(ictl_l10n::tr!("设备连接尚未就绪", "The device connection is not ready").into());
            }
            // 看这台手机上装的那份，不看最近一次签名：给别的手机签过之后，这台装的还是更早签的、更早到期
            if !force && g.persisted.wda_bundle.is_some() {
                self.refresh_device_profile(g).await;
                if g.dev.device_profile == DeviceProfile::Missing {
                    // 自动重签不替没装过的手机注册设备（占 Apple ID 的设备名额），交给用户决定
                    return Ok(
                        ictl_l10n::tr!("这台手机上没有装当前 Apple ID 签的 WDA,不自动重签;要装就运行 iphone-control setup", "No WDA signed by the current Apple ID on this phone, not re-signing automatically; run iphone-control setup to install it").into()
                    );
                }
                if let Some(left) = g.dev.device_profile.left(&g.persisted)
                    && left > self.cfg.resign_min
                {
                    return Ok(ictl_l10n::trf!(
                        "描述文件还剩 {} 小时,无需重签",
                        "{} hours left on the provisioning profile, no need to re-sign",
                        left.as_secs() / 3600
                    ));
                }
            }
            if g.resigning {
                return Ok(ictl_l10n::tr!(
                    "正在重签,稍后用 iphone-control status 查看结果",
                    "Re-signing, check the result later with iphone-control status"
                )
                .into());
            }
            let device = g.device.clone().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
            let name = g
                .info
                .as_ref()
                .map(|i| i.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "iphone-control".into());
            g.resigning = true;
            self.log.log(ictl_l10n::log_tr!("开始重签", "Re-signing started"));
            (device, name)
        };
        let resign_timeout = if device.link() == Link::Wifi { Duration::from_secs(30 * 60) } else { RESIGN_TIMEOUT };
        let signed_udid = device.udid.clone();
        let account = self.account();
        let (wda_dir, unsigned, signed_path) =
            (self.cfg.wda_dir(), self.cfg.wda_unsigned.clone(), self.cfg.wda_signed());
        let use_cache = self.cfg.wda_unsigned_is_cache();
        if use_cache && !unsigned.is_file() {
            self.log.log(&ictl_l10n::log_trf!(
                "还没有未签名的 WDA 包，先下载 {}",
                "No unsigned WDA package yet, downloading {} first",
                crate::wda_pkg::WDA_VERSION
            ));
        }
        let resign_device = device.clone();
        // plume_core 的签名 future 不是 Send（持有 &mut dyn FnMut 和非 Send 的私钥），放到阻塞线程里 block_on
        let r: Result<ictl_sign::Signed, String> = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout(resign_timeout, async move {
                    if use_cache {
                        crate::wda_pkg::ensure(&unsigned).await?;
                    }
                    let session = account.session().await.map_err(|e| e.to_string())?;
                    session.ensure_device(&device.udid, &name).await.map_err(|e| e.to_string())?;
                    std::fs::create_dir_all(&wda_dir).map_err(|e| e.to_string())?;
                    let tmp = wda_dir.join("WDA-signing.ipa");
                    let signed = session.sign_ipa(&unsigned, &tmp, &device.udid).await.map_err(|e| e.to_string())?;
                    device.install(&tmp).await.map_err(|e| {
                        ictl_l10n::trf!(
                            "安装到手机失败(手机锁屏?)：{e}",
                            "Installing on the phone failed (phone locked?): {e}"
                        )
                    })?;
                    std::fs::rename(&tmp, &signed_path).map_err(|e| e.to_string())?;
                    Ok(signed)
                }))
                .unwrap_or_else(|_| {
                    Err(ictl_l10n::trf!(
                        "{} 分钟内没有完成(苹果服务器或安装卡住)",
                        "not finished within {} minutes (Apple's servers or the install got stuck)",
                        resign_timeout.as_secs() / 60
                    ))
                })
        })
        .await
        .unwrap_or_else(|e| Err(ictl_l10n::trf!("签名任务异常退出：{e}", "The signing task exited abnormally: {e}")));

        let mut g = self.inner.lock().await;
        let g = &mut *g;
        g.resigning = false;
        if resign_device.link() == Link::Wifi && resign_device.identity_failed() {
            self.block_wifi(g, &resign_device.udid).await;
        }
        let r = match r {
            Ok(s) => {
                if s.new_certificate {
                    self.log.log(if s.revoked_certificate {
                        ictl_l10n::log_tr!(
                            "签名新建了证书，团队里的证书满了，吊销了一张旧的：用它签的 WDA 在所有设备上都起不来了",
                            "Signing created a new certificate and revoked an old one (the team was full): WDA signed with it won't start on any device"
                        )
                    } else {
                        ictl_l10n::log_tr!(
                            "签名新建了证书（本机没有私钥，或原来的证书已不在团队里）",
                            "Signing created a new certificate (no local key, or the previous one is no longer in the team)"
                        )
                    });
                    self.notify(g, Event::CertificateChanged { revoked: s.revoked_certificate });
                }
                // 刚用它签成功，本机的证书肯定在团队里
                g.own_cert = Some((Instant::now(), true));
                let exp = s.profile.expires.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                g.persisted.team_id = Some(s.team_id);
                g.persisted.wda_bundle = Some(s.bundle_id);
                g.persisted.profile_expires = Some(exp);
                g.persisted.clear_verified_wda(&signed_udid);
                g.persisted.record_resign(now_secs(), None);
                g.persisted.save(&self.cfg.state_file());
                // 新包装上后旧的 runner 会失效，下一轮巡检重新拉起。签名期间切到了别的设备就不动它的会话
                if g.device.as_ref().is_some_and(|d| d.udid == signed_udid) {
                    // 装新包时旧的后台 WDA 已被结束：忘掉它（进程号可能被别的进程用上），巡检马上重新拉起
                    self.forget_detached_here(g);
                    self.drop_session(g).await;
                    self.refresh_device_profile(g).await;
                    g.backoff.reset();
                    self.wake.notify_one();
                }
                g.dedup.clear("resign");
                let expires = crate::eventlog::format_local(exp);
                // 事件日志按守护进程的语言，返回给调用方的按请求的语言
                self.log.log(&ictl_l10n::log_trf!(
                    "重签完成,新描述文件到期 {expires}",
                    "Re-signing done, the new provisioning profile expires {expires}"
                ));
                Ok(ictl_l10n::trf!(
                    "重签完成,新描述文件到期 {expires}",
                    "Re-signing done, the new provisioning profile expires {expires}"
                ))
            }
            Err(e) => {
                g.persisted.record_resign(now_secs(), Some(e.clone()));
                g.persisted.save(&self.cfg.state_file());
                self.log.log(&ictl_l10n::log_trf!("重签失败：{e}", "Re-signing failed: {e}"));
                Err(e.into())
            }
        };
        self.publish(g);
        r
    }
}

/// 定时的 WDA 维护（自动重签、Apple ID 会话检查）这一轮该不该做
#[derive(Debug, PartialEq, Eq)]
struct Upkeep {
    resign: bool,
    session: bool,
}

/// 只为用 WDA 的设备做：在用的设备走原生控制时都不做（iOS 27 原生不要 Apple ID，见 docs/dev/ios27-native.md）。
/// 没装过 WDA（`has_bundle` 为 false）也不做。会话检查在没连手机时照做，提早发现会话失效
fn wda_upkeep(device: bool, native: bool, has_bundle: bool) -> Upkeep {
    let wda = has_bundle && !(device && native);
    Upkeep { resign: wda && device, session: wda }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// 手机重启后开发者镜像可能掉了：没挂就挂上（返回挂上的版本），已挂载时只是一次查询。
/// 错误带上「是不是挂载这一步」（才可能是缓存坏了）。`legacy`: iOS 17–18 (see [`ictl_device::ddi::legacy`]), `cache` is that
/// image's cache; cryptexd isn't asked on that path
async fn ensure_ddi(
    device: &Device,
    t: &mut Tunnel,
    legacy: bool,
    cache: &std::path::Path,
    url: &str,
    user_dir: Option<&std::path::Path>,
) -> Result<Option<String>, (DeviceError, bool)> {
    if legacy {
        if device.legacy_ddi_mounted().await.map_err(|e| (e, false))? {
            return Ok(None);
        }
    } else if t.ddi_mounted().await.map_err(|e| (e, false))?.is_some() {
        return Ok(None);
    }
    let files = ictl_device::ddi::files_for(legacy);
    let dir = match user_dir {
        Some(d) => ictl_device::ddi::require_complete(d, files),
        None if legacy => ictl_device::ddi::ensure_cache(cache, &ictl_device::ddi::personalized_url(url), files).await,
        None => ictl_device::ddi::ensure_cache(cache, url, files).await,
    }
    .map_err(|e| (e, false))?;
    if legacy {
        device.mount_legacy_ddi(&dir).await.map_err(|e| (e, true))?;
        return Ok(Some("personalized".to_owned()));
    }
    Ok(Some(t.mount_ddi(&dir).await.map_err(|e| (e, true))?))
}

/// 在挂镜像的隧道上准备 WDA：`known`（这台设备上记下的后台 WDA）那个进程还是 WDA 就直接接上；否则在后台启动一个
/// （会先结束已在运行的 WDA，包括旧版本用 XCTest 会话启动的）
async fn prepare_detached(
    tunnel: &mut Tunnel,
    known: Option<(u64, IpAddr)>,
    address: IpAddr,
    bundle: &str,
) -> Result<Detached, DeviceError> {
    if let Some((pid, _)) = known.filter(|(_, bound)| *bound == address)
        && detached::is_wda(&tunnel.processes().await?, pid)
    {
        return Ok(Detached::Adopted(pid));
    }
    let address = address.to_string();
    Ok(Detached::Launched(tunnel.launch_in_background(bundle, &ictl_wda::runner::launch_env(&address)).await?))
}

/// 打开手机系统日志流；打不开只记一笔（后台启动照样进行，只是认不出密码框）
async fn open_log(device: &Device) -> Option<LogStream> {
    match device.log_stream().await {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "打不开手机系统日志，认不出「Enable UI Automation」密码框：{e}",
                    "Couldn't open the phone's log, so the “Enable UI Automation” passcode prompt can't be detected: {e}"
                )
            );
            None
        }
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use crate::core::tests::test_daemon;

    const SIZE: ScreenSize = ScreenSize { width: 393., height: 852. };

    #[tokio::test]
    async fn passive_display_sample_absence_only_holds_the_last_verified_view_temporarily() {
        let (d, dir) = test_daemon("display-grace");
        let mut g = d.inner.lock().await;
        d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false).await;
        let id = g.dev.display.as_ref().unwrap().id.clone();
        g.dev.touch_rotation = Some(Rotation::Portrait);

        // A timeout/unknown sample during a drag should not tear down the video or finger.
        assert!(!d.record_display_sample(&mut g, Some(SIZE), None, false).await);
        assert_eq!(g.dev.display.as_ref().unwrap().id, id);
        assert_eq!(g.dev.touch_rotation, Some(Rotation::Portrait));
        assert!(!d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false).await);

        // A fresh rotation alone does not extend the validity of an old complete sample.
        g.dev.display_verified_at = Some(Instant::now() - DISPLAY_SAMPLE_GRACE);
        assert!(d.record_display_sample(&mut g, None, Some(Rotation::Portrait), false).await);
        assert!(g.dev.display.is_none());
        assert!(g.dev.touch_rotation.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn changed_or_strict_display_sample_invalidates_immediately() {
        let (d, dir) = test_daemon("display-incomplete");
        let mut g = d.inner.lock().await;
        let resized = ScreenSize { width: 360., height: 780. };
        for (size, rotation, start) in
            [(None, Some(Rotation::TopToLeft), false), (Some(resized), None, false), (Some(SIZE), None, true)]
        {
            d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false).await;
            g.dev.touch_rotation = Some(Rotation::Portrait);
            assert!(d.record_display_sample(&mut g, size, rotation, start).await);
            assert!(g.dev.display.is_none());
            assert!(g.dev.touch_rotation.is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod upkeep_tests {
    use super::*;

    #[test]
    fn wda_upkeep_is_only_for_devices_that_use_wda() {
        // a WDA device with WDA installed: both
        assert_eq!(wda_upkeep(true, false, true), Upkeep { resign: true, session: true });
        // the device in use is driven natively: neither, even with a WDA bundle left from another device
        assert_eq!(wda_upkeep(true, true, true), Upkeep { resign: false, session: false });
        // no phone: nothing to re-sign for, the Apple ID session is still checked
        assert_eq!(wda_upkeep(false, false, true), Upkeep { resign: false, session: true });
        // never installed WDA (native only): no Apple ID upkeep at all
        assert_eq!(wda_upkeep(true, false, false), Upkeep { resign: false, session: false });
        assert_eq!(wda_upkeep(false, false, false), Upkeep { resign: false, session: false });
    }
}
