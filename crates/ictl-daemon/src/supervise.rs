//! 巡检和后台任务：每 10 秒推进状态机、后台启动 WDA、重签（含证书出问题时自动重签）、Apple ID 会话检查。

pub(crate) mod native;
pub(crate) mod resign;
mod session;
mod wda;

use std::sync::Arc;
use std::time::{Duration, Instant};

use ictl_device::{Device, DeviceError, Endpoint, Link, Rotation, Tunnel};

use crate::claim::Round;
use crate::config::IosBackend;
use crate::core::{Daemon, DeviceProfile, Inner, RotationSource, Route, close_hid, close_tunnel_only};
use crate::machine::DeviceState;
use crate::notify::Event;

pub(crate) use wda::StartOutcome;

/// How long after an action an old screen size isn't measured again ([`Daemon::sample_display`]): someone tapping
/// or swiping may well go on, and the measurement would sit in WDA's queue before their next gesture
const ACTION_QUIET: Duration = Duration::from_secs(3);

/// HID 会话默认空闲这么久就关掉（可通过 `IPHONE_CONTROL_HID_IDLE_SECS` 调整）。它持有屏幕媒体流，开着时 iOS
/// 当作屏幕被远程查看：不会自动锁屏，还会弹「viewed remotely」通知。30 秒会和 AI 看图思考间隔（40–80 秒）撞车，
/// 几乎每步重开（约 0.5–1 秒）；默认 120 秒可覆盖常见思考间隔，操作结束后也能很快恢复自动锁屏
pub(crate) const HID_IDLE: Duration = Duration::from_secs(120);
/// 原生控制：无障碍会话空闲这么久就关掉（至少不短于 `hid_idle`）。开着时手机为我们开着无障碍运行时，重开约 1 秒
pub(crate) const AX_IDLE: Duration = Duration::from_secs(180);
/// Cached raw PNGs from settle are swept on the 10 s supervisor tick once older than this (reuse itself is strictly
/// bounded by each request's `max_age_ms`, e.g. 1500 ms for `then=screenshot`)
const SCREENSHOT_CACHE_TTL: Duration = Duration::from_secs(5);

pub(crate) fn ax_idle_for(hid_idle: Duration) -> Duration {
    AX_IDLE.max(hid_idle)
}
/// 连续这么多轮列不出设备才当作离线
const LIST_ERRORS_OFFLINE: u32 = 3;
/// 开发者镜像连续挂载失败这么多次就清缓存重新下载
const DDI_FAILURES_INVALIDATE: u32 = 3;

