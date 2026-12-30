//! Certificate self-healing, Apple ID session checks, and WDA signing / re-signing.

use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::core::{Daemon, DeviceProfile, Inner};
use crate::machine::DeviceState;
use crate::notify::Event;

/// 整个重签（登录会话、注册设备、签名、上传安装）的时限：苹果服务器或安装卡住时不能永远「正在重签」
const RESIGN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Apple ID 会话检查的时限（容得下 `ictl_sign::AccountDir::session` 最多 3 次尝试 + 退避）
const SESSION_CHECK_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// 会话检查遇到 Anisette / 网络瞬断或超时时的缩短复查间隔：不误发会话失效通知，较快重试确认
pub(crate) const SESSION_CHECK_TRANSIENT_RETRY: Duration = Duration::from_secs(60 * 60);

/// 拿到确定证书结论（证书健康无需重签，或已决定自动重签）后同一台设备的冷却时长：避免没信任开发者时反复联网查苹果接口或反复重签
pub(crate) const CERT_HEAL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// 联网查证书失败（返回 `None`，例如断网/Anisette 故障）时的缩短冷却：免得退避重试风暴反复打苹果接口，同时网络恢复后较快复查
pub(crate) const CERT_HEAL_RETRY_AFTER_UNKNOWN: Duration = Duration::from_secs(30 * 60);

/// RAII guard holding [`Daemon::resigning`] true while a background re-signing/install thread runs.
/// Moved into the blocking thread alongside the maintenance lease and admission pass so cancellation
/// of the caller future never clears the flag prematurely, while panics or normal completion always clear it.
pub(crate) struct ResignGuard(Arc<std::sync::atomic::AtomicBool>);

impl ResignGuard {
    pub(crate) fn acquire(flag: &Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire)
            .ok()
            .map(|_| Self(flag.clone()))
    }
}

impl Drop for ResignGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// RAII guard removing a device UDID from [`Daemon::cert_healing`] on every exit path (early return, cancel, or panic).
struct CertHealGuard {
    daemon: Arc<Daemon>,
    key: String,
}

impl Drop for CertHealGuard {
    fn drop(&mut self) {
        self.daemon.cert_healing.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.key);
    }
}

impl Daemon {
    /// 设备拒绝启动 WDA（只报 unexpected response）时，看是不是证书的问题，是就自动重签这台（见 `ictl_sign` 的模块说明）：
    /// 设备上的 WDA 不是本机的证书签的（别的机器、旧的数据目录签的，签它的证书多半被吊销了），或本机的证书已不在团队里
    /// （别处新建证书时把它吊销了）。都不是就多半是还没信任开发者，留给用户（状态里有提示）。
    /// 同一台拿到确定结论（证书健康或决定重签）后 [`CERT_HEAL_EVERY`] 内不再复查/重签；查不到时短冷却 [`CERT_HEAL_RETRY_AFTER_UNKNOWN`]
    pub(super) fn maybe_heal_certificate(self: &Arc<Self>, g: &mut Inner) {
        let Some(udid) = g.conn.device().map(|d| d.udid.clone()) else { return };
        if self.is_resigning() || g.persisted.wda_bundle.is_none() {
            return;
        }
        let key = udid.to_ascii_uppercase();
        if g.upkeep.cert_heals.get(&key).is_some_and(|&until| Instant::now() < until) {
            return;
        }
        if !self.cert_healing.lock().unwrap_or_else(|p| p.into_inner()).insert(key.clone()) {
            return;
        }
        let guard = CertHealGuard { daemon: self.clone(), key };
        // Managed in `bg` so shutdown aborts the outer check/wrapper cleanly (dropping `guard` outside the lock if
        // already cancelled); any inner `spawn_blocking` thread stays intentionally detached.
        self.bg.spawn_local_abort(self.clone().heal_certificate(udid, g.dev.foreign_wda, guard));
    }

