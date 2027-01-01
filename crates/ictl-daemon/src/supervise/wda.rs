//! WebDriverAgent background launch, stall detection, recovery, and device log streaming.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ictl_device::{Device, DeviceError, LogStream, Tunnel};
use ictl_wda::{WdaClient, WdaError, WdaRunner, http::DeviceTransport};

use crate::core::{Daemon, DeviceProfile, Inner, close_tunnel_only};
use crate::detached;
use crate::machine::DeviceState;
use crate::notify::Event;

use super::{ensure_ddi, then_wake};

/// 正常 2～10 秒就绪。手机重启后未授权 automation 时，testmanagerd 握手每次卡 30 秒、要重试一两次，
/// 60 秒常常等不到 runner 启动，也就认不出「需要输入密码」
const WDA_START_TIMEOUT: Duration = Duration::from_secs(120);
/// Waiting for the “Enable UI Automation” passcode: how long one launch waits for the prompt to come up. The prompt
/// stays about 45 s and only some launches show it, so short attempts close together keep it on the phone most of
/// the time (it was up for about 45 s in every 3 minutes, and the user had to catch it). A launch that shows it
/// waits for the passcode as long as the prompt stays
const PIN_ATTEMPT: Duration = Duration::from_secs(25);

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
        proof: Box<Proof>,
        /// Over Wi-Fi, the tunnel WDA is reached through: kept for as long as it is (`g.tunnel`)
        tunnel: Option<Box<Tunnel>>,
        /// Monotonic timestamp when `WdaRunner::attach` / `attach_for_pid` confirmed `/status` ready
        ready_at: Instant,
    },
    NeedsUnlock,
    /// 开发者镜像没准备好。`mount_failed`：是挂载这一步失败（才可能是缓存坏了）；
    /// 建隧道、查询、下载失败都是 false
    Ddi {
        error: DeviceError,
        mount_failed: bool,
    },
    Wda(WdaError),
    /// 后台启动：手机拒绝后台启动 WDA（多半是证书被吊销或还没信任开发者）。和 XCTest 会话启动时的
    /// `unexpected response` 一样处理：查证书，有问题就自动重签
    Refused(String),
}

/// Window within which a real XCTest answer (never `/status` or `/wda/apps/launchUnattached`) proves WDA's XCTest
/// runner is responsive, letting the 10 s supervisor skip a redundant `GET /wda/activeAppInfo` probe when
/// `unanswered() == 0`.
pub(super) const XCTEST_RECENT: Duration = Duration::from_secs(10);

/// Result of [`Daemon::xctest_stalled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum XctestCheck {
    /// XCTest is responsive (or skipped because a real XCTest request answered within [`XCTEST_RECENT`] with 0 unanswered).
    Ok,
    /// WDA has reached the stall threshold and should be restarted.
    Stalled,
    /// The background HTTP probe yielded to a queued foreground action without incrementing `unanswered`.
    Yielded,
}

impl Daemon {
    /// 按客户端记录的连续无应答或长请求后的失败短探测判断是否需恢复。
    /// `unanswered() == 0` 且近 10 秒内已有真实 XCTest 应答时跳过本轮 `GET /wda/activeAppInfo`；
    /// 否则探测一次（`yield_to_foreground` 为 true 且前台有排队请求时取消本次 HTTP 探测本身，不计 `unanswered`）。
    pub(super) async fn xctest_stalled(&self, g: &mut Inner, yield_to_foreground: bool) -> XctestCheck {
        let Some(w) = g.session.wda.as_ref() else { return XctestCheck::Ok };
        if w.stalled() {
            return XctestCheck::Stalled;
        }
        if w.unanswered() == 0 && w.xctest_answered_within(XCTEST_RECENT) {
            return XctestCheck::Ok;
        }
        let res = if yield_to_foreground {
            let Some(r) = self.run_unless_waiting(Box::pin(w.xctest_responsive())).await else {
                return XctestCheck::Yielded;
            };
            r
        } else {
            w.xctest_responsive().await
        };
        if let Err(e) = res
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
        if w.stalled() { XctestCheck::Stalled } else { XctestCheck::Ok }
    }