/// 换了设备或重新接上后，这么久内就检查一次要不要重签（离线期间可能过期了，不能等满 RESIGN_CHECK_HOURS）
const RESIGN_CHECK_AFTER_CONNECT: Duration = Duration::from_secs(60);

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
        let _lease = match self.cfg.maintenance_shared() {
            Ok(lease) => lease,
            // An updater holds the exclusive maintenance lock (or a pending journal exists): wait quietly and keep
            // the watchdog happy until maintenance completes.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.heartbeat.beat();
                return true;
            }
            // Persistent host-directory / permission / I/O error: surface it (rate-limited) and do NOT feed the
            // watchdog so a broken daemon cannot silently stop supervising forever. Return `true` so a woken loop
            // waits for the normal 10 s tick rather than retrying every 200 ms.
            Err(e) => {
                if self.maintenance_err_due() {
                    let msg = ictl_l10n::log_trf!(
                        "获取维护共享锁失败（非升级占用）：{e}",
                        "Failed to acquire shared maintenance lock (not held by an update): {e}"
                    );
                    tracing::error!("{msg}");
                    self.log.log(&msg);
                }
                return true;
            }
        };
        // Acquire in the same `select_latch -> inner` order as `select_from` and `task_stream` so a
        // held selection latch skips the round immediately without polling usbmuxd or touching `inner`.
        // Do not beat the watchdog here: a legitimate switch/task-open finishes well within STUCK_AFTER (600 s),
        // whereas a wedged latch must not silence the watchdog forever.
        let Some(mut guard) = self.try_lock_select_inner() else { return false };
        let g = &mut *guard;
        self.maybe_block_identity(g).await;

        // the lockdown connections kept for the lock and orientation queries, when not used for a while
        if let Some(d) = g.conn.device() {
            d.close_idle_queries();
        }
        if let Some(t) = &mut g.session.tunnel {
            t.close_idle();
        }
        if g.cache.screenshot.as_ref().is_some_and(|s| s.at.elapsed() >= SCREENSHOT_CACHE_TTL) {
            g.cache.screenshot = None;
        }
        if g.session.tunnel.as_ref().is_some_and(Tunnel::hid_open)
            && g.session.screen_viewers == 0
            && g.session.hid.used.is_none_or(|t| t.elapsed() >= self.cfg.hid_idle)
            && close_hid(g).await
        {
            tracing::info!(
                "{}",
                ictl_l10n::log_tr!(
                    "HID 会话空闲，已关闭（停止屏幕媒体流）",
                    "HID session idle, closed it (screen media stream stopped)"
                )
            );
        }
        let ax_idle = ax_idle_for(self.cfg.hid_idle);
        if g.session.ax_used.is_none_or(|t| t.elapsed() >= ax_idle)
            && let Some(t) = g.session.tunnel.as_mut().filter(|t| t.ax_open())
        {
            t.close_ax().await;
            tracing::info!("{}", ictl_l10n::log_tr!("无障碍会话空闲，已关闭", "Accessibility session idle, closed it"));
        }
        if g.conn.missing.is_none() {
            self.restore_pasteboard(g, true).await;
            self.poll_start(g).await;
        }

        self.sync_discovery(g);
        let devices = match self.list_endpoints().await {
            Ok(d) => {
                g.conn.list_errors = 0;
                d
            }
            Err(e) => {
                // usbmuxd 抖一下就当离线会拆掉整个会话：连续几轮都失败才算
                g.conn.list_errors += 1;
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "列设备失败（第 {} 次）：{e}",
                        "Listing devices failed (attempt {}): {e}",
                        g.conn.list_errors
                    )
                );
                if g.conn.list_errors < LIST_ERRORS_OFFLINE {
                    self.publish(g);
                    return true;
                }
                Vec::new()
            }
        };
        self.maybe_block_identity(g).await;
        self.note_connected(g, devices).await;
        self.tick_connected_locked(guard).await
    }

    #[cfg(test)]
    async fn tick_connected(self: &Arc<Self>) -> bool {
        let Some(guard) = self.try_lock_select_inner() else {
            return false;
        };
        self.tick_connected_locked(guard).await
    }

    /// TaskOpen reads the published device under the same latch. Keep selection and publication atomic with it.
    async fn tick_connected_locked<'a>(
        self: &'a Arc<Self>,
        mut guard: crate::core::locks::SelectInnerGuard<'a>,
    ) -> bool {
        let g = &mut *guard;
        if self.gate.check_open().is_ok() {
            match self.round_target(g).await {
                Round::Waiting => {
                    let m = g.conn.missing.as_ref().expect("waiting for a missing phone");
                    let sleeping = m.link == Link::Wifi;
                    let enter = if sleeping {
                        !g.conn.offline_wifi || g.conn.state != DeviceState::Absent
                    } else {
                        g.conn.handoff.is_none() || g.conn.state != DeviceState::Absent
                    };
                    if enter {
                        let udid = m.udid.clone();
                        let _ = self.connection_changed(g, &udid);
                        g.conn.handoff = (!sleeping).then_some(Link::Wifi);
                        g.conn.offline_wifi = sleeping;
                        self.set_state(g, DeviceState::Absent);
                        g.dev.display = None;
                        g.dev.display_verified_at = None;
                        self.publish(g);
                        if sleeping {
                            // Network advertisements can vanish briefly during sleep. Keep the paired
                            // tunnel and WDA session until the endpoint changes or the grace period ends.
                            close_hid(g).await;
                            self.mjpeg_route.send_modify(|_| {});
                            g.cache.reset();
                            g.bump_screen_gen();
                        } else {
                            self.forget_device(g).await;
                        }
                    }
                    self.publish(g);
                    return true;
                }
                Round::Offline => {
                    self.offline(g).await;
                    self.offline_lease(g);
                }
                Round::Held => {}
                Round::Device(d) => {
                    // Keep the verified wireless connection alive until admitted work has finished.
                    let paused = if g.conn.device().is_some_and(|old| old.link() == Link::Wifi && !old.is_endpoint(&d))
                    {
                        let Some((drained, pause)) = self.drain_for_handoff(guard, &d).await else { return true };
                        guard = drained;
                        Some(pause)
                    } else {
                        g.conn.handoff_backoff = None;
                        None
                    };
                    let g = &mut *guard;
                    self.online(g, &d, paused, true).await;
                    self.maybe_block_identity(g).await;
                    self.describe_lease(g);
                    self.adopt_legacy_passcode(g);
                    self.clear_left_viewed(g).await;
                }
            }
        }

        let g = &mut *guard;
        let now = Instant::now();
        // 不该做的这一轮不算数：换到用 WDA 的设备后下一轮就做，不用再等一个周期
        if now >= g.upkeep.next_resign && self.can_auto_resign(g) {
            g.upkeep.next_resign =
                now.checked_add(self.cfg.resign_check).unwrap_or_else(|| now + Duration::from_secs(365 * 86400));
            let d = self.clone();
            // Outer wrapper is aborted on shutdown; once `resign_now` enters its `spawn_blocking` thread,
            // that thread stays intentionally detached with `(maintenance, pass, resign_guard)`.
            self.bg.spawn_local_abort(async move {
                if let Err(e) = d.resign_now(false, None, None).await {
                    let mut g = d.inner.lock().await;
                    d.notify(&mut g, Event::ResignFailed(e.to_string()));
                }
            });
        }
        self.web_housekeeping(g.conn.device());
        Self::log_housekeeping(g);
        self.publish(g);
        true
    }

    /// Returns the rotation actually observed in this sample and whether the published view changed.
    pub(crate) async fn sample_display(&self, g: &mut Inner, gesture_start: bool) -> (Option<Rotation>, bool) {
        let (_, rotation, changed) = self.sample_display_with(g, gesture_start, !gesture_start, false).await;
        (rotation, changed)
    }

    /// Measures display geometry and updates `g.dev.display`.
    /// - `gesture_start`: strict mode for starting a viewer touch gesture — bypasses `DISPLAY_SAMPLE_GRACE` and
    ///   disables stale `/wda/screen` re-measurement.
    /// - `allow_size_refresh`: whether WDA may run a stale `/wda/screen` refresh (0.95 s on iPad mini 5) when idle.
    ///   Foreground WDA screenshots pass `gesture_start = false, allow_size_refresh = false` so they keep passive
    ///   30 s `DISPLAY_SAMPLE_GRACE` protection while never paying a foreground 950 ms `/wda/screen` refresh.
    /// - `yield_to_foreground`: for background supervisor / rotation polls — cancels ONLY the WDA HTTP probe if a
    ///   foreground action queues up (`self.waiting > 0`), returning `(None, None, false)` without calling
    ///   `record_display_sample` (preserving `g.dev.display`) and without incrementing `unanswered`.
    ///
    /// Returns `(portrait_size, rotation, display_changed)`.
    pub(crate) async fn sample_display_with(
        &self,
        g: &mut Inner,
        gesture_start: bool,
        allow_size_refresh: bool,
        yield_to_foreground: bool,
    ) -> (Option<ictl_device::ScreenSize>, Option<Rotation>, bool) {
        let previous = g.dev.display.as_ref().map(|v| v.rotation);
        let device = g.conn.device().cloned();
        // an old size is measured again only while nobody acts: on an iPad mini 5 that takes WDA 0.95 s
        let refresh = allow_size_refresh && !gesture_start && !self.acting_now(ACTION_QUIET);
        let wda = match self.route(g) {
            Route::Wda { client: w, .. } => w,
            // 原生控制：方向问 SpringBoard（lockdown 服务），尺寸是读界面时记下的（竖放）
            Route::Native => {
                let rotation = self.native_rotation(g).await;
                let udid = g.conn.device().map(|d| d.udid.as_str());
                let size = g.persisted.screen_for(udid);
                let changed =
                    self.record_display_sample(g, size, rotation, gesture_start, RotationSource::SpringBoard).await;
                return (size, rotation, changed);
            }
            Route::Hid | Route::Unavailable => return (None, None, self.update_display(g, None).await),
        };
        type DisplaySample = (Option<ictl_device::ScreenSize>, Option<Rotation>);
        let sample_fut: std::pin::Pin<Box<dyn std::future::Future<Output = DisplaySample> + '_>> = Box::pin(
            wda.display_sample(previous, refresh, async { device?.interface_rotation().await.ok().flatten() }),
        );
        let (size, rotation) = if yield_to_foreground {
            let Some(sampled) = self.run_unless_waiting(sample_fut).await else {
                return (None, None, false);
            };
            sampled
        } else {
            sample_fut.await
        };
        let changed = self.record_display_sample(g, size, rotation, gesture_start, RotationSource::Wda).await;
        (size, rotation, changed)
    }

    pub(crate) async fn offline(&self, g: &mut Inner) {
        let now = Instant::now();
        g.conn.handoff = None;
        g.conn.handoff_backoff = None;
        let since = g.conn.missing.as_ref().map_or(now, |m| m.since);
        // A sleeping wireless phone can disappear for minutes. Keep its logical selection only
        // while its wireless route is still allowed.
        let keep_missing = g.conn.missing.as_ref().is_some_and(|m| {
            m.link == Link::Wifi && g.persisted.wifi_enabled(&m.udid) && !g.persisted.wifi_is_blocked(&m.udid)
        });
        if !keep_missing {
            g.conn.missing = None;
        }
        if let Some(d) = g.conn.detach_device(&self.gate, &self.tasks) {
            g.conn.offline_wifi = d.link() == Link::Wifi;
            self.log.log(ictl_l10n::log_tr!("手机离线", "Phone offline"));
            g.conn.offline_target = Some(ictl_l10n::in_own_lang(|| crate::notify::Target::of(g.conn.info.as_ref())));
            // 名字、型号、iOS 版本是这台的：留着的话状态、提示文字会把它当成还在控制的设备
            g.conn.info = None;
            self.forget_device(g).await;
            g.conn.offline_since = Some(since);
        }
        self.set_state(g, DeviceState::Absent);
        let since = *g.conn.offline_since.get_or_insert(now);
        let alert = self.cfg.offline_alert;
        if !alert.is_zero() && now.duration_since(since) >= alert {
            let minutes = alert.as_secs() / 60;
            self.notify(
                g,
                if g.conn.offline_wifi { Event::WifiOffline { minutes } } else { Event::DeviceOffline { minutes } },
            );
        }
    }

    /// Reconcile device and session identity. A sleeping native session may resume on exactly the same attachment.
    async fn attach(&self, g: &mut Inner, seen: &Endpoint) -> bool {
        g.conn.info = g.conn.infos.get(&seen.udid).and_then(|entry| entry.value.clone());
        // 只比 UDID 不够：断开几秒又接上（短于离线判定、落在两轮巡检之间）时 UDID 不变，
        // usbmuxd 却换了编号，旧句柄的每个连接都报 bad device，永远恢复不了
        let missing = g.conn.missing.take();
        let returning = missing.is_some();
        let resume_native = missing.is_some_and(|m| m.was_ready && m.link == Link::Wifi)
            && seen.link == Link::Wifi
            && g.conn.device().is_some_and(|d| d.is_endpoint(seen))
            && g.session.tunnel.is_some();
        if returning {
            g.conn.offline_wifi = false;
        }
        if !g.conn.device().is_some_and(|d| d.is_endpoint(seen))
            || self.usb_route_invalidated(g)
            || (returning && seen.link == Link::Usb)
        {
            let boundary = self.connection_changed(g, &seen.udid);
            g.conn.offline_wifi = false;
            let same_phone = g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&seen.udid));
            g.conn.handoff = if same_phone {
                self.log.log(&crate::devices::switched_log(seen.link));
                Some(seen.link)
            } else {
                None
            };
            self.set_state(g, DeviceState::Absent);
            g.dev.display = None;
            if same_phone {
                self.publish(g);
            }
            // Cleanup needs the old device and its authenticated sockets.
            self.forget_device(g).await;
            g.conn.usb_mux_generation = self.mux_generation();
            let d = self.device_from_endpoint(seen);
            // tries are spaced by `backoff` and the rounds
            d.redial_soon();
            match g.conn.replace_device(d, boundary) {
                Some(old) if old.udid.eq_ignore_ascii_case(&seen.udid) => self.log.log(&ictl_l10n::log_trf!(
                    // the id is usbmuxd's, or one `ictl_device::discovery` gave a phone it found on Wi-Fi itself
                    "手机重新接入（连接编号 {} → {}），重建连接",
                    "Phone reconnected (connection id {} → {}), reconnecting",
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
            let model = g
                .conn
                .info
                .as_ref()
                .map(|i| format!(" {} iOS {}", i.product_type, i.product_version))
                .unwrap_or_default();
            self.log.log(&ictl_l10n::log_trf!("手机在线{model}", "Phone online{model}"));
            g.session.backoff.connected();
            g.upkeep.next_resign = g.upkeep.next_resign.min(Instant::now() + RESIGN_CHECK_AFTER_CONNECT);
            if let Some(since) = g.conn.offline_since.take()
                && g.upkeep.dedup.was_sent("offline")
            {
                g.upkeep.dedup.clear("offline");
                self.notify(g, Event::DeviceOnline { minutes: since.elapsed().as_secs() / 60 });
            }
        }
        resume_native
    }

    pub(crate) async fn online(
        &self,
        g: &mut Inner,
        seen: &Endpoint,
        paused: Option<crate::admission::Handoff<'_>>,
        yield_to_foreground: bool,
    ) {
        let resume_native = self.attach(g, seen).await;
        // The old device and its sockets have been retired. Preparation works on the new generation.
        drop(paused);
        let device = g.conn.device().cloned().expect("刚设置过");

        #[cfg(test)]
        let test_paired = self
            .test_paired_udids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|u| u.eq_ignore_ascii_case(&device.udid));
        #[cfg(not(test))]
        let test_paired = false;

        if !test_paired {
            match device.paired().await {
                Ok(true) => {}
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
            if g.conn.state != DeviceState::Ready && !device.developer_mode_enabled().await.unwrap_or(true) {
                return self.set_state(g, DeviceState::DeveloperModeOff);
            }
        }
        // which way it is driven depends on its iOS version: not known yet (its details not read), it isn't taken for
        // a WDA device (which would sign and launch WDA on an iOS 27 phone); read again next round
        if self.cfg.ios_backend.resolved(g.conn.info.as_ref()).is_none() {
            self.read_leased(g, seen).await;
            g.conn.info = g.conn.infos.get(&seen.udid).and_then(|entry| entry.value.clone());
            if self.cfg.ios_backend.resolved(g.conn.info.as_ref()).is_none() {
                return self.set_state(
                    g,
                    DeviceState::Preparing {
                        last_error: Some(
                            ictl_l10n::tr!(
                                "还没读到 iOS 版本，稍后再试",
                                "The iOS version isn't known yet; trying again shortly"
                            )
                            .into(),
                        ),
                    },
                );
            }
        }
        // iOS 27 起默认原生控制：不签名、不启动 WDA（docs/dev/ios27-native.md）
        if self.native(g) {
            if resume_native {
                if Box::pin(self.native_check(g, &device)).await.is_ok() {
                    self.set_state(g, DeviceState::Ready);
                    self.sample_display(g, false).await;
                    return;
                }
                close_tunnel_only(g).await;
            }
            return Box::pin(self.native_online(g, device)).await;
        }
        // WDA-only: read installed provisioning profiles via misagent once per connect (skipped on native iOS 27+).
        if g.dev.device_profile == DeviceProfile::NotChecked {
            self.refresh_device_profile(g).await;
        }
        let bundle = match g.persisted.wda_bundle.clone() {
            Some(b) => b,
            None if !g.dev.wda_takeover_tried => {
                g.dev.wda_takeover_tried = true;
                match self.take_over_wda(g, &device).await {
                    Some(b) => b,
                    None => return self.set_state(g, DeviceState::NeedsSigning),
                }
            }
            None => return self.set_state(g, DeviceState::NeedsSigning),
        };

        // WDA 健康：本进程的 runner 还活着，且 /status ready；刚由 poll_start 就绪（1 秒内）直接复用，省一次同秒重复 /status
        let runner_alive = g.session.runner.as_ref().is_some_and(|r| r.alive());
        let just_attached = take_fresh_wda_ready(&mut g.session.wda_attached_at, Instant::now());
        let ready = match (&g.session.wda, runner_alive) {
            (Some(_), true) if just_attached => true,
            (Some(w), true) if yield_to_foreground => match self.run_unless_waiting(Box::pin(w.ready())).await {
                Some(r) => r.unwrap_or(false),
                None => {
                    if g.conn.state != DeviceState::Ready {
                        self.wake.notify_one();
                    }
                    return;
                }
            },
            (Some(w), true) => w.ready().await.unwrap_or(false),
            _ => false,
        };
        // /status 不经 XCTest：WDA 半死时它照样 ready。经 XCTest 的请求（工具调用的、这里探测的）接连没有应答就当它卡死
        if ready {
            match self.xctest_stalled(g, yield_to_foreground).await {
                wda::XctestCheck::Stalled => return self.restart_stalled_wda(g).await,
                wda::XctestCheck::Yielded => {
                    if g.conn.state != DeviceState::Ready {
                        self.wake.notify_one();
                    }
                    return;
                }
                wda::XctestCheck::Ok => {}
            }
        }
        if ready && g.session.wda.as_ref().is_some_and(|w| w.unanswered() > 0) {
            // 刚有请求没应答、还没到判定卡死：先不采样屏幕（同样经 XCTest，每次还要白等 10 秒）
            return;
        }
        if ready {
            g.session.wda_misses.reset();
            self.sample_display_with(g, false, true, yield_to_foreground).await;
            if g.conn.state != DeviceState::Ready {
                if g.conn.device().map(|d| d.udid.clone()).is_some_and(|udid| g.upkeep.pin_recovered(&udid)) {
                    self.notify(g, Event::WdaRecovered);
                }
                self.set_state(g, DeviceState::Ready);
                g.session.backoff.reset();
            }
            return;
        }
        // back from a sleep (`Absent`, the session kept): no grace, its tunnel may be gone and the phone shows as
        // unplugged until WDA is up again
        let resuming = g.conn.state == DeviceState::Absent;
        if !self.confirm_wda_loss(g, runner_alive && !resuming).await {
            return;
        }
        if g.session.runner.is_some() {
            self.log.log(ictl_l10n::log_tr!("WDA 不可用", "WDA unavailable"));
            // 隧道和 HID 也一起丢：WDA 掉线常常是底层连接断了（例如 usbmuxd 重启），
            // 留着旧隧道，下次查镜像就报 socket io failed 并白白退避 60 秒
            self.drop_session(g).await;
        }
        g.session.wda_misses.reset();
        if g.session.starting.is_some() || !g.session.backoff.ready(Instant::now()) {
            return;
        }
        self.spawn_start(g, device, bundle);
    }

    /// Preparing the phone failed before or at the developer disk image: when it is tried again. True while a
    /// connection just made is given time to settle ([`crate::machine::LINK_RETRY`]): the state stays as it is, so a
    /// switch between links goes on (what waits for it keeps waiting) instead of ending with an error
    fn prepare_failed(&self, g: &mut Inner, e: &DeviceError, mount_failed: bool) -> bool {
        self.ddi_failed(g, mount_failed);
        if mount_failed || !e.is_connection() {
            g.session.backoff.failed(Instant::now());
            return false;
        }
        let Some(wait) = g.session.backoff.link_failed(Instant::now()) else { return false };
        self.log.log(&ictl_l10n::log_trf!(
            "刚接上，还连不通（{e}），{} 秒后再试",
            "Just connected and not reachable yet ({e}), trying again in {} s",
            wait.as_secs()
        ));
        // the next round may be 10 s away; managed in `bg` so shutdown aborts pending wake timers cleanly
        self.bg.spawn_abort(then_wake(self.wake.clone(), tokio::time::sleep(wait)));
        true
    }

    /// A mount that failed may be a broken cache: after a few in a row it is downloaded again (`ICTL_DDI_DIR` is the
    /// user's own and never deleted)
    fn ddi_failed(&self, g: &mut Inner, mount_failed: bool) {
        if mount_failed && self.cfg.ddi_dir.is_none() {
            g.dev.ddi_failures += 1;
            if g.dev.ddi_failures >= DDI_FAILURES_INVALIDATE {
                self.log.log(&ictl_l10n::log_trf!("开发者镜像连续 {} 次挂载失败，清掉缓存，下次重新下载", "Mounting the developer disk image failed {} times in a row, clearing the cache to download it again", g.dev.ddi_failures));
                // the caches of the images this phone takes (on iOS 26 both: the classic one, then the cryptex one)
                let plan = DdiPlan::for_version(&self.cfg, g.conn.info.as_ref().map_or(0, |i| i.major_version()));
                for (cache, files) in plan.caches() {
                    ictl_device::ddi::invalidate(cache, files);
                }
                g.dev.ddi_failures = 0;
            }
        }
    }

    /// The phone in use was left "viewed remotely" by an earlier daemon that ended with a HID session open
    /// ([`crate::hidmark`]): once it is ready, a session opened and closed clears that. A session open now clears it
    /// when it closes; after [`crate::hidmark::TRIES`] failed tries it is left alone
    async fn clear_left_viewed(&self, g: &mut Inner) {
        let Some(device) = g.conn.device() else { return };
        let Some((udid, &tries)) = g.session.hid_orphans.iter().find(|(u, _)| u.eq_ignore_ascii_case(&device.udid))
        else {
            return;
        };
        let udid = udid.clone();
        if tries >= crate::hidmark::TRIES
            || g.conn.state != DeviceState::Ready
            || !crate::core::hid_supported(g.conn.info.as_ref())
            || g.session.tunnel.as_ref().is_some_and(Tunnel::hid_open)
        {
            return;
        }
        // a gesture left down by the lost session is finished in the session the next action uses, not in this one
        // that closes at once: the phone swallows the first gesture of each new session until it is
        let key = udid.to_ascii_uppercase();
        let lost = g.session.lost_contact.remove(&key);
        // Explicitly open a full media stream before stopping so a leftover "viewed remotely" Dynamic Island pill
        // from a crashed daemon clears identically even when `IPHONE_CONTROL_MEDIA_MODE=audio_only`.
        let rate = crate::tools::video_bitrate(g);
        let opened = Box::pin(self.hid_at(g, rate)).await.map(|_| ());
        if !g.session.lost_contact.contains_key(&key)
            && let Some(lost) = lost
        {
            g.session.lost_contact.insert(key, lost);
        }
        match opened {
            Ok(()) => {
                // removes the marker and the entry (`close_hid`)
                let here = g.session.hid_lost_here.contains(&udid);
                if close_hid(g).await {
                    if here {
                        // this daemon's own session, lost with its connection (a handoff, an unplug, `wifi off`):
                        // routine, not the event the log line below is about
                        tracing::info!("cleared the \"viewed remotely\" state the lost HID session left on {udid}");
                    } else {
                        self.log.log(ictl_l10n::log_tr!(
                            "上次守护进程退出时没有停掉屏幕媒体流（卡死或被结束）：已清掉手机上残留的「正在被查看」",
                            "The last daemon ended without stopping the screen media stream (stuck or killed): cleared the phone's leftover \"viewed remotely\""
                        ));
                    }
                    return;
                }
            }
            Err(e) => {
                tracing::warn!("clearing the leftover HID state of {udid} failed: {e}");
            }
        }
        // Keep the on-disk marker for the next daemon even after exhausting this run's budget.
        g.session.hid_orphans.insert(udid, tries + 1);
    }

    /// Over Wi-Fi as well: a WDA phone kept on Wi-Fi would otherwise run out of its 7-day profile (the install goes
    /// over lockdown's installation_proxy, with a longer timeout there, see `resign`)
    fn can_auto_resign(&self, g: &Inner) -> bool {
        g.conn.missing.is_none()
            && g.conn.device().is_some()
            && g.persisted.wda_bundle.is_some()
            && self.cfg.ios_backend.resolved(g.conn.info.as_ref()) == Some(IosBackend::Wda)
    }
}

