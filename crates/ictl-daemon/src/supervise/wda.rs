//! WebDriverAgent background launch, stall detection, recovery, and device log streaming.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ictl_device::{Device, DeviceError, Link, LogStream, Tunnel};
use ictl_wda::{WdaClient, WdaError, WdaRunner, http::DeviceTransport};

use crate::core::{Daemon, DeviceProfile, Inner, drop_tunnel};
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
        tunnel: Option<Box<Tunnel>>,
        verified_executable: Option<String>,
        proof: Box<Proof>,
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

impl Daemon {
    /// 按客户端记录的连续无应答或长请求后的失败短探测判断是否需恢复。
    /// 尚未判定时再探测一次；正常回答或远端错误都表明仍有响应，会清零计数。
    pub(super) async fn xctest_stalled(&self, g: &mut Inner) -> bool {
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
    pub(super) fn forget_detached_here(&self, g: &mut Inner) {
        let Some(udid) = g.device.as_ref().map(|d| d.udid.clone()) else { return };
        self.forget_detached_for(g, &udid);
    }

    /// Called only with the device lease, including the pass held by a re-sign installation.
    pub(super) fn forget_detached_for(&self, g: &mut Inner, udid: &str) {
        if let Err(e) = crate::adopt::remove(&self.cfg.adopt_dir(), udid) {
            tracing::warn!("removing the background WDA record of {udid} failed: {e}");
        }
        if g.persisted.forget_detached(udid, None) {
            g.persisted.save(&self.cfg.state_file());
        }
    }

    /// The background WDA on `udid` that may be attached to (docs/dev/multi-instance-plan.md 4.6): the shared record's
    /// process, launched as this version does, of the bundle this instance uses, not to be ended (an explicit stop
    /// that failed, or an intent of another instance that still matches). An older version's record in state.json is
    /// moved over first, when the device has no newer one. `None`: launched anew, which ends whatever runs
    fn adoptable(&self, g: &mut Inner, udid: &str, bundle: &str) -> Option<crate::adopt::Record> {
        use crate::adopt::{self, Record};
        let dir = self.cfg.adopt_dir();
        let mut record = adopt::read(&dir, udid).unwrap_or_else(|e| {
            tracing::warn!("reading the background WDA record of {udid} failed: {e}");
            None
        });
        if self.cfg.instance.is_none()
            && record.is_none()
            && let Some((pid, address)) = g.persisted.detached_binding(udid)
        {
            let old = Record {
                pid,
                bundle: bundle.to_owned(),
                team: g.persisted.team_id.clone(),
                executable: None,
                started: None,
                loopback: address == IpAddr::V4(Ipv4Addr::LOCALHOST),
                tunnel_address: (address != IpAddr::V4(Ipv4Addr::LOCALHOST)).then_some(address),
                owner_id: self.cfg.instance_id.clone(),
                generation: 0,
                cleanup_pending: false,
            };
            record = adopt::write(&dir, udid, old).ok();
        }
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
        // listening on the phone's loopback only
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
        g.persisted.save(&self.cfg.state_file());
        self.log.log(&ictl_l10n::log_trf!(
            "接手这台设备上已装的 WDA（{}，本机账号签的），不用重新签名",
            "Took over the WDA installed on this device ({}, signed by this host's account), no signing needed",
            r.bundle
        ));
        Some(r.bundle)
    }

    /// The background WDA launched on or attached to on `udid`, recorded for whoever controls the device next. The
    /// default instance also writes it where 0.3.2 looks (state.json), so a downgrade still ends it
    fn record_adopt(&self, g: &mut Inner, udid: &str, pid: u64, address: IpAddr, proof: Proof) {
        let Some(bundle) = g.persisted.wda_bundle.clone() else { return };
        let r = crate::adopt::Record {
            pid,
            bundle,
            team: g.persisted.team_id.clone(),
            executable: proof.executable,
            started: proof.started,
            loopback: address == IpAddr::V4(Ipv4Addr::LOCALHOST),
            tunnel_address: (address != IpAddr::V4(Ipv4Addr::LOCALHOST)).then_some(address),
            owner_id: self.cfg.instance_id.clone(),
            generation: 0,
            cleanup_pending: false,
        };
        if let Err(e) = crate::adopt::write(&self.cfg.adopt_dir(), udid, r) {
            tracing::warn!("writing the background WDA record of {udid} failed: {e}");
        }
        if self.cfg.instance.is_none() && g.persisted.record_detached(udid, pid, address) {
            g.persisted.save(&self.cfg.state_file());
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
    pub(super) fn spawn_start(&self, g: &mut Inner, device: Device, bundle: String) {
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
        let known = self.adoptable(g, &device.udid, &bundle);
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
                                    // The selected bundle must still be installed at the verified path;
                                    // an old runner of a different bundle cannot vouch for this launch.
                                    if let Ok(apps) = device.list_apps(false).await
                                        && ictl_device::apps::bundle_of_process(&path, &apps).as_deref()
                                            == Some(bundle.as_str())
                                    {
                                        verified_executable = Some(path);
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tunnel.close().await;
                                    return StartOutcome::Wda {
                                        error: WdaError::StartFailed(e.to_string().into()),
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
                        return StartOutcome::Wda {
                            error: WdaError::StartFailed(e.to_string().into()),
                            verified: None,
                        };
                    }
                }
            }
            let log = open_log(&device).await;
            let (prepared, proof) = match prepare_detached(&mut tunnel, known, transport.bind_address(), &bundle).await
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
                    return StartOutcome::Wda {
                        error: WdaError::StartFailed(ictl_l10n::textf!(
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
                        proof: Box::new(proof),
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
    pub(super) async fn poll_start(self: &Arc<Self>, g: &mut Inner) {
        if !g.starting.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let h = g.starting.take().expect("刚检查过");
        let outcome = h.await.unwrap_or_else(|e| StartOutcome::Wda {
            error: WdaError::StartFailed(ictl_l10n::textf!("启动任务异常：{e}", "Start task failed: {e}")),
            verified: None,
        });
        // 后台启动被拒绝和 XCTest 会话启动被拒绝（unexpected response）走同一条路：记失败，查证书
        match outcome {
            StartOutcome::Ready { runner, mut client, mounted, detached, tunnel, verified_executable, proof } => {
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
                if let Some(key) = g.device.as_ref().map(|d| d.udid.clone()) {
                    let transport = client.transport();
                    if g.persisted.set_verified_wda(&key, verified_executable.map(|p| (detached.pid(), p))) {
                        g.persisted.save(&self.cfg.state_file());
                    }
                    self.record_adopt(g, &key, detached.pid(), transport.bind_address(), *proof);
                    self.mjpeg_route.send_replace(Some((key, transport.clone())));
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
                    StartOutcome::Refused(m) => (WdaError::StartFailed(m.into()), true, None),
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

/// `pid`'s proof as the phone gives it now
async fn proof_of(t: &mut Tunnel, procs: &[(u64, String)], pid: u64) -> Proof {
    let started = t.process_starts().await.ok().and_then(|s| s.get(&pid).cloned());
    Proof { executable: detached::executable_of(procs, pid), started }
}

/// 在挂镜像的隧道上准备 WDA：`known`（这台设备上的接管记录）那个进程还是它（进程号、可执行文件和启动时间都对上）就直接接上；
/// 否则在后台启动一个（会先结束已在运行的 WDA，包括旧版本用 XCTest 会话启动的）。连同这个进程的创建身份一起返回，记进接管记录
/// 作证明（[`crate::adopt`]）
async fn prepare_detached(
    t: &mut Tunnel,
    known: Option<crate::adopt::Record>,
    address: IpAddr,
    bundle: &str,
) -> Result<(Detached, Proof), DeviceError> {
    let procs = t.processes().await?;
    if let Some(r) = known.filter(|r| r.address() == Some(address))
        && detached::is_wda(&procs, r.pid)
    {
        let proof = proof_of(t, &procs, r.pid).await;
        if r.proves(r.pid, proof.executable.as_deref(), proof.started.as_deref()) {
            return Ok((Detached::Adopted(r.pid), proof));
        }
    }
    let pid = t.launch_in_background(bundle, &ictl_wda::runner::launch_env(&address.to_string())).await?;
    let procs = t.processes().await.unwrap_or_default();
    Ok((Detached::Launched(pid), proof_of(t, &procs, pid).await))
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