    /// WDA 卡死（[`WdaClient::stalled`]）：丢掉会话，重新启动。巡检和每个工具请求开头都会检查：
    /// 工具调用接连不断时巡检抢不到设备，不能只靠它
    pub(crate) async fn restart_stalled_wda(&self, g: &mut Inner) {
        let Some(reason) = g.session.wda.as_ref().and_then(|w| w.stall_reason()) else { return };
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
        let (Some(device), Some(bundle)) = (g.conn.device().cloned(), g.persisted.wda_bundle.clone()) else { return };
        if g.session.starting.is_none() && g.session.backoff.ready(Instant::now()) {
            self.spawn_start(g, device, bundle);
        }
    }

    /// Forgets the background WDA recorded for the device in use (it didn't answer): the next background launch
    /// replaces it
    pub(super) fn forget_detached_here(&self, g: &Inner) {
        let Some(udid) = g.conn.device().map(|d| d.udid.clone()) else { return };
        self.forget_detached_for(&udid);
    }

    /// Called only with the device lease, including the pass held by a re-sign installation.
    pub(super) fn forget_detached_for(&self, udid: &str) {
        if let Err(e) = crate::adopt::remove(&self.cfg.adopt_dir(), udid) {
            tracing::warn!("removing the background WDA record of {udid} failed: {e}");
        }
    }

    /// The background WDA on `udid` that may be attached to (docs/dev/multi-instance-plan.md 4.6): the shared record's
    /// process, launched as this version does, of the bundle this instance uses, not to be ended (an explicit stop
    /// that failed, or an intent of another instance that still matches). Legacy `state.json` records are eagerly
    /// migrated into `wda-adopt/` at daemon startup. `None`: launched anew, which ends whatever runs.
    fn adoptable(&self, udid: &str, bundle: &str) -> Option<crate::adopt::Record> {
        use crate::adopt;
        let dir = self.cfg.adopt_dir();
        let record = adopt::read(&dir, udid).unwrap_or_else(|e| {
            tracing::warn!("reading the background WDA record of {udid} failed: {e}");
            None
        });
        let record = adopt::consume_intents(&dir, udid, record).unwrap_or_else(|e| {
            tracing::warn!("consuming the cleanup intents of {udid} failed: {e}");
            None
        });
        let r = record?;
        if r.cleanup_pending {
            self.log.log(&ictl_l10n::log_trf!(
                "手机上的后台 WDA（进程 {}）之前该结束而没结束：重新启动它",
                "The background WDA on the phone (pid {}) was to be ended and wasn't: launching it again",
                r.pid
            ));
            return None;
        }
        // without its creation identity (an older version's record, moved over) it isn't attached to: launched anew,
        // listening on the phone's loopback (USB) or its tunnel address (Wi-Fi) only
        (r.adoptable() && r.bundle == bundle).then_some(r)
    }

    /// This instance never signed WDA for itself (a new instance, first controlling a device another one used,
    /// docs/dev/multi-instance-plan.md 4.6): the WDA recorded on the device is taken over when it is this host's: the
    /// app is installed, its profile on the phone is signed with a certificate whose key is in the shared account,
    /// and the record isn't to be cleaned up. Then its bundle becomes this instance's, and the usual start attaches to
    /// it (or launches it again). Otherwise nothing changes: the device needs signing for this instance, as before.
    /// Returns the bundle taken over
    pub(super) async fn take_over_wda(&self, g: &mut Inner, device: &Device) -> Option<String> {
        let r = crate::adopt::read(&self.cfg.adopt_dir(), &device.udid).ok().flatten()?;
        if !r.adoptable() {
            return None;
        }
        let installed = device.list_apps(false).await.ok()?.iter().any(|a| a.bundle_id == r.bundle);
        if !installed {
            return None;
        }
        let before = (g.persisted.wda_bundle.take(), g.persisted.team_id.take());
        g.persisted.wda_bundle = Some(r.bundle.clone());
        g.persisted.team_id = r.team.clone();
        self.refresh_device_profile(g).await;
        let ours = matches!(g.dev.device_profile, DeviceProfile::Expires(_)) && g.dev.foreign_wda == Some(false);
        if !ours {
            (g.persisted.wda_bundle, g.persisted.team_id) = before;
            g.dev.device_profile = DeviceProfile::NotChecked;
            g.dev.foreign_wda = None;
            return None;
        }
        g.persisted.save_async(self.cfg.state_file()).await;
        self.log.log(&ictl_l10n::log_trf!(
            "接手这台设备上已装的 WDA（{}，本机账号签的），不用重新签名",
            "Took over the WDA installed on this device ({}, signed by this host's account), no signing needed",
            r.bundle
        ));
        Some(r.bundle)
    }