/// Which developer disk image a phone takes and where its files come from ([`ictl_device::ddi::legacy`])
#[derive(Debug, Clone)]
pub(crate) struct DdiPlan {
    /// The classic personalized image, through lockdown's mobile_image_mounter (iOS 17–26)
    pub(crate) legacy: bool,
    /// iOS 26: the cryptex image when the classic one doesn't mount, and one already installed counts
    /// ([`ictl_device::ddi::cryptex_fallback`])
    pub(crate) fallback: bool,
    personalized_cache: std::path::PathBuf,
    cryptex_cache: std::path::PathBuf,
    url: String,
    /// `ICTL_DDI_DIR`: the user's own files, never downloaded or deleted
    user_dir: Option<std::path::PathBuf>,
}

impl DdiPlan {
    pub(crate) fn for_version(cfg: &crate::config::Config, major: u32) -> Self {
        Self {
            legacy: ictl_device::ddi::legacy(major),
            fallback: ictl_device::ddi::cryptex_fallback(major),
            personalized_cache: cfg.ddi_cache_for(true),
            cryptex_cache: cfg.ddi_cache_for(false),
            url: cfg.ddi_url.clone(),
            user_dir: cfg.ddi_dir.clone(),
        }
    }

    /// The caches a mount may have read from, each with its files: the classic image's, the cryptex one's, or both
    pub(crate) fn caches(&self) -> Vec<(&std::path::Path, &'static [&'static str])> {
        let classic = (self.personalized_cache.as_path(), ictl_device::ddi::files_for(true));
        let cryptex = (self.cryptex_cache.as_path(), ictl_device::ddi::files_for(false));
        match (self.legacy, self.fallback) {
            (true, true) => vec![classic, cryptex],
            (true, false) => vec![classic],
            (false, _) => vec![cryptex],
        }
    }
}