    async fn heal_certificate(self: Arc<Self>, udid: String, foreign: Option<bool>, _guard: CertHealGuard) {
        let Ok(_lease) = self.cfg.maintenance_shared() else { return };
        if self.account().selected_email().await.is_err() {
            return;
        }
        let key = udid.to_ascii_uppercase();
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
                // Conclusive result: our signing certificate is still healthy (most likely developer trust is pending).
                // Record the full cooldown so repeated WDA startup retries do not hammer Apple's login/cert APIs.
                Some(true) => {
                    self.inner.lock().await.upkeep.cert_heals.insert(key, Instant::now() + CERT_HEAL_EVERY);
                    return;
                }
                // Check couldn't complete (offline / Anisette outage / no local key): record a shorter cooldown so
                // backoff retries don't storm Apple while still re-checking soon once connectivity returns.
                None => {
                    self.inner
                        .lock()
                        .await
                        .upkeep
                        .cert_heals
                        .insert(key, Instant::now() + CERT_HEAL_RETRY_AFTER_UNKNOWN);
                    return;
                }
            }
        };
        let endpoint = {
            let mut g = self.inner.lock().await;
            // 查证书期间切到了别的设备，或用户已经在重签了
            if !self.can_auto_resign(&g)
                || g.conn.device().map(|d| d.udid.as_str()) != Some(udid.as_str())
                || self.is_resigning()
            {
                return;
            }
            // Conclusive decision to re-sign: record the full 6-hour cooldown.
            g.upkeep.cert_heals.insert(key, Instant::now() + CERT_HEAL_EVERY);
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
            self.endpoint_id()
        };
        if let Err(e) = self.resign_now(true, Some(&udid), Some(&endpoint)).await {
            let mut g = self.inner.lock().await;
            self.notify(&mut g, Event::ResignFailed(e.to_string()));
        }
    }

    /// 联网查本机的签名证书还在不在团队里，记进 `own_cert`（doctor 显示）。登录不了、查不了返回 None
    async fn check_own_certificate(&self) -> Option<bool> {
        #[cfg(test)]
        {
            let hook = self.test_check_own_cert.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(hook) = hook {
                let listed = hook();
                if let Some(v) = listed {
                    self.inner.lock().await.upkeep.own_cert = Some((Instant::now(), v));
                }
                return listed;
            }
        }
        let account = self.account();
        // plume_core 的 future 不是 Send，放到阻塞线程里 block_on（同重签）；也不持锁
        // Shutdown policy: intentionally detached blocking thread (bounded by `SESSION_CHECK_TIMEOUT`; outer
        // `heal_certificate` wrapper aborts on shutdown without waiting on Apple API I/O).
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
                self.inner.lock().await.upkeep.own_cert = Some((Instant::now(), listed));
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

    /// The Apple ID session checked (and, while it is good, whether this machine's certificate is still in the
    /// team). `lead`, the leader's lock ([`super::session`]), goes into the blocking thread and comes back: a daemon
    /// stopping meanwhile ends without letting go of it before the check is done
    pub(super) async fn check_session_with(
        &self,
        lead: ictl_fs::FileLock,
    ) -> (SessionCheckOutcome, Option<ictl_fs::FileLock>) {
        let account = self.account();
        // plume_core 的 future 不是 Send，放到阻塞线程里 block_on（同重签）；也不持锁
        // 会话好的话顺便查本机的签名证书还在不在团队里（同一次登录）
        // Shutdown policy: intentionally detached blocking thread (keeps the leader `FileLock` until finished).
        let r = tokio::task::spawn_blocking(move || {
            let held = lead;
            let outcome = tokio::runtime::Handle::current().block_on(async move {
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
                classify_session_check_result(tokio::time::timeout(SESSION_CHECK_TIMEOUT, check).await)
            });
            (outcome, held)
        })
        .await;
        match r {
            Ok((outcome, held)) => (outcome, Some(held)),
            Err(e) => (
                SessionCheckOutcome::Transient(ictl_l10n::log_trf!(
                    "会话检查任务异常：{e}",
                    "Session check task failed: {e}"
                )),
                None,
            ),
        }
    }

    /// What a check found, logged (and notified, when `notify`: the notification was claimed, [`super::session`]).
    /// Returns when the next one is due, and whether this instance still leads
    pub(super) fn apply_session_check(
        &self,
        g: &mut Inner,
        outcome: SessionCheckOutcome,
        now: Instant,
        notify: bool,
    ) -> (Duration, bool) {
        let every = self.cfg.session_check;
        let schedule = outcome.schedule(every);
        match outcome {
            SessionCheckOutcome::Ok(listed) => {
                g.upkeep.dedup.clear("session");
                if let Some(l) = listed {
                    g.upkeep.own_cert = Some((now, l));
                    if !l {
                        self.log.log(ictl_l10n::log_tr!(
                            "本机的签名证书已不在 Apple ID 的团队里（别处新建证书时把它吊销了）：用它签的 WDA 起不来，会自动重签",
                            "This machine's signing certificate is no longer in the Apple ID's team (revoked when a certificate was created elsewhere): WDA signed with it won't start and gets re-signed automatically"
                        ));
                    }
                }
            }
            SessionCheckOutcome::NotLoggedIn => {}
            SessionCheckOutcome::Transient(e) => {
                let retry = every.min(SESSION_CHECK_TRANSIENT_RETRY);
                let mins = (retry.as_secs() / 60).max(1);
                self.log.log(&ictl_l10n::log_trf!(
                    "Apple ID 会话检查遇到临时网络/Anisette 故障，{mins} 分钟后重试（暂不视为会话失效）：{e}",
                    "Apple ID session check hit a transient network/Anisette failure; retrying in {mins} min (not treating the session as expired): {e}"
                ));
            }
            // this instance may not use the session as configured: another one that may takes over
            SessionCheckOutcome::Misconfigured(e) => {
                self.log.log(&ictl_l10n::log_trf!(
                    "Apple ID 会话检查没有执行：{e}",
                    "The Apple ID session check wasn't run: {e}"
                ));
            }
            SessionCheckOutcome::Expired(e) => {
                self.log.log(&ictl_l10n::log_trf!(
                    "Apple ID 会话检查失败：{e}",
                    "Checking the Apple ID session failed: {e}"
                ));
                if notify {
                    self.notify(g, Event::SessionExpired(e));
                }
            }
        }
        schedule
    }

    /// 检查描述文件并按需重签（`force` 立即重签）。分三段：持锁取参数 → 不持锁签名、安装（几十秒）→ 持锁写结果。
    /// `expect`: the device the caller means (the request's `expect_udid`, taken off it into [`crate::core::CallCtx`]
    /// before the request is read): another one being controlled refuses before anything is registered or signed
    pub(crate) async fn resign_now(
        self: &Arc<Self>,
        force: bool,
        expect: Option<&str>,
        endpoint: Option<&str>,
    ) -> crate::error::Result<String> {
        match self.resign_inner(force, expect, endpoint, None).await {
            Ok(msg) => Ok(msg),
            Err(ResignFailure::Error(e)) => Err(e),
            Err(ResignFailure::Refused(r)) => match r {
                crate::protocol::Response::Error { message, .. } => Err(message.into()),
                _ => Err("refused".into()),
            },
        }
    }

    /// Request-dispatched re-sign (`Lane::Resign`): acquires `Inner` through [`Self::lock_admitted`] and re-checks task
    /// admission after any async profile lookup before registering/signing/installing on the phone.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resign_admitted(
        self: &Arc<Self>,
        force: bool,
        expect: Option<&str>,
        endpoint: Option<&str>,
        req: &crate::protocol::Request,
        permit: &ictl_tasks::TaskPermit,
        control_mode: Option<crate::protocol::ControlMode>,
        queued_at: &mut Instant,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> crate::protocol::Response {
        match self.resign_inner(force, expect, endpoint, Some((req, permit, control_mode, queued_at, gone))).await {
            Ok(msg) => crate::protocol::Response::text(msg),
            Err(ResignFailure::Error(e)) => crate::protocol::Response::error(e),
            Err(ResignFailure::Refused(r)) => r,
        }
    }

    #[allow(clippy::type_complexity)]
    async fn resign_inner(
        self: &Arc<Self>,
        force: bool,
        expect: Option<&str>,
        endpoint: Option<&str>,
        mut gate: Option<(
            &crate::protocol::Request,
            &ictl_tasks::TaskPermit,
            Option<crate::protocol::ControlMode>,
            &mut Instant,
            &mut Option<tokio::sync::oneshot::Receiver<()>>,
        )>,
    ) -> Result<String, ResignFailure> {
        let maintenance = self.cfg.maintenance_shared().map_err(|e| ResignFailure::Error(e.into()))?;
        let (device, name, pass, resign_guard) = loop {
            let mut g = match &mut gate {
                Some((req, admission, control_mode, queued_at, gone)) => {
                    let g = self
                        .lock_admitted(&self.inner, req, admission.queue_check(), queued_at, gone, true)
                        .await
                        .map_err(|r| {
                            ResignFailure::Refused(r.with_failure(
                                crate::protocol::Delivery::NotSent,
                                crate::protocol::FailureStage::Preflight,
                            ))
                        })?;
                    if let Err(r) = crate::mode::recheck_mode_for_admitted(admission.queue_check(), *control_mode, req)
                    {
                        return Err(ResignFailure::Refused(r));
                    }
                    g
                }
                None => self.inner.lock().await,
            };
            // A scheduled check may have queued on USB and resumed after an unplug or a device switch.
            if !force && !self.can_auto_resign(&g) {
                return Ok(ictl_l10n::tr!("无需自动重签", "No automatic re-sign needed").into());
            }
            self.gate.check_open().map_err(|e| ResignFailure::Error(e.into()))?;
            self.route_valid(&g).map_err(|e| ResignFailure::Error(e.into()))?;
            self.check_endpoint(&g, endpoint).map_err(|e| ResignFailure::Error(e.into()))?;
            if g.conn.missing.is_some() || g.conn.device().is_some_and(ictl_device::Device::identity_failed) {
                return Err(ResignFailure::Error(
                    ictl_l10n::tr!("设备连接尚未就绪", "The device connection is not ready").into(),
                ));
            }
            // 看这台手机上装的那份，不看最近一次签名：给别的手机签过之后，这台装的还是更早签的、更早到期
            if !force && g.persisted.wda_bundle.is_some() {
                self.refresh_device_profile(&mut g).await;
                if let Some((req, admission, control_mode, queued_at, gone)) = &mut gate {
                    match self.preflight_task_check(req, admission.queue_check(), gone) {
                        crate::core::TaskCheck::Admitted => {
                            if let Err(r) =
                                crate::mode::recheck_mode_for_admitted(admission.queue_check(), *control_mode, req)
                            {
                                return Err(ResignFailure::Refused(r));
                            }
                        }
                        crate::core::TaskCheck::Refused(r) => return Err(ResignFailure::Refused(r)),
                        crate::core::TaskCheck::Retry => {
                            drop(g);
                            continue;
                        }
                        crate::core::TaskCheck::Wait(t) => {
                            drop(g);
                            t.wait_running(gone).await.map_err(|r| {
                                ResignFailure::Refused(r.with_failure(
                                    crate::protocol::Delivery::NotSent,
                                    crate::protocol::FailureStage::Preflight,
                                ))
                            })?;
                            **queued_at = Instant::now();
                            continue;
                        }
                    }
                }
                if g.dev.device_profile == DeviceProfile::Missing {
                    // 自动重签不替没装过的手机注册设备（占 Apple ID 的设备名额），交给用户决定
                    return Ok(
                        ictl_l10n::tr!("这台手机上没有装当前 Apple ID 签的 WDA,不自动重签;要装就运行 iphone-control setup", "No WDA signed by the current Apple ID on this phone, not re-signing automatically; run iphone-control setup to install it").into()
                    );
                }
                if let Some(left) = g.dev.device_profile.left_with_fallback(g.persisted.profile_expires)
                    && left > self.cfg.resign_min
                {
                    return Ok(ictl_l10n::trf!(
                        "描述文件还剩 {} 小时,无需重签",
                        "{} hours left on the provisioning profile, no need to re-sign",
                        left.as_secs() / 3600
                    ));
                }
            }
            if self.is_resigning() {
                return Ok(ictl_l10n::tr!(
                    "正在重签,稍后用 iphone-control status 查看结果",
                    "Re-signing, check the result later with iphone-control status"
                )
                .into());
            }
            let device = g
                .conn
                .device()
                .cloned()
                .ok_or_else(|| ResignFailure::Error(ictl_l10n::tr!("手机未连接", "Phone not connected").into()))?;
            if let Some(want) = expect
                && !want.eq_ignore_ascii_case(&device.udid)
            {
                return Err(ResignFailure::Error(
                    ictl_l10n::trf!(
                        "正在控制的是 {}，不是要签名的 {want}，没有签名",
                        "The device being controlled is {}, not {want} to be signed; nothing was signed",
                        device.udid
                    )
                    .into(),
                ));
            }
            // held until the result is written: a switch doesn't wait for a re-signing, it is refused meanwhile
            let pass =
                self.gate.admit(Some(crate::admission::Long::Resign)).map_err(|e| ResignFailure::Error(e.into()))?;
            let Some(resign_guard) = ResignGuard::acquire(&self.resigning) else {
                return Ok(ictl_l10n::tr!(
                    "正在重签,稍后用 iphone-control status 查看结果",
                    "Re-signing, check the result later with iphone-control status"
                )
                .into());
            };
            let name = g
                .conn
                .info
                .as_ref()
                .map(|i| i.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "iphone-control".into());
            self.log.log(ictl_l10n::log_tr!("开始重签", "Re-signing started"));
            break (device, name, pass, resign_guard);
        };
        let resign_device = device.clone();
        let resign_timeout =
            if device.link() == ictl_device::Link::Wifi { Duration::from_secs(30 * 60) } else { RESIGN_TIMEOUT };
        let signed_udid = device.udid.clone();
        let account = self.account();
        let (wda_dir, signed_path) = (self.cfg.wda_dir(), self.cfg.wda_signed());
        let (unsigned, use_cache) = self.cfg.unsigned_wda_source();
        if use_cache && !unsigned.is_file() {
            self.log.log(&ictl_l10n::log_trf!(
                "还没有未签名的 WDA 包，先下载 {}",
                "No unsigned WDA package yet, downloading {} first",
                crate::wda_pkg::WDA_VERSION
            ));
        }
        // plume_core 的签名 future 不是 Send（持有 &mut dyn FnMut 和非 Send 的私钥），放到阻塞线程里 block_on；
        // 错误用 Text 保留双语：日志和落盘按守护进程自己的语言，返回给调用方再按请求语言，不会互相串味
        // Shutdown policy: intentionally detached blocking thread. The maintenance lease, the pass (with the device's
        // lease it holds), and the RAII resign guard move into the blocking thread and come back with its result:
        // should this future be dropped (the caller gone, the daemon stopping) or the thread panic, they are released
        // only once the thread is done with the device (paired with `std::mem::forget(lease)` in `Daemon::shutdown`).
        let joined = tokio::task::spawn_blocking(move || {
            let held = (maintenance, pass, resign_guard);
            let r = tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout(resign_timeout, async move {
                    if use_cache {
                        crate::wda_pkg::ensure(&unsigned).await?;
                    }
                    let session = account.session().await.map_err(|e| ictl_l10n::Text::of(&e))?;
                    session.ensure_device(&device.udid, &name).await.map_err(|e| ictl_l10n::Text::of(&e))?;
                    std::fs::create_dir_all(&wda_dir).map_err(|e| ictl_l10n::Text::from(e.to_string()))?;
                    let tmp = wda_dir.join("WDA-signing.ipa");
                    let signed =
                        session.sign_ipa(&unsigned, &tmp, &device.udid).await.map_err(|e| ictl_l10n::Text::of(&e))?;
                    device.install(&tmp).await.map_err(|e| {
                        ictl_l10n::textf!(
                            "安装到手机失败(手机锁屏?)：{e}",
                            "Installing on the phone failed (phone locked?): {e}"
                        )
                    })?;
                    std::fs::rename(&tmp, &signed_path).map_err(|e| ictl_l10n::Text::from(e.to_string()))?;
                    Ok(signed)
                }))
                .unwrap_or_else(|_| {
                    Err(ictl_l10n::textf!(
                        "{} 分钟内没有完成(苹果服务器或安装卡住)",
                        "not finished within {} minutes (Apple's servers or the install got stuck)",
                        resign_timeout.as_secs() / 60
                    ))
                });
            (r, held)
        })
        .await;
        let (r, pass, resign_guard): (Result<ictl_sign::Signed, ictl_l10n::Text>, _, _) = match joined {
            Ok((r, (_maintenance, pass, resign_guard))) => (r, Some(pass), Some(resign_guard)),
            Err(e) => {
                (Err(ictl_l10n::textf!("签名任务异常退出：{e}", "The signing task exited abnormally: {e}")), None, None)
            }
        };
        // the device signed for is still the one this instance holds (no switch, no other lease since)
        let mut g = self.inner.lock().await;
        let current = pass.as_ref().is_some_and(|p| p.same_lease());
        let g = &mut *g;
        drop(resign_guard);
        if resign_device.identity_failed() {
            self.maybe_block_identity(g).await;
        }
        self.apply_resign_outcome(g, &signed_udid, current, r).await
    }

    async fn apply_resign_outcome(
        &self,
        g: &mut Inner,
        signed_udid: &str,
        current: bool,
        r: Result<ictl_sign::Signed, ictl_l10n::Text>,
    ) -> Result<String, ResignFailure> {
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
                g.upkeep.own_cert = Some((Instant::now(), true));
                let exp = s.profile.expires.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                self.forget_detached_for(signed_udid);
                g.persisted.record_resign(now_secs(), None);
                // what was signed describes that device: written only while it is still the one held (the lease of
                // then); otherwise the device controlled now keeps its own, and the next check looks at it again
                let here = current && g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(signed_udid));
                if here {
                    g.persisted.team_id = Some(s.team_id);
                    g.persisted.wda_bundle = Some(s.bundle_id);
                    g.persisted.profile_expires = Some(exp);
                } else {
                    self.log.log(&ictl_l10n::log_trf!(
                        "重签的 {signed_udid} 已经不是正在控制的设备，签名结果没有记到现在这台上",
                        "{signed_udid}, re-signed, is no longer the device controlled: the result isn't recorded for the one controlled now"
                    ));
                }
                g.persisted.save_async(self.cfg.state_file()).await;
                // 新包装上后旧的 runner 会失效，下一轮巡检重新拉起。签名期间切到了别的设备就不动它的会话
                if here {
                    self.drop_session(g).await;
                    self.refresh_device_profile(g).await;
                    g.session.backoff.reset();
                    self.wake.notify_one();
                }
                g.upkeep.dedup.clear("resign");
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
                g.persisted.record_resign(now_secs(), Some(ictl_l10n::in_own_lang(|| e.to_string())));
                g.persisted.save_async(self.cfg.state_file()).await;
                self.log.log(&ictl_l10n::log_trf!("重签失败：{e}", "Re-signing failed: {e}"));
                Err(ResignFailure::Error(e.to_string().into()))
            }
        };
        self.publish(g);
        r
    }
}