    /// Records the background WDA launched on or attached to on `udid` in `<data root>/wda-adopt/<UDID>.json`
    /// for whoever controls the device next (`state.json` is no longer dual-written).
    fn record_adopt(&self, g: &Inner, udid: &str, pid: u64, address: std::net::IpAddr, proof: Proof) {
        let Some(bundle) = g.persisted.wda_bundle.clone() else { return };
        let r = crate::adopt::Record {
            pid,
            bundle,
            team: g.persisted.team_id.clone(),
            executable: proof.executable,
            started: proof.started,
            loopback: address.is_loopback(),
            tunnel_address: (!address.is_loopback()).then_some(address),
            owner_id: self.cfg.instance_id.clone(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: false,
        };
        if let Err(e) = crate::adopt::write(&self.cfg.adopt_dir(), udid, r) {
            tracing::warn!("writing the background WDA record of {udid} failed: {e}");
        }
    }

    /// Keep an active view and finger through the same transient status misses as the runner.
    pub(crate) async fn confirm_wda_loss(&self, g: &mut Inner, runner_alive: bool) -> bool {
        if runner_alive && !g.session.wda_misses.hit() {
            return false;
        }
        self.update_display(g, None).await;
        true
    }

    /// 在后台启动 WDA：挂开发者镜像（单独开一条隧道）→ 启动 runner 等就绪。经 USB 时隧道用完关掉，WDA 只听手机的回环地址、
    /// 经 usbmuxd 连；经 Wi-Fi 时 WDA 只听这条隧道里手机一侧的地址、经这条隧道连，隧道留下来（`g.tunnel`）。
    /// 最长约 2 分钟（等「Enable UI Automation」密码时），期间不持锁：工具调用照常走 HID 后备路线
    pub(super) fn spawn_start(&self, g: &mut Inner, device: Device, bundle: String) {
        // 正在等密码、等解锁时保持这个状态，免得每次重试都在两个状态间来回切、刷日志
        let waiting_pin = g.conn.state == DeviceState::NeedsAutomationPin;
        if !matches!(g.conn.state, DeviceState::NeedsAutomationPin | DeviceState::NeedsUnlock) {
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
        let known = self.adoptable(&device.udid, &bundle);
        // Over Wi-Fi, if a tunnel is already open (e.g. carrying HID/screen stream) and the adoptable WDA listens on
        // that exact tunnel address, try attaching directly over the existing tunnel first so we neither open a
        // redundant tunnel nor disrupt live streams.
        let existing_adopt = match (device.link(), g.session.tunnel.as_ref(), known.as_ref()) {
            (ictl_device::Link::Wifi, Some(existing), Some(k)) if listens_on(k, existing.server_address()) => {
                DeviceTransport::for_device(&device, existing).ok().map(|transport| {
                    (transport, k.pid, Proof { executable: k.executable.clone(), started: k.started.clone() })
                })
            }
            _ => None,
        };
        let ddi_plan = super::DdiPlan::for_version(&self.cfg, g.conn.info.as_ref().map_or(0, |i| i.major_version()));
        let Ok(lease) = self.cfg.maintenance_shared() else { return };
        let device_hold = g.conn.lease().map(crate::lease::Lease::hold);
        let wake = self.wake.clone();
        g.session.starting = Some(tokio::task::spawn_local(then_wake(wake, async move {
            let _lease = lease;
            let _device_hold = device_hold;
            if let Some((fast_transport, pid, proof)) = existing_adopt
                && let Ok((runner, client, _)) = WdaRunner::attach(fast_transport, ADOPT_TIMEOUT, None).await
            {
                return StartOutcome::Ready {
                    runner,
                    client: Box::new(client),
                    mounted: None,
                    detached: Detached::Adopted(pid),
                    proof: Box::new(proof),
                    tunnel: None,
                    ready_at: Instant::now(),
                };
            }
            // 手机重启后开发者镜像可能掉了；已挂载时只是一次查询。错误带上「是不是挂载这一步」。
            // 镜像好了再在同一条隧道上处理后台 WDA（见 prepare_detached）
            let ddi = async {
                let mut tunnel = device.open_tunnel().await.map_err(|e| (e, false))?;
                let mounted = ensure_ddi(&device, &mut tunnel, &ddi_plan).await?;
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
                Err((e, mount_failed)) => return StartOutcome::Ddi { error: e, mount_failed },
            };
            let (prepared, proof, log) = match prepare_detached(
                &device,
                &mut tunnel,
                known,
                transport.bind_address(),
                &bundle,
            )
            .await
            {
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
                    return StartOutcome::Wda(WdaError::StartFailed(ictl_l10n::textf!(
                        "后台启动 WDA 失败：{e}",
                        "Launching WDA in the background failed: {e}"
                    )));
                }
            };
            // over Wi-Fi WDA is reached through this tunnel: it stays open while WDA is used
            let tunnel = match device.link() {
                ictl_device::Link::Wifi => Some(Box::new(tunnel)),
                ictl_device::Link::Usb => {
                    tunnel.close().await;
                    None
                }
            };
            let (timeout, log, pid) = match prepared {
                Detached::Adopted(_) => (ADOPT_TIMEOUT, None, None),
                Detached::Launched(pid) => (start_timeout, log, Some(pid)),
            };
            match WdaRunner::attach_for_pid(transport, timeout, log, pid).await {
                Ok((runner, client, _)) => StartOutcome::Ready {
                    runner,
                    client: Box::new(client),
                    mounted,
                    detached: prepared,
                    proof: Box::new(proof),
                    tunnel,
                    ready_at: Instant::now(),
                },
                Err(e) => {
                    if let Some(t) = tunnel {
                        t.close().await;
                    }
                    // still waiting for the passcode; this launch just didn't bring the prompt up: try again soon
                    let error = match e {
                        WdaError::NotReadyInTime(_) if waiting_pin => WdaError::NeedsAutomationPin,
                        other => other,
                    };
                    StartOutcome::Wda(error)
                }
            }
        })));
    }

    /// 后台启动做完了就收结果
    pub(super) async fn poll_start(self: &Arc<Self>, g: &mut Inner) {
        if !g.session.starting.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let h = g.session.starting.take().expect("刚检查过");
        let outcome = h.await.unwrap_or_else(|e| {
            StartOutcome::Wda(WdaError::StartFailed(ictl_l10n::textf!("启动任务异常：{e}", "Start task failed: {e}")))
        });
        // 后台启动被拒绝和 XCTest 会话启动被拒绝（unexpected response）走同一条路：记失败，查证书
        match outcome {
            StartOutcome::Ready { runner, mut client, mounted, detached, proof, tunnel, ready_at } => {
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
                    close_tunnel_only(g).await;
                    g.session.tunnel = Some(*tunnel);
                } else if g.conn.device().is_some_and(|d| d.link() == ictl_device::Link::Wifi)
                    && !g
                        .session
                        .tunnel
                        .as_ref()
                        .is_some_and(|t| t.server_address() == client.transport().bind_address())
                {
                    // Fast adopt reused `g.session.tunnel`, which was closed or replaced before `poll_start` ran:
                    // discard the orphaned client and let the next supervision round start cleanly.
                    tracing::info!("discarding fast-adopted Wi-Fi WDA client because the existing tunnel changed");
                    self.wake.notify_one();
                    return;
                }
                if let Some(key) = g.conn.device().map(|d| d.udid.clone()) {
                    let transport = client.transport().clone();
                    self.record_adopt(g, &key, detached.pid(), transport.bind_address(), *proof);
                    self.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
                        udid: key,
                        transport,
                        usb_mux_generation: g
                            .conn
                            .device()
                            .filter(|d| d.link() == ictl_device::Link::Usb)
                            .map(|_| g.conn.usb_mux_generation),
                    }));
                }
                g.dev.ddi_failures = 0;
                g.session.runner = Some(runner);
                // the live viewer's picture at 60 fps, so it follows the pointer (see `WdaClient::fast_stream`)
                client.fast_stream();
                g.session.wda = Some(*client);
                g.session.wda_attached_at = Some(ready_at);
                // 状态在下面 online() 的健康检查里变成 Ready（1 秒内复用刚通过的 /status）
            }
            StartOutcome::NeedsUnlock => {
                // 不退避的话，紧接着的 online() 会立刻重新启动，状态被改回「正在启动」，用户看不到要解锁
                g.session.backoff.retry_after(Instant::now(), crate::machine::UNLOCK_RETRY);
                self.set_state(g, DeviceState::NeedsUnlock);
            }
            StartOutcome::Ddi { error: e, mount_failed } => {
                // 只有挂载失败才可能是缓存坏了；ICTL_DDI_DIR 是用户自己的文件，从不删
                if self.prepare_failed(g, &e, mount_failed) {
                    return;
                }
                self.set_state(
                    g,
                    DeviceState::WdaStarting {
                        last_error: Some(ictl_l10n::trf!("开发者镜像：{e}", "Developer disk image: {e}")),
                    },
                );
            }
            StartOutcome::Wda(WdaError::NeedsAutomationPin) => {
                g.session.backoff.waiting_for_pin(Instant::now());
                self.set_state(g, DeviceState::NeedsAutomationPin);
                self.notify(g, Event::NeedsAutomationPin);
            }
            failed @ (StartOutcome::Wda(_) | StartOutcome::Refused(_)) => {
                // 后台启动被拒绝和 XCTest 会话启动被拒绝（unexpected response）走同一条路：记失败，查证书
                let (e, refused_in_background) = match failed {
                    StartOutcome::Refused(m) => (WdaError::StartFailed(m.into()), true),
                    StartOutcome::Wda(error) => (error, false),
                    _ => unreachable!("上面只匹配了这两种"),
                };
                g.session.backoff.failed(Instant::now());
                // 接上的后台 WDA 没应答：忘掉它，下一次重新后台启动（会先结束它）
                self.forget_detached_here(g);
                // StartFailed 自己就以「WDA 启动失败：」开头，日志和状态里再加一遍就重复了
                let e = match e {
                    WdaError::StartFailed(m) | WdaError::NotReadyInTime(m) => m.to_string(),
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
}

/// What proves a background WDA is the process recorded: its executable and when it started, as the phone lists them
/// (a pid alone may be another process's once the phone restarted, see [`crate::adopt::Record::proves`])
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Proof {
    pub executable: Option<String>,
    pub started: Option<String>,
}

/// I/O operations used by [`prepare_detached_with`], factored out so the adopt/launch ordering invariants (especially
/// skipping `open_log` on adopt and completing `open_log` strictly before launching) are verified by unit tests.
trait PrepareOps {
    type Log;
    async fn processes(&mut self) -> Result<Vec<(u64, String)>, DeviceError>;
    async fn process_start(&mut self, pid: u64) -> Option<String>;
    async fn open_log(&mut self) -> Option<Self::Log>;
    async fn launch_with_start(
        &mut self,
        bundle: &str,
        env: &[(&str, &str)],
    ) -> Result<(u64, Option<String>), DeviceError>;
}

struct RealPrepareOps<'a> {
    device: &'a Device,
    tunnel: &'a mut Tunnel,
}