/// The steps of [`ensure_ddi`] on a phone; a trait so their order is tested without one
trait DdiSteps {
    /// Whether the classic personalized image is mounted (lockdown's mobile_image_mounter)
    async fn classic_mounted(&mut self) -> Result<bool, DeviceError>;
    /// Whether a cryptex image is installed (cryptexd)
    async fn cryptex_mounted(&mut self) -> Result<bool, DeviceError>;
    /// The directory with the image's files, downloaded into its cache first if needed
    async fn files(&mut self, classic: bool) -> Result<std::path::PathBuf, DeviceError>;
    async fn mount_classic(&mut self, dir: &std::path::Path) -> Result<(), DeviceError>;
    /// Returns the version installed
    async fn mount_cryptex(&mut self, dir: &std::path::Path) -> Result<String, DeviceError>;
}

struct PhoneDdi<'a> {
    device: &'a Device,
    t: &'a mut Tunnel,
    plan: &'a DdiPlan,
}

impl DdiSteps for PhoneDdi<'_> {
    async fn classic_mounted(&mut self) -> Result<bool, DeviceError> {
        self.device.legacy_ddi_mounted().await
    }

    async fn cryptex_mounted(&mut self) -> Result<bool, DeviceError> {
        Ok(self.t.ddi_mounted().await?.is_some())
    }

    async fn files(&mut self, classic: bool) -> Result<std::path::PathBuf, DeviceError> {
        let files = ictl_device::ddi::files_for(classic);
        let p = self.plan;
        match &p.user_dir {
            Some(d) => ictl_device::ddi::require_complete(d, files),
            None if classic => {
                ictl_device::ddi::ensure_cache(
                    &p.personalized_cache,
                    &ictl_device::ddi::personalized_url(&p.url),
                    files,
                )
                .await
            }
            None => ictl_device::ddi::ensure_cache(&p.cryptex_cache, &p.url, files).await,
        }
    }

    async fn mount_classic(&mut self, dir: &std::path::Path) -> Result<(), DeviceError> {
        self.device.mount_legacy_ddi(dir).await
    }

    async fn mount_cryptex(&mut self, dir: &std::path::Path) -> Result<String, DeviceError> {
        self.t.mount_ddi(dir).await
    }
}

/// 手机重启后开发者镜像可能掉了：没挂就挂上（返回挂上的版本），已挂载时只是一次查询。
/// 错误带上「是不是挂载这一步」（才可能是缓存坏了）。Which image, see [`DdiPlan`]
async fn ensure_ddi(device: &Device, t: &mut Tunnel, plan: &DdiPlan) -> Result<Option<String>, (DeviceError, bool)> {
    run_ensure_ddi(&mut PhoneDdi { device, t, plan }, plan.legacy, plan.fallback).await
}

/// [`ensure_ddi`]'s order. iOS 27 and later: the cryptex image, cryptexd alone. iOS 17–18: the classic image,
/// cryptexd isn't asked. iOS 26: either image found installed is kept (one installed by an earlier version of this
/// program is the cryptex one, until the phone restarts); else the classic image, and the cryptex one if that fails
/// for another reason than a locked or gone phone
async fn run_ensure_ddi(
    s: &mut impl DdiSteps,
    legacy: bool,
    fallback: bool,
) -> Result<Option<String>, (DeviceError, bool)> {
    if !legacy {
        if s.cryptex_mounted().await.map_err(|e| (e, false))? {
            return Ok(None);
        }
        return install_cryptex(s).await.map(Some);
    }
    if s.classic_mounted().await.map_err(|e| (e, false))? {
        return Ok(None);
    }
    if fallback {
        match s.cryptex_mounted().await {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(e @ DeviceError::PasswordProtected) => return Err((e, false)),
            // the classic image is mounted without cryptexd
            Err(e) => tracing::debug!("asking cryptexd for an installed image failed, mounting the classic one: {e}"),
        }
    }
    let classic = async {
        let dir = s.files(true).await.map_err(|e| (e, false))?;
        s.mount_classic(&dir).await.map_err(|e| (e, true))?;
        Ok::<_, (DeviceError, bool)>("personalized".to_owned())
    }
    .await;
    let (e, mount_failed) = match classic {
        Ok(v) => return Ok(Some(v)),
        Err((e, m)) if !fallback || matches!(e, DeviceError::PasswordProtected | DeviceError::NotConnected) => {
            return Err((e, m));
        }
        Err(failed) => failed,
    };
    tracing::warn!(
        "{}",
        ictl_l10n::log_trf!(
            "经典开发者镜像没挂上（{e}），改装 cryptex 镜像",
            "The classic developer disk image didn't mount ({e}), installing the cryptex one"
        )
    );
    match install_cryptex(s).await {
        Ok(v) => Ok(Some(v)),
        Err((e2 @ DeviceError::PasswordProtected, m2)) => Err((e2, m2)),
        Err((e2, m2)) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "cryptex 开发者镜像也没装上：{e2}",
                    "The cryptex developer disk image didn't install either: {e2}"
                )
            );
            // the classic image's error: the one this phone is meant to take
            Err((e, mount_failed || m2))
        }
    }
}

async fn install_cryptex(s: &mut impl DdiSteps) -> Result<String, (DeviceError, bool)> {
    let dir = s.files(false).await.map_err(|e| (e, false))?;
    s.mount_cryptex(&dir).await.map_err(|e| (e, true))
}

#[cfg(test)]
mod ddi_tests {
    use super::*;

    /// A phone's answers to [`DdiSteps`], and the steps taken
    #[derive(Default)]
    struct Fake {
        classic_mounted: bool,
        cryptex_mounted: Option<DeviceError>,
        cryptex_installed: bool,
        classic_files: Option<DeviceError>,
        classic_mount: Option<DeviceError>,
        cryptex_mount: Option<DeviceError>,
        steps: Vec<&'static str>,
    }

    impl DdiSteps for Fake {
        async fn classic_mounted(&mut self) -> Result<bool, DeviceError> {
            self.steps.push("classic?");
            Ok(self.classic_mounted)
        }
        async fn cryptex_mounted(&mut self) -> Result<bool, DeviceError> {
            self.steps.push("cryptex?");
            self.cryptex_mounted.take().map_or(Ok(self.cryptex_installed), Err)
        }
        async fn files(&mut self, classic: bool) -> Result<std::path::PathBuf, DeviceError> {
            self.steps.push(if classic { "classic files" } else { "cryptex files" });
            match self.classic_files.take().filter(|_| classic) {
                Some(e) => Err(e),
                None => Ok("dir".into()),
            }
        }
        async fn mount_classic(&mut self, _: &std::path::Path) -> Result<(), DeviceError> {
            self.steps.push("mount classic");
            self.classic_mount.take().map_or(Ok(()), Err)
        }
        async fn mount_cryptex(&mut self, _: &std::path::Path) -> Result<String, DeviceError> {
            self.steps.push("mount cryptex");
            self.cryptex_mount.take().map_or(Ok("27.0".into()), Err)
        }
    }