enum ResignFailure {
    Error(crate::error::Error),
    Refused(crate::protocol::Response),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionCheckOutcome {
    Ok(Option<bool>),
    NotLoggedIn,
    Transient(String),
    /// The configuration keeps the session from being used (the anisette state's origin): logged, never reported as
    /// expired, checked again on the usual schedule
    Misconfigured(String),
    Expired(String),
}

impl SessionCheckOutcome {
    /// When the next check is due (`every` the usual interval), and whether the instance that checked still leads
    /// (one that may not use the session as configured leaves it to another): what [`Daemon::apply_session_check`]
    /// returns, without the device lock
    pub(crate) fn schedule(&self, every: Duration) -> (Duration, bool) {
        match self {
            Self::Transient(_) => (every.min(SESSION_CHECK_TRANSIENT_RETRY), true),
            Self::Misconfigured(_) => (every, false),
            Self::Ok(_) | Self::NotLoggedIn | Self::Expired(_) => (every, true),
        }
    }

    /// As kept in the shared state ([`super::session::CheckState::last`]), in the daemon's own language
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Ok(_) => ictl_l10n::log_tr!("会话有效", "session valid").into(),
            Self::NotLoggedIn => ictl_l10n::log_tr!("没登录 Apple ID", "not signed in").into(),
            Self::Transient(e) => ictl_l10n::log_trf!("临时故障：{e}", "transient failure: {e}"),
            Self::Misconfigured(e) => ictl_l10n::log_trf!("没有执行：{e}", "not run: {e}"),
            Self::Expired(e) => ictl_l10n::log_trf!("会话失效：{e}", "session expired: {e}"),
        }
    }
}