impl PrepareOps for RealPrepareOps<'_> {
    type Log = LogStream;

    async fn processes(&mut self) -> Result<Vec<(u64, String)>, DeviceError> {
        self.tunnel.processes().await
    }

    async fn process_start(&mut self, pid: u64) -> Option<String> {
        self.tunnel.process_starts().await.ok().and_then(|s| s.get(&pid).cloned())
    }

    async fn open_log(&mut self) -> Option<Self::Log> {
        open_log(self.device).await
    }

    async fn launch_with_start(
        &mut self,
        bundle: &str,
        env: &[(&str, &str)],
    ) -> Result<(u64, Option<String>), DeviceError> {
        self.tunnel.launch_in_background_with_start(bundle, env).await
    }
}

async fn prepare_detached_with<O: PrepareOps>(
    ops: &mut O,
    known: Option<crate::adopt::Record>,
    address: std::net::IpAddr,
    bundle: &str,
) -> Result<(Detached, Proof, Option<O::Log>), DeviceError> {
    if let Some(r) = known.filter(|r| listens_on(r, address)) {
        let procs = ops.processes().await?;
        let executable = detached::executable_of(&procs, r.pid).filter(|e| !e.is_empty());
        if executable.is_some() && executable == r.executable {
            let started = ops.process_start(r.pid).await;
            if r.proves(r.pid, executable.as_deref(), started.as_deref()) {
                return Ok((Detached::Adopted(r.pid), Proof { executable, started }, None));
            }
        }
    }
    // Fresh launch: MUST finish opening syslog BEFORE launching WDA (never concurrently) so early `testmanagerd`
    // "Enable UI Automation" passcode prompt logs are never missed.
    let log = ops.open_log().await;
    let addr = address.to_string();
    let (pid, started) = ops.launch_with_start(bundle, &ictl_wda::runner::launch_env(&addr)).await?;
    let procs = ops.processes().await.unwrap_or_default();
    // a path the phone doesn't give is no proof of which process it is: recorded as none
    let executable = detached::executable_of(&procs, pid).filter(|e| !e.is_empty());
    Ok((Detached::Launched(pid), Proof { executable, started }, log))
}