    fn refused() -> DeviceError {
        DeviceError::Idevice("unexpected response from device: HTTP/2 connection closed by peer".into())
    }

    async fn run(f: &mut Fake, major: u32) -> Result<Option<String>, (DeviceError, bool)> {
        run_ensure_ddi(f, ictl_device::ddi::legacy(major), ictl_device::ddi::cryptex_fallback(major)).await
    }

    #[tokio::test]
    async fn ios_26_mounts_the_classic_image_and_keeps_a_cryptex_one_already_installed() {
        // #406: iOS 26.2 closed the connection on the cryptex image; the classic one mounts
        let mut f = Fake::default();
        assert_eq!(run(&mut f, 26).await.unwrap().as_deref(), Some("personalized"));
        assert_eq!(f.steps, ["classic?", "cryptex?", "classic files", "mount classic"]);
        // installed by an earlier version (cryptex on iOS 26), the phone not restarted since: kept, nothing mounted
        let mut f = Fake { cryptex_installed: true, ..Fake::default() };
        assert_eq!(run(&mut f, 26).await.unwrap(), None);
        assert_eq!(f.steps, ["classic?", "cryptex?"]);
        let mut f = Fake { classic_mounted: true, ..Fake::default() };
        assert_eq!(run(&mut f, 26).await.unwrap(), None);
        assert_eq!(f.steps, ["classic?"]);
        // cryptexd not answering doesn't stop the classic image
        let mut f = Fake { cryptex_mounted: Some(refused()), ..Fake::default() };
        assert_eq!(run(&mut f, 26).await.unwrap().as_deref(), Some("personalized"));
        // a locked phone is said so
        let mut f = Fake { cryptex_mounted: Some(DeviceError::PasswordProtected), ..Fake::default() };
        assert!(matches!(run(&mut f, 26).await, Err((DeviceError::PasswordProtected, false))));
    }

    #[tokio::test]
    async fn ios_26_installs_the_cryptex_image_when_the_classic_one_fails() {
        let mut f = Fake { classic_mount: Some(refused()), ..Fake::default() };
        assert_eq!(run(&mut f, 26).await.unwrap().as_deref(), Some("27.0"));
        assert_eq!(
            f.steps,
            ["classic?", "cryptex?", "classic files", "mount classic", "cryptex files", "mount cryptex"]
        );
        // the classic files can't be had (an ICTL_DDI_DIR without them, a failed download): the cryptex image
        let mut f = Fake { classic_files: Some(refused()), ..Fake::default() };
        assert_eq!(run(&mut f, 26).await.unwrap().as_deref(), Some("27.0"));
        // both fail: the classic image's error, counted as a mount failure if either mount failed
        let mut f = Fake {
            classic_mount: Some(refused()),
            cryptex_mount: Some(DeviceError::Idevice("stream reset".into())),
            ..Fake::default()
        };
        let (e, mount_failed) = run(&mut f, 26).await.unwrap_err();
        assert!(e.to_string().contains("HTTP/2"), "{e}");
        assert!(mount_failed);
        // a locked or gone phone isn't given the other image
        for e in [DeviceError::PasswordProtected, DeviceError::NotConnected] {
            let mut f = Fake { classic_mount: Some(e), ..Fake::default() };
            assert!(run(&mut f, 26).await.is_err());
            assert!(!f.steps.contains(&"mount cryptex"), "{:?}", f.steps);
        }
    }