fn classify_session_check_result(
    res: std::result::Result<ictl_sign::Result<Option<bool>>, tokio::time::error::Elapsed>,
) -> SessionCheckOutcome {
    match res {
        Ok(Ok(listed)) => SessionCheckOutcome::Ok(listed),
        Ok(Err(ictl_sign::SignError::NotLoggedIn)) => SessionCheckOutcome::NotLoggedIn,
        Ok(Err(e)) if e.is_transient() || matches!(e, ictl_sign::SignError::Io(_)) => {
            SessionCheckOutcome::Transient(ictl_l10n::in_own_lang(|| e.to_string()))
        }
        Ok(Err(e)) if e.is_configuration() => {
            SessionCheckOutcome::Misconfigured(ictl_l10n::in_own_lang(|| e.to_string()))
        }
        Ok(Err(e)) => SessionCheckOutcome::Expired(ictl_l10n::in_own_lang(|| e.to_string())),
        Err(_) => SessionCheckOutcome::Transient(ictl_l10n::log_trf!(
            "{} 分钟内没有完成",
            "not finished within {} minutes",
            SESSION_CHECK_TIMEOUT.as_secs() / 60
        )),
    }
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resign_guard_clears_flag_on_drop_and_panic() {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = ResignGuard::acquire(&flag).expect("initial acquire succeeds");
        assert!(flag.load(std::sync::atomic::Ordering::Acquire));
        assert!(ResignGuard::acquire(&flag).is_none(), "concurrent acquire must be rejected while held");
        drop(guard);
        assert!(!flag.load(std::sync::atomic::Ordering::Acquire), "normal drop clears flag");

        let guard = ResignGuard::acquire(&flag).expect("re-acquire after drop succeeds");
        let err = tokio::task::spawn_blocking(move || {
            let _held = guard;
            panic!("simulated resign thread panic");
        })
        .await
        .expect_err("blocking task must report panic");
        assert!(err.is_panic());
        assert!(!flag.load(std::sync::atomic::Ordering::Acquire), "panic unwind must clear resigning flag");
        assert!(ResignGuard::acquire(&flag).is_some(), "subsequent re-sign is not permanently stuck");
    }

    #[tokio::test]
    async fn session_check_transient_failure_logs_and_retries_sooner_without_alerting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let cfg = crate::config::Config::for_test(&dir);
        let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), tmp);

        // Verify classification separates transient / timeout from real session invalidation.
        let transient = classify_session_check_result(Ok(Err(ictl_sign::SignError::Transient("anisette down".into()))));
        assert!(matches!(transient, SessionCheckOutcome::Transient(ref s) if s.contains("anisette down")));

        let timed_out =
            tokio::time::timeout(Duration::ZERO, std::future::pending::<ictl_sign::Result<Option<bool>>>()).await;
        let timeout_outcome = classify_session_check_result(timed_out);
        assert!(matches!(timeout_outcome, SessionCheckOutcome::Transient(_)), "{timeout_outcome:?}");

        let not_logged_in = classify_session_check_result(Ok(Err(ictl_sign::SignError::NotLoggedIn)));
        assert_eq!(not_logged_in, SessionCheckOutcome::NotLoggedIn);

        let expired = classify_session_check_result(Ok(Err(ictl_sign::SignError::SessionInvalid("code 1100".into()))));
        assert!(matches!(expired, SessionCheckOutcome::Expired(ref s) if s.contains("code 1100")));

        // Routine 24h schedule hits a transient failure: no SessionExpired alert, retry pulled in to 1h.
        let now = Instant::now();
        let every = d.cfg.session_check;
        {
            let mut g = d.inner.lock().await;
            assert_eq!(d.apply_session_check(&mut g, transient, now, true), (SESSION_CHECK_TRANSIENT_RETRY, true));
            assert!(!g.upkeep.dedup.was_sent("session"), "transient glitch must not trigger SessionExpired");
            assert_eq!(
                d.apply_session_check(&mut g, timeout_outcome, now, true),
                (SESSION_CHECK_TRANSIENT_RETRY, true)
            );
            assert!(!g.upkeep.dedup.was_sent("session"));

            // NotLoggedIn: the usual schedule, no alert
            assert_eq!(d.apply_session_check(&mut g, not_logged_in, now, true), (every, true));
            assert!(!g.upkeep.dedup.was_sent("session"));

            // a configuration this instance may not use the session with: another one leads
            let mis = SessionCheckOutcome::Misconfigured("origin".into());
            assert_eq!(d.apply_session_check(&mut g, mis, now, true), (every, false));

            // expired, but the notification was claimed by a leader before: logged only
            d.apply_session_check(&mut g, expired.clone(), now, false);
            assert!(!g.upkeep.dedup.was_sent("session"));
            // Real SessionInvalid does alert via Event::SessionExpired.
            d.apply_session_check(&mut g, expired, now, true);
            assert!(g.upkeep.dedup.was_sent("session"), "confirmed session invalidation must alert");

            // A subsequent transient error does not wipe the session alert dedup state.
            d.apply_session_check(&mut g, SessionCheckOutcome::Transient("blip".into()), now, true);
            assert!(g.upkeep.dedup.was_sent("session"));

            // Recovery clears dedup and records own_cert.
            d.apply_session_check(&mut g, SessionCheckOutcome::Ok(Some(true)), now, true);
            assert!(!g.upkeep.dedup.was_sent("session"));
            assert_eq!(g.upkeep.own_cert, Some((now, true)));
        }

        d.log.flush();
        let log_text = std::fs::read_to_string(dir.join("logs/daemon.log")).unwrap();
        assert!(log_text.contains("anisette down"), "{log_text}");
        let notify_lines = log_text.lines().filter(|l| l.contains("通知：") || l.contains("Notification:")).count();
        assert_eq!(notify_lines, 1, "only confirmed expiration should dispatch a notification:\n{log_text}");
    }

    /// B1-19: invalid HTTP headers returned by the anisette service classify as `Misconfigured`, never as `Expired`,
    /// so the daemon does not send a false `SessionExpired` alert to the user.
    #[tokio::test]
    async fn session_check_classifies_anisette_header_invalid_as_misconfigured() {
        let d = crate::core::tests::test_daemon("session-check-anisette-header");
        let err = ictl_sign::SignError::AnisetteHeaderInvalid("invalid HTTP header name".into());
        assert!(!err.is_transient());
        assert!(err.is_configuration());

        let outcome = classify_session_check_result(Ok(Err(err)));
        assert!(
            matches!(outcome, SessionCheckOutcome::Misconfigured(ref s) if s.contains("invalid HTTP header name")),
            "AnisetteHeaderInvalid must classify as Misconfigured, not Expired: {outcome:?}"
        );

        let now = Instant::now();
        let every = d.cfg.session_check;
        {
            let mut g = d.inner.lock().await;
            assert_eq!(d.apply_session_check(&mut g, outcome, now, true), (every, false));
            assert!(
                !g.upkeep.dedup.was_sent("session"),
                "AnisetteHeaderInvalid must never trigger a SessionExpired notification"
            );
        }
    }

    #[tokio::test]
    async fn session_check_classifies_anisette_ca_invalid_as_misconfigured() {
        let d = crate::core::tests::test_daemon("session-check-anisette-ca");
        let err = ictl_sign::SignError::AnisetteCaInvalid("/bad/ca.pem: no PEM certificates found".into());
        assert!(!err.is_transient());
        assert!(err.is_configuration());

        let outcome = classify_session_check_result(Ok(Err(err)));
        assert!(
            matches!(outcome, SessionCheckOutcome::Misconfigured(ref s) if s.contains("no PEM certificates found")),
            "AnisetteCaInvalid must classify as Misconfigured, not Expired: {outcome:?}"
        );

        let now = Instant::now();
        let every = d.cfg.session_check;
        {
            let mut g = d.inner.lock().await;
            assert_eq!(d.apply_session_check(&mut g, outcome, now, true), (every, false));
            assert!(
                !g.upkeep.dedup.was_sent("session"),
                "AnisetteCaInvalid must never trigger a SessionExpired notification"
            );
        }
    }

    fn seed_test_account(d: &Daemon) {
        let dir = d.cfg.account_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let json = r#"{
            "selected_account": "tester@example.com",
            "accounts": {
                "tester@example.com": {
                    "email": "tester@example.com",
                    "first_name": "Tester",
                    "adsid": "000000-TEST",
                    "xcode_gs_token": "test-gs-token",
                    "team_id": "TEAM123456"
                }
            }
        }"#;
        std::fs::write(dir.join("accounts.json"), json).unwrap();
    }

    async fn wait_cert_healing_done(d: &Daemon, udid: &str) {
        let key = udid.to_ascii_uppercase();
        let deadline = Instant::now() + Duration::from_secs(2);
        while d.cert_healing.lock().unwrap().contains(&key) {
            assert!(Instant::now() < deadline, "CertHealGuard was not released");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// B1-7(3): `maybe_heal_certificate` deduplicates concurrent heal tasks via `cert_healing` without recording
    /// `cert_heals` cooldown when the check could not start (not signed in, or maintenance lock busy).
    #[tokio::test]
    async fn maybe_heal_certificate_does_not_burn_cooldown_when_not_resigning() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                const UDID: &str = "00008130-00HEAL0000000001";
                let d = crate::core::tests::test_daemon("cert-heal-cooldown");
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: UDID.into(),
                        device_id: 1,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.persisted.wda_bundle = Some("com.example.wda".into());
                    g.dev.foreign_wda = Some(true);
                    // Case 1: No Apple ID signed in -> `heal_certificate` returns early on `selected_email().await.is_err()`.
                    d.maybe_heal_certificate(&mut g);
                    assert!(
                        d.cert_healing.lock().unwrap().contains(UDID),
                        "in-flight guard must be active immediately after spawning heal_certificate"
                    );
                    assert!(
                        g.upkeep.cert_heals.is_empty(),
                        "cooldown must not be recorded before a check result is known"
                    );
                    // Calling again while already in-flight must not burn cooldown either.
                    d.maybe_heal_certificate(&mut g);
                    assert!(g.upkeep.cert_heals.is_empty());
                }
                wait_cert_healing_done(&d, UDID).await;
                assert!(
                    d.inner.lock().await.upkeep.cert_heals.is_empty(),
                    "early exit without signed-in account must leave cert_heals cooldown empty"
                );

                // Case 2: Signed in, but maintenance exclusive lock is held -> check never runs and burns no cooldown.
                seed_test_account(&d);
                drop(d.cfg.maintenance_shared().unwrap());
                let maint_dir = d.cfg.maintenance_dir.clone().unwrap();
                let excl = ictl_fs::FileLock::try_lock_exclusive(&maint_dir.join("maintenance.lock")).unwrap();
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let calls_hook = calls.clone();
                *d.test_check_own_cert.lock().unwrap() = Some(Arc::new(move || {
                    calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(true)
                }));
                {
                    let mut g = d.inner.lock().await;
                    g.dev.foreign_wda = Some(false);
                    d.maybe_heal_certificate(&mut g);
                }
                wait_cert_healing_done(&d, UDID).await;
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert!(
                    d.inner.lock().await.upkeep.cert_heals.is_empty(),
                    "blocked maintenance lock must leave cert_heals cooldown empty"
                );
                drop(excl);
            })
            .await;
    }

    /// B1-7(3): when `check_own_certificate` confirms our signing certificate is healthy (`Some(true)` — e.g. user
    /// simply hasn't trusted the developer yet), `heal_certificate` records the full 6-hour cooldown so subsequent WDA
    /// startup retries do not repeatedly hit Apple's APIs.
    #[tokio::test]
    async fn maybe_heal_certificate_records_cooldown_when_cert_is_healthy_and_skips_second_check() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                const UDID: &str = "00008130-00HEAL0000000002";
                let d = crate::core::tests::test_daemon("cert-heal-healthy");
                seed_test_account(&d);
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let calls_hook = calls.clone();
                *d.test_check_own_cert.lock().unwrap() = Some(Arc::new(move || {
                    calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(true)
                }));

                let before = Instant::now();
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: UDID.into(),
                        device_id: 1,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.persisted.wda_bundle = Some("com.example.wda".into());
                    g.dev.foreign_wda = Some(false);
                    d.maybe_heal_certificate(&mut g);
                }
                wait_cert_healing_done(&d, UDID).await;

                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
                {
                    let mut g = d.inner.lock().await;
                    let until = *g.upkeep.cert_heals.get(UDID).expect("healthy cert check must record 6h cooldown");
                    let remaining = until.saturating_duration_since(before);
                    assert!(
                        remaining >= CERT_HEAL_EVERY - Duration::from_secs(60),
                        "expected ~6h cooldown, got {remaining:?}"
                    );
                    assert!(matches!(g.upkeep.own_cert, Some((_, true))));

                    // Second WDA refusal must be suppressed immediately without spawning or calling Apple again.
                    d.maybe_heal_certificate(&mut g);
                    assert!(!d.cert_healing.lock().unwrap().contains(UDID));
                }
                tokio::task::yield_now().await;
                assert_eq!(
                    calls.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "second rejection within cooldown must not re-check Apple certificate"
                );
            })
            .await;
    }

    /// B1-7(3): when `check_own_certificate` cannot reach Apple (`None`), `heal_certificate` records a shorter
    /// 30-minute cooldown so offline retry loops do not storm Apple while recovering sooner than the 6-hour cooldown.
    #[tokio::test]
    async fn maybe_heal_certificate_records_short_cooldown_when_cert_check_returns_none() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                const UDID: &str = "00008130-00HEAL0000000003";
                let d = crate::core::tests::test_daemon("cert-heal-unknown");
                seed_test_account(&d);
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let calls_hook = calls.clone();
                *d.test_check_own_cert.lock().unwrap() = Some(Arc::new(move || {
                    calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    None
                }));

                let before = Instant::now();
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: UDID.into(),
                        device_id: 1,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.persisted.wda_bundle = Some("com.example.wda".into());
                    g.dev.foreign_wda = Some(false);
                    d.maybe_heal_certificate(&mut g);
                }
                wait_cert_healing_done(&d, UDID).await;

                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
                {
                    let mut g = d.inner.lock().await;
                    let until = *g.upkeep.cert_heals.get(UDID).expect("unknown cert check must record short cooldown");
                    let remaining = until.saturating_duration_since(before);
                    assert!(
                        remaining >= CERT_HEAL_RETRY_AFTER_UNKNOWN - Duration::from_secs(60)
                            && remaining < CERT_HEAL_EVERY,
                        "expected ~30m short cooldown (< 6h), got {remaining:?}"
                    );

                    d.maybe_heal_certificate(&mut g);
                    assert!(!d.cert_healing.lock().unwrap().contains(UDID));
                }
                tokio::task::yield_now().await;
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            })
            .await;
    }

    #[cfg(unix)]
    fn fake_device(d: &crate::core::tests::TestDaemon, udid: &str) -> ictl_device::Device {
        let ep = ictl_device::Endpoint {
            udid: udid.into(),
            device_id: 1,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        let absent_mux = d.path().join("absent-usbmuxd.sock");
        ictl_device::Device::from_endpoint_at(
            &ep,
            ictl_device::UsbmuxdAddr::UnixSocket(absent_mux.to_string_lossy().into_owned()),
        )
    }

    #[cfg(unix)]
    fn fake_signed(
        team_id: &str,
        bundle_id: &str,
        exp_secs: u64,
        new_certificate: bool,
        revoked_certificate: bool,
    ) -> ictl_sign::Signed {
        ictl_sign::Signed {
            team_id: team_id.into(),
            bundle_id: bundle_id.into(),
            profile: ictl_sign::Profile {
                expires: UNIX_EPOCH + Duration::from_secs(exp_secs),
                devices: Vec::new(),
                get_task_allow: true,
                application_identifier: format!("{team_id}.{bundle_id}"),
                certificates: Vec::new(),
            },
            new_certificate,
            revoked_certificate,
        }
    }

    #[cfg(unix)]
    fn seed_adopt(d: &crate::core::tests::TestDaemon, udid: &str) {
        crate::adopt::write(
            &d.cfg.adopt_dir(),
            udid,
            crate::adopt::Record {
                pid: 4242,
                bundle: "com.example.wda.old".into(),
                team: Some("OLDTEAM".into()),
                executable: Some("/private/var/containers/Bundle/Application/WDA".into()),
                started: Some("2026-01-01T00:00:00Z".into()),
                loopback: true,
                tunnel_address: None,
                owner_id: "test-owner".into(),
                generation: 1,
                cleanup_pending: false,
                legacy_pid_only: false,
            },
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_resign_outcome_records_persisted_state_clears_dedup_resets_backoff_and_forgets_detached_when_current()
     {
        const UDID: &str = "00008130-00RESIGN00000001";
        let d = crate::core::tests::test_daemon("resign-outcome-ok");
        seed_adopt(&d, UDID);
        assert!(crate::adopt::read(&d.cfg.adopt_dir(), UDID).unwrap().is_some());

        let exp = 1_900_000_000u64;
        let signed = fake_signed("TEAMNEW123", "com.example.wda.new", exp, true, true);
        let req_lang =
            if ictl_l10n::own_lang() == ictl_l10n::Lang::En { ictl_l10n::Lang::Zh } else { ictl_l10n::Lang::En };

        let msg = {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(fake_device(&d, UDID)));
            g.session.backoff.failed(Instant::now());
            assert!(!g.session.backoff.ready(Instant::now()), "backoff must be active before resign completes");
            assert!(
                g.upkeep.dedup.should_send(&Event::ResignFailed("previous".into()), Instant::now()),
                "seed resign dedup key"
            );
            assert!(g.upkeep.dedup.was_sent("resign"));

            match ictl_l10n::scope(req_lang, d.apply_resign_outcome(&mut g, UDID, true, Ok(signed))).await {
                Ok(m) => m,
                Err(_) => panic!("apply_resign_outcome must succeed"),
            }
        };

        // Returned message follows caller's request language; daemon event log stays in daemon's own language.
        let exp_text = crate::eventlog::format_local(exp);
        assert!(msg.contains(&exp_text), "returned message must contain formatted expiry: {msg}");
        match req_lang {
            ictl_l10n::Lang::En => assert!(msg.contains("Re-signing done"), "caller asked for English: {msg}"),
            ictl_l10n::Lang::Zh => assert!(msg.contains("重签完成"), "caller asked for Chinese: {msg}"),
        }
        let log_lines = d.log.tail(10);
        let log_joined = log_lines.join("\n");
        match ictl_l10n::own_lang() {
            ictl_l10n::Lang::En => {
                assert!(log_joined.contains("Re-signing done"), "event log must stay in own_lang: {log_joined}");
                assert!(log_joined.contains("revoked an old one"), "revocation must be logged: {log_joined}");
            }
            ictl_l10n::Lang::Zh => {
                assert!(log_joined.contains("重签完成"), "event log must stay in own_lang: {log_joined}");
                assert!(log_joined.contains("吊销了一张旧的"), "revocation must be logged: {log_joined}");
            }
        }

        // In-memory state, persisted state.json, published snapshot, dedup, backoff, and adopt record all updated.
        {
            let g = d.inner.lock().await;
            assert_eq!(g.persisted.team_id.as_deref(), Some("TEAMNEW123"));
            assert_eq!(g.persisted.wda_bundle.as_deref(), Some("com.example.wda.new"));
            assert_eq!(g.persisted.profile_expires, Some(exp));
            assert!(matches!(g.upkeep.own_cert, Some((_, true))));
            assert!(!g.upkeep.dedup.was_sent("resign"), "resign dedup must be cleared on success");
            assert!(g.upkeep.dedup.was_sent("cert"), "new_certificate must emit CertificateChanged alert");
            assert!(g.session.backoff.ready(Instant::now()), "backoff must reset when current device was resigned");
        }
        let persisted = crate::core::Persisted::load(&d.cfg.state_file());
        assert_eq!(persisted.team_id.as_deref(), Some("TEAMNEW123"));
        assert_eq!(persisted.wda_bundle.as_deref(), Some("com.example.wda.new"));
        assert_eq!(persisted.profile_expires, Some(exp));
        let rec = persisted.resign_result.as_ref().expect("resign_result must be recorded");
        assert!(rec.error.is_none());

        let snap_resp =
            d.handle(crate::protocol::Request::Daemon, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text: snap_json, .. } = snap_resp else {
            panic!("expected Text snapshot response, got {snap_resp:?}");
        };
        let snap_val: serde_json::Value = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(snap_val["persisted"]["wda_bundle"], "com.example.wda.new");
        assert_eq!(snap_val["persisted"]["profile_expires"], exp);
        assert!(snap_val["persisted"]["resign_result"]["at"].is_u64());
        assert!(snap_val["persisted"]["resign_result"]["error"].is_null());

        assert!(
            crate::adopt::read(&d.cfg.adopt_dir(), UDID).unwrap().is_none(),
            "detached WDA record for the resigned device must be forgotten"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_resign_outcome_does_not_clobber_other_device_when_switched_mid_resign() {
        const UDID_A: &str = "00008130-00RESIGN0000000A";
        const UDID_B: &str = "00008130-00RESIGN0000000B";
        let d = crate::core::tests::test_daemon("resign-outcome-switched");
        seed_adopt(&d, UDID_A);
        seed_adopt(&d, UDID_B);

        // Case 1: `current == true` but controlled device switched from UDID_A to UDID_B.
        {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(fake_device(&d, UDID_B)));
            g.persisted.team_id = Some("TEAM_B".into());
            g.persisted.wda_bundle = Some("com.example.wda.b".into());
            g.persisted.profile_expires = Some(1_800_000_000);
            g.session.backoff.failed(Instant::now());
            assert!(g.upkeep.dedup.should_send(&Event::ResignFailed("previous".into()), Instant::now()));

            let signed = fake_signed("TEAM_A_NEW", "com.example.wda.a", 1_950_000_000, false, false);
            assert!(d.apply_resign_outcome(&mut g, UDID_A, true, Ok(signed)).await.is_ok());

            assert_eq!(g.persisted.team_id.as_deref(), Some("TEAM_B"), "must not overwrite switched device's team_id");
            assert_eq!(
                g.persisted.wda_bundle.as_deref(),
                Some("com.example.wda.b"),
                "must not overwrite switched device's bundle"
            );
            assert_eq!(g.persisted.profile_expires, Some(1_800_000_000), "must not overwrite switched device's expiry");
            assert!(!g.session.backoff.ready(Instant::now()), "must not reset switched device's backoff");
            assert!(!g.upkeep.dedup.was_sent("resign"));
            assert!(!g.upkeep.dedup.was_sent("cert"), "new_certificate=false must not send cert alert");
        }
        assert!(crate::adopt::read(&d.cfg.adopt_dir(), UDID_A).unwrap().is_none(), "signed device's adopt forgotten");
        assert!(
            crate::adopt::read(&d.cfg.adopt_dir(), UDID_B).unwrap().is_some(),
            "unrelated controlled device's adopt stays intact"
        );

        // Case 2: same UDID_B is connected, but `current == false` (lease changed mid-resign).
        {
            let mut g = d.inner.lock().await;
            let signed = fake_signed("TEAM_B_STALE", "com.example.wda.stale", 1_990_000_000, false, false);
            assert!(d.apply_resign_outcome(&mut g, UDID_B, false, Ok(signed)).await.is_ok());

            assert_eq!(g.persisted.team_id.as_deref(), Some("TEAM_B"), "stale lease must not overwrite team_id");
            assert_eq!(g.persisted.wda_bundle.as_deref(), Some("com.example.wda.b"));
            assert_eq!(g.persisted.profile_expires, Some(1_800_000_000));
            assert!(!g.session.backoff.ready(Instant::now()), "stale lease must not reset backoff");
        }
        let log_joined = d.log.tail(10).join("\n");
        assert!(
            log_joined.contains(UDID_A) && log_joined.contains(UDID_B),
            "device switch must be logged: {log_joined}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_resign_outcome_records_bilingual_failure_without_overwriting_profile_or_clearing_dedup() {
        const UDID: &str = "00008130-00RESIGN0000000E";
        let d = crate::core::tests::test_daemon("resign-outcome-err");
        seed_adopt(&d, UDID);

        let req_lang =
            if ictl_l10n::own_lang() == ictl_l10n::Lang::En { ictl_l10n::Lang::Zh } else { ictl_l10n::Lang::En };
        let err_text = ictl_l10n::text!("模拟签名失败", "simulated signing failure");

        let res = {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(fake_device(&d, UDID)));
            g.persisted.team_id = Some("TEAM_KEEP".into());
            g.persisted.wda_bundle = Some("com.example.wda.keep".into());
            g.persisted.profile_expires = Some(1_850_000_000);
            assert!(g.upkeep.dedup.should_send(&Event::ResignFailed("previous".into()), Instant::now()));

            ictl_l10n::scope(req_lang, d.apply_resign_outcome(&mut g, UDID, true, Err(err_text))).await
        };

        let ResignFailure::Error(err) = res.expect_err("must return ResignFailure::Error") else {
            panic!("expected ResignFailure::Error, not Refused");
        };
        let err_str = err.to_string();
        match req_lang {
            ictl_l10n::Lang::En => assert_eq!(err_str, "simulated signing failure"),
            ictl_l10n::Lang::Zh => assert_eq!(err_str, "模拟签名失败"),
        }

        // Persisted state keeps previous profile fields and stores the error in the daemon's own language.
        let persisted = crate::core::Persisted::load(&d.cfg.state_file());
        assert_eq!(persisted.team_id.as_deref(), Some("TEAM_KEEP"));
        assert_eq!(persisted.wda_bundle.as_deref(), Some("com.example.wda.keep"));
        assert_eq!(persisted.profile_expires, Some(1_850_000_000));
        let recorded =
            persisted.resign_result.as_ref().and_then(|r| r.error.as_deref()).expect("error must be persisted");
        match ictl_l10n::own_lang() {
            ictl_l10n::Lang::En => assert_eq!(recorded, "simulated signing failure"),
            ictl_l10n::Lang::Zh => assert_eq!(recorded, "模拟签名失败"),
        }

        // Failure must not clear resign dedup or remove the existing detached WDA record.
        {
            let g = d.inner.lock().await;
            assert!(g.upkeep.dedup.was_sent("resign"), "failure must not clear resign dedup");
        }
        assert!(crate::adopt::read(&d.cfg.adopt_dir(), UDID).unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resign_now_preflight_short_circuits_without_touching_signing_or_network() {
        const UDID: &str = "00008130-00RESIGN0000000P";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let mut cfg = crate::config::Config::for_test(&dir);
        // Pin an offline path so `use_cache` is false and `wda_pkg::ensure` can never hit the network.
        cfg.wda_unsigned = Some(dir.join("offline-unsigned.ipa"));
        let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), tmp);

        // 1) Auto-resign (`force=false`) with no eligible WDA device short-circuits cleanly.
        let auto_msg = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(false, None, None))
            .await
            .expect("ineligible auto-resign returns Ok");
        assert!(auto_msg.contains("No automatic re-sign needed"), "{auto_msg}");

        // 2) Force resign with no device connected fails in preflight.
        let no_dev = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, None, None))
            .await
            .expect_err("force resign without device must error");
        assert!(no_dev.to_string().contains("Phone not connected"), "{no_dev}");

        // Connect a fake offline device.
        {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(fake_device(&d, UDID)));
        }

        // 3) `g.conn.missing.is_some()` refuses before signing.
        {
            let mut g = d.inner.lock().await;
            g.conn.missing = Some(crate::devices::Missing {
                udid: UDID.into(),
                link: ictl_device::Link::Usb,
                since: Instant::now(),
                was_ready: true,
            });
        }
        let not_ready = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, None, None))
            .await
            .expect_err("missing device must fail preflight");
        assert!(not_ready.to_string().contains("not ready"), "{not_ready}");
        {
            let mut g = d.inner.lock().await;
            g.conn.missing = None;
        }

        // 4) `expect` mismatch refuses before acquiring a pass or starting signing.
        let wrong_udid = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, Some("00008130-OTHER"), None))
            .await
            .expect_err("expect_udid mismatch must error");
        assert!(wrong_udid.to_string().contains("nothing was signed"), "{wrong_udid}");

        // 5) Active ResignGuard short-circuits with "Re-signing" before expect/pass checks.
        let guard = ResignGuard::acquire(&d.resigning).expect("acquire resign guard");
        let busy = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, Some(UDID), None))
            .await
            .expect("already-resigning must return Ok status message");
        assert!(busy.contains("Re-signing"), "{busy}");
        let busy_other = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, Some("00008130-OTHER"), None))
            .await
            .expect("already-resigning check precedes expect_udid check");
        assert!(busy_other.contains("Re-signing"), "{busy_other}");
        drop(guard);

        // 6) Closed admission gate refuses preflight cleanly.
        let _shutdown = d.gate.close_for_shutdown();
        let closed = ictl_l10n::scope(ictl_l10n::Lang::En, d.resign_now(true, Some(UDID), None))
            .await
            .expect_err("closed gate must fail preflight");
        assert!(!closed.to_string().is_empty());
    }
}