/// 在挂镜像的隧道上准备 WDA：`known`（这台设备上的接管记录）那个进程还是它（进程号、可执行文件和启动时间都对上），
/// 而且听的正是这次要连的地址（`address`：经 USB 是回环，经 Wi-Fi 是这条隧道里手机一侧的地址），就直接接上（跳过
/// `open_log`）；否则先打开系统日志流，再在单条 DVT 连接上后台启动并取启动时间（先结束已在运行的 WDA，包括旧版本
/// 用 XCTest 会话启动的、换线前启动的）。连同这个进程的创建身份一起返回，记进接管记录作证明（[`crate::adopt`]）
async fn prepare_detached(
    device: &Device,
    t: &mut Tunnel,
    known: Option<crate::adopt::Record>,
    address: std::net::IpAddr,
    bundle: &str,
) -> Result<(Detached, Proof, Option<LogStream>), DeviceError> {
    let mut ops = RealPrepareOps { device, tunnel: t };
    prepare_detached_with(&mut ops, known, address, bundle).await
}

/// Whether the recorded WDA can be reached where it is to be now: one launched over USB listens on the phone's
/// loopback, which a tunnel doesn't reach; one launched over Wi-Fi on an earlier tunnel's address, which usbmuxd (and
/// maybe a new tunnel) doesn't. Either way it is launched again, on the right address
fn listens_on(r: &crate::adopt::Record, address: std::net::IpAddr) -> bool {
    r.address() == Some(address)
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
mod tests {
    use super::*;

    fn record(loopback: bool, tunnel_address: Option<&str>) -> crate::adopt::Record {
        crate::adopt::Record {
            pid: 42,
            bundle: "example.wda".into(),
            team: None,
            executable: Some("/app/WebDriverAgentRunner-Runner".into()),
            started: Some("786000000.5".into()),
            loopback,
            tunnel_address: tunnel_address.map(|a| a.parse().unwrap()),
            owner_id: "default".into(),
            generation: 1,
            cleanup_pending: false,
            legacy_pid_only: false,
        }
    }

    /// A WDA is attached to again only where it listens: one launched over USB (loopback) isn't over Wi-Fi, one
    /// launched over Wi-Fi isn't over USB nor through a tunnel with another address. Then it is launched anew there
    #[test]
    fn a_background_wda_is_attached_to_again_only_where_it_listens() {
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let tunnel: std::net::IpAddr = "fd35:a1::1".parse().unwrap();
        let usb = record(true, None);
        assert!(listens_on(&usb, lo));
        assert!(!listens_on(&usb, tunnel));
        let wireless = record(false, Some("fd35:a1::1"));
        assert!(listens_on(&wireless, tunnel));
        assert!(!listens_on(&wireless, lo));
        assert!(!listens_on(&wireless, "fd35:b2::1".parse().unwrap()), "a new tunnel with another address");
        // an older version's, on every interface: never
        assert!(!listens_on(&record(false, None), lo));
    }

    /// The default instance eagerly moves an older state.json record over at startup with what it listens on,
    /// marking it `legacy_pid_only = true` (not adoptable without creation identity) and cleaning state.json.
    #[tokio::test]
    async fn a_wireless_record_in_state_json_keeps_its_address_when_moved_over() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::write(
            dir.join("state.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "wda_bundle": "example.wda",
                "detached_wdas": { "TEST": 42 },
                "tunnel_wdas": { "TEST": [42, "fd35:a1::1"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let daemon = crate::core::tests::TestDaemon::from_parts(Daemon::new(crate::Config::for_test(&dir)), tmp);
        // moved over without its creation identity: known, but not attached to (launched anew)
        assert_eq!(daemon.adoptable("TEST", "example.wda"), None);
        let moved = crate::adopt::read(&daemon.cfg.adopt_dir(), "TEST").unwrap().unwrap();
        assert_eq!(moved.address(), Some("fd35:a1::1".parse().unwrap()));
        assert!(!moved.loopback);
        assert!(moved.legacy_pid_only);
        assert!(moved.executable.is_none() && moved.started.is_none());
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(saved.get("detached_wdas").is_none() && saved.get("tunnel_wdas").is_none(), "{saved}");
    }

    #[tokio::test]
    async fn record_adopt_skips_legacy_state_when_primary_write_fails() {
        let daemon = crate::core::tests::test_daemon("wda-adopt-write-fail");
        let mut inner = daemon.inner.lock().await;
        inner.persisted.wda_bundle = Some("example.wda".into());
        // Place a plain file where `adopt_dir()` expects a directory so `adopt::write` fails.
        std::fs::write(daemon.cfg.adopt_dir(), b"not a directory").unwrap();
        daemon.record_adopt(
            &inner,
            "TEST-UDID",
            777,
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            Proof::default(),
        );
        let encoded = serde_json::to_value(&inner.persisted).unwrap();
        for key in ["detached_wda", "detached_wdas", "loopback_wdas", "tunnel_wdas"] {
            assert!(encoded.get(key).is_none(), "state.json must not carry `{key}` after record_adopt: {encoded}");
        }
        assert!(!daemon.cfg.state_file().exists(), "record_adopt must never write state.json");
        drop(inner);
    }

    struct MockPrepareOps {
        events: Vec<&'static str>,
        procs_queue: std::collections::VecDeque<Result<Vec<(u64, String)>, DeviceError>>,
        start_time: Option<String>,
        launch_result: Option<Result<(u64, Option<String>), DeviceError>>,
        launched_use_ip: Option<String>,
    }

    impl PrepareOps for MockPrepareOps {
        type Log = &'static str;

        async fn processes(&mut self) -> Result<Vec<(u64, String)>, DeviceError> {
            self.events.push("processes");
            self.procs_queue.pop_front().unwrap_or(Ok(Vec::new()))
        }

        async fn process_start(&mut self, _pid: u64) -> Option<String> {
            self.events.push("process_start");
            self.start_time.clone()
        }

        async fn open_log(&mut self) -> Option<Self::Log> {
            self.events.push("open_log");
            Some("log-stream")
        }

        async fn launch_with_start(
            &mut self,
            _bundle: &str,
            env: &[(&str, &str)],
        ) -> Result<(u64, Option<String>), DeviceError> {
            self.events.push("launch_with_start");
            self.launched_use_ip = env.iter().find(|(k, _)| *k == "USE_IP").map(|(_, v)| (*v).to_owned());
            self.launch_result.take().unwrap_or(Ok((99, Some("900.0".into()))))
        }
    }

    #[tokio::test]
    async fn prepare_detached_defers_open_log_and_skips_redundant_rpcs() {
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let wifi: std::net::IpAddr = "fd35:a1::1".parse().unwrap();
        let exe = "/app/WebDriverAgentRunner-Runner".to_owned();

        // 1. Adopt hit: skips `open_log` and `launch_with_start` completely.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(42, exe.clone())])].into(),
                start_time: Some("786000000.5".into()),
                launch_result: None,
                launched_use_ip: None,
            };
            let (det, proof, log) =
                prepare_detached_with(&mut ops, Some(record(true, None)), lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Adopted(42));
            assert_eq!(proof, Proof { executable: Some(exe.clone()), started: Some("786000000.5".into()) });
            assert!(log.is_none(), "adopted WDA must not open syslog");
            assert_eq!(ops.events, vec!["processes", "process_start"]);
        }

        // 2. `known == None`: skips pre-launch `processes`/`process_start`, opens syslog STRICTLY before launch,
        //    then reads `processes` once for the launched PID's executable.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(99, exe.clone())])].into(),
                start_time: None,
                launch_result: Some(Ok((99, Some("900.25".into())))),
                launched_use_ip: None,
            };
            let (det, proof, log) = prepare_detached_with(&mut ops, None, lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(99));
            assert_eq!(proof, Proof { executable: Some(exe.clone()), started: Some("900.25".into()) });
            assert_eq!(log, Some("log-stream"));
            assert_eq!(ops.launched_use_ip.as_deref(), Some("127.0.0.1"));
            assert_eq!(ops.events, vec!["open_log", "launch_with_start", "processes"]);
        }

        // 3. Address mismatch (USB record over Wi-Fi): skips pre-launch `processes`/`process_start`, opens syslog before launch.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(100, exe.clone())])].into(),
                start_time: Some("786000000.5".into()),
                launch_result: Some(Ok((100, Some("901.0".into())))),
                launched_use_ip: None,
            };
            let (det, proof, log) =
                prepare_detached_with(&mut ops, Some(record(true, None)), wifi, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(100));
            assert_eq!(proof.started.as_deref(), Some("901.0"));
            assert_eq!(log, Some("log-stream"));
            assert_eq!(ops.launched_use_ip.as_deref(), Some("fd35:a1::1"));
            assert_eq!(ops.events, vec!["open_log", "launch_with_start", "processes"]);
        }

        // 4. Stale PID (not in `processes`): skips unnecessary pre-launch `process_start`, opens syslog BEFORE launch.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(7, "/other".into())]), Ok(vec![(101, exe.clone())])].into(),
                start_time: Some("786000000.5".into()),
                launch_result: Some(Ok((101, Some("902.0".into())))),
                launched_use_ip: None,
            };
            let (det, proof, log) =
                prepare_detached_with(&mut ops, Some(record(true, None)), lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(101));
            assert_eq!(proof, Proof { executable: Some(exe.clone()), started: Some("902.0".into()) });
            assert_eq!(log, Some("log-stream"));
            assert_eq!(ops.events, vec!["processes", "open_log", "launch_with_start", "processes"]);
        }

        // 5. Same PID & executable, different `started` (reused PID): rejects adopt, opens syslog BEFORE launch.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(42, exe.clone())]), Ok(vec![(102, exe.clone())])].into(),
                start_time: Some("999999999.0".into()),
                launch_result: Some(Ok((102, None))),
                launched_use_ip: None,
            };
            let (det, proof, log) =
                prepare_detached_with(&mut ops, Some(record(true, None)), lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(102));
            // Best-effort DVT deviceinfo returning `None` still preserves the succeeded launch and executable.
            assert_eq!(proof, Proof { executable: Some(exe.clone()), started: None });
            assert_eq!(log, Some("log-stream"));
            assert_eq!(ops.events, vec!["processes", "process_start", "open_log", "launch_with_start", "processes"]);
        }

        // 6. Launch refused: propagates error immediately after `open_log` + `launch_with_start` without post-launch `processes`.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: Default::default(),
                start_time: None,
                launch_result: Some(Err(DeviceError::LaunchRefused("untrusted".into()))),
                launched_use_ip: None,
            };
            let err = prepare_detached_with(&mut ops, None, lo, "example.wda").await.unwrap_err();
            assert!(matches!(err, DeviceError::LaunchRefused(_)));
            assert_eq!(ops.events, vec!["open_log", "launch_with_start"]);
        }

        // 7. Known record matches address, but pre-launch `processes()` fails: MUST return `Err` and MUST NOT call
        //    `open_log` or `launch_with_start` (otherwise a transient RPC error would kill a healthy WDA).
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Err(DeviceError::Idevice("appservice transient error".into()))].into(),
                start_time: None,
                launch_result: Some(Ok((103, Some("903.0".into())))),
                launched_use_ip: None,
            };
            let err = prepare_detached_with(&mut ops, Some(record(true, None)), lo, "example.wda").await.unwrap_err();
            assert!(matches!(err, DeviceError::Idevice(_)));
            assert_eq!(ops.events, vec!["processes"]);
        }

        // 8. Launch succeeds, then post-launch `processes()` fails: MUST STILL return `Detached::Launched` with
        //    `executable: None` and the `started` timestamp intact.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Err(DeviceError::Idevice("post-launch list failed".into()))].into(),
                start_time: None,
                launch_result: Some(Ok((104, Some("904.0".into())))),
                launched_use_ip: None,
            };
            let (det, proof, log) = prepare_detached_with(&mut ops, None, lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(104));
            assert_eq!(proof, Proof { executable: None, started: Some("904.0".into()) });
            assert_eq!(log, Some("log-stream"));
            assert_eq!(ops.events, vec!["open_log", "launch_with_start", "processes"]);
        }

        // 9. Launch succeeds, then the phone lists the new pid without its path: an empty path proves nothing, so
        //    it is not recorded as the process's creation identity.
        {
            let mut ops = MockPrepareOps {
                events: Vec::new(),
                procs_queue: [Ok(vec![(105, String::new())])].into(),
                start_time: None,
                launch_result: Some(Ok((105, Some("905.0".into())))),
                launched_use_ip: None,
            };
            let (det, proof, _) = prepare_detached_with(&mut ops, None, lo, "example.wda").await.unwrap();
            assert_eq!(det, Detached::Launched(105));
            assert_eq!(proof, Proof { executable: None, started: Some("905.0".into()) });
        }
    }
}