    #[tokio::test]
    async fn ios_17_to_18_and_27_take_one_image_only() {
        let mut f = Fake { classic_mount: Some(refused()), ..Fake::default() };
        assert!(matches!(run(&mut f, 18).await, Err((_, true))));
        assert_eq!(f.steps, ["classic?", "classic files", "mount classic"], "cryptexd isn't asked on iOS 17–18");
        for major in [27, 0] {
            let mut f = Fake { cryptex_mount: Some(refused()), ..Fake::default() };
            assert!(matches!(run(&mut f, major).await, Err((_, true))));
            assert_eq!(f.steps, ["cryptex?", "cryptex files", "mount cryptex"], "iOS {major}");
            let mut f = Fake { cryptex_installed: true, ..Fake::default() };
            assert_eq!(run(&mut f, major).await.unwrap(), None);
        }
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    use crate::core::{CallCtx, tests::test_daemon};
    use crate::protocol::{Request, Response};

    #[tokio::test]
    async fn task_open_serializes_with_supervision_while_wifi_revocation_remains_immediate() {
        let d = test_daemon("supervision-task-latch");
        let usb = Endpoint { udid: "A".into(), device_id: 2, link: Link::Usb, network_address: None };
        let wifi = Endpoint { device_id: 1, link: Link::Wifi, ..usb.clone() };
        let mut g = d.inner.lock().await;
        let crate::lease::Claim::Got(lease) = crate::lease::try_claim(&d.cfg.devices_dir(), "A", d.holder(&g)).unwrap()
        else {
            panic!("fresh lease")
        };
        d.took(&mut g, lease);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
        g.conn.info =
            Some(ictl_device::DeviceInfo { udid: "A".into(), product_version: "27".into(), ..Default::default() });
        g.conn.infos.entry("A".into()).or_default().value = g.conn.info.clone();
        g.persisted.set_wifi("A", true);
        g.conn.connected = vec![usb];
        d.publish(&g);
        drop(g);
        let stream = d.gate.admit(None).unwrap();
        let opening = d.lock_select_latch().await;
        assert!(!tokio::time::timeout(Duration::ZERO, d.tick_connected()).await.expect("yield Inner to TaskOpen"));
        let g = opening.lock_inner_ref().await;
        let (task, _) = d.tasks.open("screen", "test", d.controlled_udid().as_deref(), vec![], None).unwrap();
        drop(g);
        drop(opening);

        let (ran, ()) = tokio::join!(d.tick_connected(), async {
            tokio::time::timeout(Duration::from_secs(2), stream.revoked()).await.expect("the handoff began draining");
            assert!(
                !d.is_select_latch_held(),
                "drain_for_handoff releases select_latch while draining; Gate's Handoff closer rejects TaskOpen"
            );
            assert!(d.gate.check_open().is_err(), "Gate's Handoff closer keeps admission closed while draining");
            let mut g = d.inner.try_lock().expect("a forced revoke can retire Wi-Fi during the drain");
            d.block_wifi(&mut g, "A").await;
            drop(stream);
        });
        assert!(ran && task.is_active());
        assert!(d.controlled_udid().is_none());
        assert!(!d.is_select_latch_held());
    }

    #[tokio::test]
    async fn replacing_a_wifi_address_or_mux_id_invalidates_the_observation_and_batch() {
        let d = test_daemon("endpoint-generation");
        let mut ep = Endpoint {
            udid: "AbCd".into(),
            device_id: 4,
            link: Link::Wifi,
            network_address: Some("127.0.0.1:42".parse().unwrap()),
        };
        let mut g = d.inner.lock().await;
        d.attach(&mut g, &ep).await;
        let (task, token) = d.tasks.open("screen", "test", Some("abcd"), vec![], None).unwrap();
        let tap = Request::Tap { x: 1., y: 2., count: 1 };
        for address_changed in [true, false] {
            task.observed();
            assert!(d.tasks.admit(&tap, Some(&token), &mut None, &mut None).await.is_ok());
            let previous = d.endpoint_id();
            ep.udid = "ABCD".into();
            d.attach(&mut g, &ep).await;
            assert_eq!(previous, d.endpoint_id(), "UDID casing alone does not replace an attachment");
            if address_changed {
                ep.network_address = Some("127.0.0.2:42".parse().unwrap());
            } else {
                ep.device_id += 1;
            }
            d.attach(&mut g, &ep).await;
            assert_ne!(previous, d.endpoint_id());
            assert!(d.tasks.admit(&tap, Some(&token), &mut None, &mut None).await.is_err());
            d.set_state(&mut g, DeviceState::Ready);
            drop(g);
            let stale =
                CallCtx { expect_endpoint: Some(previous), expect_udid: Some("abcd".into()), ..Default::default() };
            let reply = d.handle(Request::ListApps { include_system: false }, Instant::now(), stale).await;
            assert!(
                matches!(reply, Response::Error { failure: Some(f), .. } if f.delivery == crate::protocol::Delivery::NotSent)
            );
            g = d.inner.lock().await;
        }
        drop(g);
    }

    /// Regression case 334: the cable is pulled and the phone's Wi-Fi side isn't reachable yet. The switch goes on
    /// and a round follows within seconds, natively and with WDA; once the tries are used up, or for an error that
    /// isn't the connection's, the error is shown and the usual backoff applies
    #[tokio::test]
    async fn a_link_not_reachable_yet_is_tried_again_soon_and_the_handoff_goes_on() {
        let unreachable = || DeviceError::Idevice("device socket io failed".into());
        for native in [true, false] {
            let d = test_daemon("handoff-link-retry");
            let usb = Endpoint { udid: "A".into(), device_id: 1, link: Link::Usb, network_address: None };
            let wifi = Endpoint { device_id: 2, link: Link::Wifi, ..usb.clone() };
            let starting = |last_error| match native {
                true => DeviceState::Preparing { last_error },
                false => DeviceState::WdaStarting { last_error },
            };
            let mut g = d.inner.lock().await;
            d.attach(&mut g, &usb).await;
            g.session.backoff.reset();
            d.set_state(&mut g, DeviceState::Ready);
            d.attach(&mut g, &wifi).await;
            assert_eq!(g.conn.handoff, Some(Link::Wifi));
            d.set_state(&mut g, starting(None));

            async fn fail(d: &Arc<Daemon>, g: &mut Inner, native: bool, e: DeviceError) {
                if native {
                    g.session.preparing = Some(tokio::spawn(async { Err((e, false)) }));
                } else {
                    g.session.starting =
                        Some(tokio::spawn(async { StartOutcome::Ddi { error: e, mount_failed: false } }));
                }
                tokio::task::yield_now().await;
                if native {
                    let device = g.conn.device().cloned().unwrap();
                    d.native_online(g, device).await;
                } else {
                    d.poll_start(g).await;
                }
            }
            for (n, &wait) in crate::machine::LINK_RETRY.iter().enumerate() {
                fail(&d, &mut g, native, unreachable()).await;
                assert_eq!(g.conn.state, starting(None), "no error shown yet");
                assert_eq!(g.conn.handoff, Some(Link::Wifi), "what waits for the switch keeps waiting");
                // the first wait for real; how the others grow is `machine`'s test
                if n == 0 {
                    let asked = Instant::now();
                    tokio::time::timeout(Duration::from_secs(8), d.wake.notified()).await.expect("a round of its own");
                    assert!(asked.elapsed() + Duration::from_millis(50) >= wait, "not before the wait is over");
                    assert!(g.session.backoff.ready(Instant::now()), "and that round tries again");
                }
            }
            fail(&d, &mut g, native, unreachable()).await;
            assert!(g.conn.handoff.is_none() && g.conn.state != starting(None), "given up: the error is shown");

            d.attach(&mut g, &usb).await;
            d.set_state(&mut g, starting(None));
            fail(&d, &mut g, native, DeviceError::Download("404".into())).await;
            assert!(g.conn.handoff.is_none() && g.conn.state != starting(None), "not the connection: shown at once");
            assert!(!g.session.backoff.ready(Instant::now() + Duration::from_secs(50)));
            drop(g);
        }
    }

    #[tokio::test]
    async fn tick_skips_immediately_when_select_latch_is_held() {
        let d = test_daemon("supervision-latch-first");
        let _latch = d.lock_select_latch().await;
        // Even while inner is unlocked, tick() must check select_latch first and return false without taking inner
        // or calling list_endpoints().
        let ran = tokio::time::timeout(Duration::from_millis(200), d.clone().tick())
            .await
            .expect("tick must return immediately when select_latch is held");
        assert!(!ran);
    }

    #[tokio::test]
    async fn fresh_wda_ready_skips_one_same_second_status_check_and_clears_on_drop() {
        let t0 = Instant::now();
        let mut slot = Some(t0);
        // Within < 1 s: consumes once (true), second call is false.
        assert!(take_fresh_wda_ready(&mut slot, t0 + Duration::from_millis(999)));
        assert!(slot.is_none());
        assert!(!take_fresh_wda_ready(&mut slot, t0 + Duration::from_millis(999)));

        // At >= 1 s: expired (false) and cleared.
        let mut stale = Some(t0);
        assert!(!take_fresh_wda_ready(&mut stale, t0 + WDA_FRESH_READY));
        assert!(stale.is_none());

        // poll_start populates wda_attached_at from StartOutcome::Ready, and clear_wda_session clears it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"value":{"ready":true}}"#;
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let (runner, client, _) = ictl_wda::WdaRunner::attach(
            ictl_wda::http::DeviceTransport::for_test_tcp(addr),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        srv.await.unwrap();

        let d = test_daemon("wda-fresh-ready-clear");
        let mut g = d.inner.lock().await;
        let ready_at = Instant::now();
        g.session.starting = Some(tokio::spawn(async move {
            wda::StartOutcome::Ready {
                runner,
                client: Box::new(client),
                mounted: None,
                detached: wda::Detached::Adopted(42),
                proof: Box::default(),
                tunnel: None,
                ready_at,
            }
        }));
        while !g.session.starting.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        d.poll_start(&mut g).await;
        assert_eq!(g.session.wda_attached_at, Some(ready_at), "poll_start must propagate ready_at");
        d.clear_wda_session(&mut g);
        assert!(g.session.wda_attached_at.is_none());
    }

    /// P0-5 #1: `xctest_stalled` skips `GET /wda/activeAppInfo` ONLY when `unanswered() == 0` AND a real XCTest
    /// request (never `/status`) answered within 10 s; when `unanswered() > 0` or only `/status` ran, it still probes.
    #[tokio::test]
    async fn xctest_stalled_skips_probe_only_when_unanswered_zero_and_recent_xctest_answer() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active_app_hits = Arc::new(AtomicUsize::new(0));
        let drop_active_app = Arc::new(AtomicBool::new(false));
        let hits_bg = active_app_hits.clone();
        let drop_bg = drop_active_app.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let hits = hits_bg.clone();
                let drop_req = drop_bg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                    let body = if path == "/status" {
                        r#"{"value":{"ready":true}}"#
                    } else if path == "/wda/activeAppInfo" {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if drop_req.load(Ordering::SeqCst) {
                            // Half-written HTTP reply -> AFTER_SENT -> WdaError::Interrupted (no_answer = true, unanswered += 1)
                            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{").await;
                            return;
                        }
                        r#"{"value":{"bundleId":"com.apple.springboard"}}"#
                    } else {
                        r#"{"value":null}"#
                    };
                    let resp =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let (runner, client, _) = ictl_wda::WdaRunner::attach(
            ictl_wda::http::DeviceTransport::for_test_tcp(addr),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        let d = test_daemon("xctest-recent-skip");
        let mut g = d.inner.lock().await;
        g.session.runner = Some(runner);
        g.session.wda = Some(client);

        // 1. Only `/status` ran during attach: MUST NOT skip `/wda/activeAppInfo`.
        assert_eq!(active_app_hits.load(Ordering::SeqCst), 0);
        assert_eq!(d.xctest_stalled(&mut g, true).await, wda::XctestCheck::Ok);
        assert_eq!(active_app_hits.load(Ordering::SeqCst), 1, "first check after /status must probe activeAppInfo");

        // 2. Immediately after a real XCTest answer with `unanswered == 0`: MUST skip `/wda/activeAppInfo`!
        assert_eq!(d.xctest_stalled(&mut g, true).await, wda::XctestCheck::Ok);
        assert_eq!(
            active_app_hits.load(Ordering::SeqCst),
            1,
            "recent XCTest answer with unanswered==0 must skip probe"
        );

        // 3. Even though an XCTest answer happened milliseconds ago, once `unanswered > 0` we MUST STILL probe!
        drop_active_app.store(true, Ordering::SeqCst);
        let _ = g.session.wda.as_ref().unwrap().xctest_responsive().await;
        assert_eq!(g.session.wda.as_ref().unwrap().unanswered(), 1);
        drop_active_app.store(false, Ordering::SeqCst);
        assert_eq!(d.xctest_stalled(&mut g, true).await, wda::XctestCheck::Ok);
        assert_eq!(active_app_hits.load(Ordering::SeqCst), 3, "unanswered > 0 must never skip activeAppInfo probe");
        assert_eq!(g.session.wda.as_ref().unwrap().unanswered(), 0);

        // 4. Once stalled (`STALL_LIMIT = 3` unanswered), `xctest_stalled` returns `Stalled` immediately with 0 extra hits.
        drop_active_app.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            let _ = g.session.wda.as_ref().unwrap().xctest_responsive().await;
        }
        assert!(g.session.wda.as_ref().unwrap().stalled());
        let hits_before_stalled = active_app_hits.load(Ordering::SeqCst);
        assert_eq!(d.xctest_stalled(&mut g, true).await, wda::XctestCheck::Stalled);
        assert_eq!(active_app_hits.load(Ordering::SeqCst), hits_before_stalled);

        srv.abort();
    }

    /// P0-5 #2: Background WDA HTTP probes (`xctest_stalled` and `sample_display_with(..., yield_to_foreground=true)`)
    /// cancel immediately when a foreground action queues (`waiting > 0`), NEVER increment `unanswered`, and NEVER
    /// pass empty `(None, None)` results to `record_display_sample` (so `g.dev.display` stays intact even past grace).
    #[tokio::test]
    async fn background_wda_probes_yield_to_waiting_foreground_without_counting_unanswered_or_clearing_display() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold_requests = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(tokio::sync::Notify::new());
        let total_hits = Arc::new(AtomicUsize::new(0));
        let hold_bg = hold_requests.clone();
        let in_flight_bg = in_flight.clone();
        let hits_bg = total_hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let hold = hold_bg.clone();
                let notify = in_flight_bg.clone();
                let hits = hits_bg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                    if path == "/status" {
                        let body = r#"{"value":{"ready":true}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    if hold.load(Ordering::SeqCst) {
                        notify.notify_waiters();
                        // Hold the socket open until the client yields and drops it.
                        let mut drain = [0u8; 16];
                        let _ = sock.read(&mut drain).await;
                        return;
                    }
                    let body = if path == "/session" {
                        r#"{"sessionId":"S"}"#
                    } else if path.ends_with("/rotation") {
                        r#"{"value":{"x":0,"y":0,"z":0}}"#
                    } else if path == "/wda/screen" {
                        r#"{"value":{"screenSize":{"width":393,"height":852},"scale":3}}"#
                    } else {
                        r#"{"value":{"bundleId":"com.apple.springboard"}}"#
                    };
                    let resp =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let (runner, client, _) = ictl_wda::WdaRunner::attach(
            ictl_wda::http::DeviceTransport::for_test_tcp(addr),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();
        let d = test_daemon("wda-probe-yield");
        let mut g = d.inner.lock().await;
        g.session.runner = Some(runner);
        g.session.wda = Some(client);

        // Seed a verified display with EXPIRED grace: if a yielded sample ever passed `(None, None)` into
        // `record_display_sample`, `g.dev.display` would be wiped to `None`!
        let seed_size = ictl_device::ScreenSize { width: 393., height: 852. };
        d.record_display_sample(&mut g, Some(seed_size), Some(Rotation::Portrait), false, RotationSource::Wda).await;
        let orig_id = g.dev.display.as_ref().unwrap().id.clone();
        g.dev.display_verified_at = Some(Instant::now() - crate::core::DISPLAY_SAMPLE_GRACE);

        // 1. Pre-queued foreground waiter (`waiting > 0`): both background probes yield immediately with 0 HTTP hits!
        {
            let _wait = d.begin_waiting_for_test();
            assert_eq!(d.xctest_stalled(&mut g, true).await, wda::XctestCheck::Yielded);
            assert_eq!(d.sample_display_with(&mut g, false, true, true).await, (None, None, false));
            assert_eq!(total_hits.load(Ordering::SeqCst), 0, "pre-queued waiter must skip HTTP completely");
            assert_eq!(g.session.wda.as_ref().unwrap().unanswered(), 0);
            assert_eq!(g.dev.display.as_ref().map(|v| v.id.as_str()), Some(orig_id.as_str()));
        }

        // 2. In-flight `xctest_stalled` probe yields when foreground waiter arrives -> `Yielded`, `unanswered == 0`!
        hold_requests.store(true, Ordering::SeqCst);
        {
            let d_bg = d.clone();
            let arrived = in_flight.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            let (check, ()) = tokio::join!(d.xctest_stalled(&mut g, true), async {
                tokio::time::timeout(Duration::from_secs(2), arrived).await.expect("probe must reach mock server");
                let _wait = d_bg.begin_waiting_for_test();
                tokio::task::yield_now().await;
            });
            assert_eq!(check, wda::XctestCheck::Yielded);
            assert_eq!(g.session.wda.as_ref().unwrap().unanswered(), 0, "yielded probe must NOT increment unanswered");
        }

        // 3. In-flight `sample_display_with(..., yield_to_foreground=true)` yields -> `unanswered == 0` AND
        //    `g.dev.display` stays intact despite expired `DISPLAY_SAMPLE_GRACE`!
        {
            let d_bg = d.clone();
            let arrived = in_flight.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            let (res, ()) = tokio::join!(d.sample_display_with(&mut g, false, true, true), async {
                tokio::time::timeout(Duration::from_secs(2), arrived).await.expect("sample must reach mock server");
                let _wait = d_bg.begin_waiting_for_test();
                tokio::task::yield_now().await;
            });
            assert_eq!(res, (None, None, false));
            assert_eq!(g.session.wda.as_ref().unwrap().unanswered(), 0, "yielded sample must NOT increment unanswered");
            assert_eq!(
                g.dev.display.as_ref().map(|v| v.id.as_str()),
                Some(orig_id.as_str()),
                "yielded display sample must NEVER clear g.dev.display even past grace"
            );
        }

        // 4. Foreground caller (`yield_to_foreground = false`) does NOT yield even when `waiting > 0`!
        hold_requests.store(false, Ordering::SeqCst);
        {
            let _wait = d.begin_waiting_for_test();
            let (size, rot, _) = d.sample_display_with(&mut g, false, false, false).await;
            assert_eq!((size, rot), (Some(seed_size), Some(Rotation::Portrait)));
        }

        srv.abort();
    }

    /// Kills the mutation that drops `self.wake.notify_one()` when `Daemon::online` yields to a waiting foreground
    /// action while `g.conn.state != DeviceState::Ready` (both on `w.ready()` and on `xctest_stalled()`), and checks
    /// that yielding while already `DeviceState::Ready` does NOT schedule a spurious immediate re-wake.
    #[tokio::test]
    async fn online_notifies_wake_when_yielding_before_ready_and_stays_quiet_when_ready() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"value":{"ready":true}}"#;
                    let resp =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let (runner, client, _) = ictl_wda::WdaRunner::attach(
            ictl_wda::http::DeviceTransport::for_test_tcp(addr),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap();

        let d = test_daemon("online-yield-wake");
        let ep = Endpoint { udid: "A".into(), device_id: 1, link: Link::Usb, network_address: None };
        d.test_paired_udids.lock().unwrap().push("A".into());

        let mut g = d.inner.lock().await;
        g.conn.info =
            Some(ictl_device::DeviceInfo { udid: "A".into(), product_version: "26.7.4".into(), ..Default::default() });
        g.conn.infos.entry("A".into()).or_default().value = g.conn.info.clone();
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.dev.device_profile = DeviceProfile::Missing;
        g.persisted.wda_bundle = Some("com.example.wda".into());
        g.session.runner = Some(runner);
        g.session.wda = Some(client);

        let _wait = d.begin_waiting_for_test();

        // 1. Yielding during `w.ready()` when state != Ready MUST call `self.wake.notify_one()`.
        g.conn.state = DeviceState::WdaStarting { last_error: None };
        g.session.wda_attached_at = None;
        {
            let woken = d.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            d.online(&mut g, &ep, None, true).await;
            tokio::time::timeout(Duration::from_millis(50), woken)
                .await
                .expect("online() yielding at w.ready() while not Ready must notify wake");
            assert_eq!(g.conn.state, DeviceState::WdaStarting { last_error: None });
        }

        // 2. Yielding during `xctest_stalled()` (fresh attach skips `w.ready()`) when state != Ready MUST notify wake.
        g.conn.state = DeviceState::WdaStarting { last_error: None };
        g.session.wda_attached_at = Some(Instant::now());
        {
            let woken = d.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            d.online(&mut g, &ep, None, true).await;
            tokio::time::timeout(Duration::from_millis(50), woken)
                .await
                .expect("online() yielding at xctest_stalled() while not Ready must notify wake");
            assert_eq!(g.conn.state, DeviceState::WdaStarting { last_error: None });
        }

        // 3. Yielding at either point while already Ready must NOT notify wake spuriously.
        g.conn.state = DeviceState::Ready;
        for fresh_attach in [false, true] {
            g.session.wda_attached_at = fresh_attach.then(Instant::now);
            let woken = d.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            d.online(&mut g, &ep, None, true).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(20), woken).await.is_err(),
                "online() yielding while already Ready must not wake immediately (fresh_attach={fresh_attach})"
            );
        }

        srv.abort();
    }
}

/// Window during which a `/status` check just confirmed by `WdaRunner::attach` / `attach_for_pid` is reused once by
/// `Daemon::online` without sending a duplicate same-second `GET /status`.
const WDA_FRESH_READY: Duration = Duration::from_secs(1);

fn take_fresh_wda_ready(attached_at: &mut Option<Instant>, now: Instant) -> bool {
    attached_at.take().is_some_and(|at| now.saturating_duration_since(at) < WDA_FRESH_READY)
}

#[cfg(test)]
mod display_tests {
    use ictl_device::ScreenSize;

    use super::*;
    use crate::core::{DISPLAY_SAMPLE_GRACE, RotationSource, tests::test_daemon};

    const SIZE: ScreenSize = ScreenSize { width: 393., height: 852. };

    #[tokio::test]
    async fn passive_display_sample_absence_only_holds_the_last_verified_view_temporarily() {
        let d = test_daemon("display-grace");
        let mut g = d.inner.lock().await;
        d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false, RotationSource::Wda).await;
        let id = g.dev.display.as_ref().unwrap().id.clone();
        g.session.hid.touch_rotation = Some(Rotation::Portrait);

        // A timeout/unknown sample during a drag should not tear down the video or finger.
        assert!(!d.record_display_sample(&mut g, Some(SIZE), None, false, RotationSource::Wda).await);
        assert_eq!(g.dev.display.as_ref().unwrap().id, id);
        assert_eq!(g.session.hid.touch_rotation, Some(Rotation::Portrait));
        assert!(
            !d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false, RotationSource::Wda).await
        );

        // A fresh rotation alone does not extend the validity of an old complete sample.
        g.dev.display_verified_at = Some(Instant::now() - DISPLAY_SAMPLE_GRACE);
        assert!(d.record_display_sample(&mut g, None, Some(Rotation::Portrait), false, RotationSource::Wda).await);
        assert!(g.dev.display.is_none());
        assert!(g.session.hid.touch_rotation.is_none());
        drop(g);
    }

    #[tokio::test]
    async fn changed_or_strict_display_sample_invalidates_immediately() {
        let d = test_daemon("display-incomplete");
        let mut g = d.inner.lock().await;
        let resized = ScreenSize { width: 360., height: 780. };
        for (size, rotation, start) in
            [(None, Some(Rotation::TopToLeft), false), (Some(resized), None, false), (Some(SIZE), None, true)]
        {
            d.record_display_sample(&mut g, Some(SIZE), Some(Rotation::Portrait), false, RotationSource::Wda).await;
            g.session.hid.touch_rotation = Some(Rotation::Portrait);
            assert!(d.record_display_sample(&mut g, size, rotation, start, RotationSource::Wda).await);
            assert!(g.dev.display.is_none());
            assert!(g.session.hid.touch_rotation.is_none());
        }
        drop(g);
    }
}

#[cfg(test)]
mod upkeep_tests {
    use super::native::{Liveness, liveness};
    use super::*;

    /// Native control found gone is prepared again: the image unmounted (or the service not listed) at once, a
    /// check that can't tell only after a second one in a row; one that works again clears the count
    #[test]
    fn native_control_found_gone_is_prepared_again() {
        let mut misses = 0;
        assert_eq!(liveness(Ok(true), &mut misses), Liveness::Alive);
        assert!(matches!(liveness(Ok(false), &mut misses), Liveness::Prepare(_)));
        assert_eq!(liveness(Err("timeout".into()), &mut misses), Liveness::Unsure);
        assert_eq!(liveness(Ok(true), &mut misses), Liveness::Alive);
        assert_eq!(misses, 0, "an answer clears the count");
        assert_eq!(liveness(Err("timeout".into()), &mut misses), Liveness::Unsure);
        assert!(matches!(liveness(Err("timeout".into()), &mut misses), Liveness::Prepare(w) if w.contains("timeout")));
        assert_eq!(misses, 0, "and starts again after preparing");
    }

    #[tokio::test]
    async fn wda_upkeep_is_for_devices_that_use_wda_on_either_link() {
        let daemon = crate::core::tests::test_daemon("auto-resign-link");
        let ep = Endpoint { udid: "A".into(), device_id: 1, link: Link::Usb, network_address: None };
        let mut g = daemon.inner.lock().await;
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "26.4".into(), ..Default::default() });
        assert!(!daemon.can_auto_resign(&g));
        g.persisted.wda_bundle = Some("runner".into());
        assert!(daemon.can_auto_resign(&g));
        g.conn.info.as_mut().unwrap().product_version = "27.0".into();
        assert!(!daemon.can_auto_resign(&g));
        g.conn.info = None;
        assert!(!daemon.can_auto_resign(&g));
        g.conn.info = Some(ictl_device::DeviceInfo { product_version: "26.4".into(), ..Default::default() });
        // kept on Wi-Fi, a WDA phone is re-signed too: its profile runs out in 7 days either way
        g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..ep.clone() })));
        assert!(daemon.can_auto_resign(&g));
        // not while it is missing (switching over, or asleep)
        g.conn.missing = Some(crate::devices::Missing {
            udid: "A".into(),
            link: Link::Wifi,
            since: std::time::Instant::now(),
            was_ready: true,
        });
        assert!(!daemon.can_auto_resign(&g));
        drop(g);
    }

    #[test]
    fn ax_idle_is_at_least_hid_idle() {
        assert_eq!(HID_IDLE, Duration::from_secs(120));
        assert_eq!(ax_idle_for(Duration::from_secs(30)), AX_IDLE);
        assert_eq!(ax_idle_for(HID_IDLE), AX_IDLE);
        assert_eq!(ax_idle_for(Duration::from_secs(300)), Duration::from_secs(300));
    }

    /// A `resign` failure inside `spawn_blocking` answers the caller in the request's language while recording the
    /// event log and `state.json` in the daemon's own language (never mixing or leaking the caller's language)
    #[tokio::test]
    async fn resign_error_follows_caller_language_without_polluting_daemon_log() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let mut cfg = crate::Config::for_test(&dir);
        let unsigned = dir.join("unsigned.ipa");
        std::fs::write(&unsigned, b"stub").unwrap();
        cfg.wda_unsigned = Some(unsigned);
        let d = crate::core::tests::TestDaemon::from_parts(crate::Daemon::new(cfg), tmp);
        {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(Device::from_usb(&ictl_device::UsbDevice {
                udid: "TEST-UDID".into(),
                device_id: 1,
            })));
        }

        let own = ictl_l10n::own_lang();
        let other = if own == ictl_l10n::Lang::En { ictl_l10n::Lang::Zh } else { ictl_l10n::Lang::En };
        let err = ictl_l10n::scope(other, d.resign_now(true, None, None)).await.unwrap_err().to_string();

        let (want_other, want_own) = if own == ictl_l10n::Lang::En {
            ("还没有登录 Apple ID", "Not signed in to an Apple ID yet")
        } else {
            ("Not signed in to an Apple ID yet", "还没有登录 Apple ID")
        };
        assert!(err.contains(want_other), "caller got: {err}");
        assert!(!err.contains(want_own), "caller mixed languages: {err}");

        d.log.flush();
        let log = std::fs::read_to_string(dir.join("logs/daemon.log")).unwrap();
        assert!(log.contains(want_own), "daemon log got: {log}");
        assert!(!log.contains(want_other), "daemon log polluted by caller language: {log}");

        let state = d.inner.lock().await.persisted.resign_result.clone().unwrap();
        let recorded = state.error.unwrap();
        assert!(recorded.contains(want_own), "state.json got: {recorded}");
        assert!(!recorded.contains(want_other), "state.json polluted by caller language: {recorded}");
    }

    /// B1-5(1): background WDA `starting` task holds a `lease::Hold` so dropping the main device lease does not let
    /// another instance claim the device before the background task actually drops.
    #[tokio::test]
    async fn wda_spawn_start_holds_device_lease_until_task_drops() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                const UDID: &str = "00008130-00HOLD0000000001";
                let d = crate::core::tests::test_daemon("wda-start-hold");
                let ep = ictl_device::Endpoint {
                    udid: UDID.into(),
                    device_id: 1,
                    link: ictl_device::Link::Usb,
                    network_address: None,
                };
                let device = ictl_device::Device::from_endpoint(&ep);
                let crate::lease::Claim::Got(lease) =
                    crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("default"))
                        .unwrap()
                else {
                    panic!("expected initial lease");
                };
                {
                    let mut g = d.inner.lock().await;
                    g.conn.set_device_for_test(Some(device.clone()));
                    g.conn.set_lease_for_test(Some(lease));
                    d.spawn_start(&mut g, device, "com.example.wda".into());
                    assert!(g.session.starting.is_some());
                    // Drop the main lease while the spawned `starting` task has not dropped yet.
                    g.conn.set_lease_for_test(None);
                }
                assert!(
                    matches!(
                        crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("other"),)
                            .unwrap(),
                        crate::lease::Claim::Held(_)
                    ),
                    "starting task must keep the device lease held until it finishes or drops"
                );
                let handle = d.inner.lock().await.session.starting.take().unwrap();
                handle.abort();
                let _ = handle.await;
                assert!(
                    matches!(
                        crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("other"),)
                            .unwrap(),
                        crate::lease::Claim::Got(_)
                    ),
                    "lease must be released once starting task drops"
                );
            })
            .await;
    }

    /// B1-5(1): background native `preparing` task holds a `lease::Hold` until the task drops.
    #[tokio::test]
    async fn native_preparing_holds_device_lease_until_task_drops() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                const UDID: &str = "00008130-00HOLD0000000002";
                let d = crate::core::tests::test_daemon("native-prep-hold");
                let ep = ictl_device::Endpoint {
                    udid: UDID.into(),
                    device_id: 2,
                    link: ictl_device::Link::Usb,
                    network_address: None,
                };
                let device = ictl_device::Device::from_endpoint(&ep);
                let crate::lease::Claim::Got(lease) =
                    crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("default"))
                        .unwrap()
                else {
                    panic!("expected initial lease");
                };
                {
                    let mut g = d.inner.lock().await;
                    g.conn.set_device_for_test(Some(device.clone()));
                    g.conn.set_lease_for_test(Some(lease));
                    d.native_online(&mut g, device).await;
                    assert!(g.session.preparing.is_some());
                    g.conn.set_lease_for_test(None);
                }
                assert!(
                    matches!(
                        crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("other"),)
                            .unwrap(),
                        crate::lease::Claim::Held(_)
                    ),
                    "preparing task must keep the device lease held until it finishes or drops"
                );
                let handle = d.inner.lock().await.session.preparing.take().unwrap();
                handle.abort();
                let _ = handle.await;
                assert!(
                    matches!(
                        crate::lease::try_claim(&d.cfg.devices_dir(), UDID, crate::lease::Holder::instance("other"),)
                            .unwrap(),
                        crate::lease::Claim::Got(_)
                    ),
                    "lease must be released once preparing task drops"
                );
            })
            .await;
    }
}
