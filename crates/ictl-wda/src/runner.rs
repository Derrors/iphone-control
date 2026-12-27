//! 启动手机上的 WebDriverAgent（XCTest runner）。
//!
//! 用 idevice 的 `XCUITestService` 跑测试计划；它自己经 usbmuxd 建 CoreDeviceProxy 隧道，和设备层的隧道互不影响。
//! 就绪判定 = 本进程持有的 runner 任务还活着 **且** `/status` ready（手机上残留的 WDA 在 runner 退出后还会响应几十秒）。
//! 启动时还要等新 runner 开始执行测试计划后才问 `/status`：在那之前应答的只可能是残留的旧 WDA。
//!
//! 后台启动：守护进程总在后台启动 runner、不持有 XCTest 会话（见 `ictl_device::Tunnel::launch_in_background_with_start`），
//! 这里只用 [`WdaRunner::attach`] 等 `/status` ready。这样的 runner 不随主机进程退出，就绪判定只看 `/status`。

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "debug-cmds")]
use idevice::{
    IdeviceError, IdeviceService,
    dvt::xctest::{TestConfig, XCUITestService, listener::XCUITestListener},
    installation_proxy::InstallationProxyClient,
    provider::IdeviceProvider,
};
use tokio::task::JoinHandle;

use ictl_device::LogStream;

use crate::http::DeviceTransport;
#[cfg(any(feature = "debug-cmds", test))]
use crate::is_automation_pin_error;
use crate::{Result, WdaClient, WdaError};

pub const WDA_PORT: u16 = 8100;

/// The USB listener address, given to WDA as `USE_IP`. Without it WDA listens on every interface of the phone: with
/// the phone on Wi-Fi anyone on the network reaches its HTTP server (8100, no authentication) and its MJPEG stream
/// (9100). usbmuxd's connections arrive on the phone's loopback, so the host still reaches it. WDA 16.15.3 gives it
/// to both servers (`FBWebServer`: the HTTP server's interface and the MJPEG socket's local endpoint)
pub const WDA_BIND_IP: &str = "127.0.0.1";

/// Environment WDA is launched with, in the background (`Tunnel::launch_in_background_with_start`) or by XCTest. `address`: what
/// it listens on, HTTP and MJPEG ([`crate::http::DeviceTransport::bind_address`])
pub fn launch_env(address: &str) -> [(&str, &str); 1] {
    [("USE_IP", address)]
}

/// runner 等「Enable UI Automation」密码的时长是 60 秒（runner 自己的超时），多留 5 秒收它的报错
const AUTOMATION_WAIT: Duration = Duration::from_secs(65);
/// 连接 installation_proxy、查 runner 的安装信息的时限（idevice 读应答没有超时）
#[cfg(feature = "debug-cmds")]
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
/// 一直没收到「开始执行测试计划」回调时，过了这么久也开始问 `/status`：
/// 万一某个 iOS 版本上 idevice 解不出这个回调，不能因此永远起不来
#[cfg(feature = "debug-cmds")]
const PLAN_START_FALLBACK: Duration = Duration::from_secs(30);
/// testmanagerd 开始启用 automation mode 后这么久还没完成，才在日志里说 runner 在等密码（已授权时同一秒就完成）
const AUTOMATION_PROMPT_AFTER: Duration = Duration::from_secs(3);

/// runner 调试日志与 `testmanagerd` 系统日志里和「Enable UI Automation」相关的信号。
/// 手机重启后 runner 一启动就进入 `enabling automation mode` 等待（手机上弹密码框），60 秒没输密码报
/// `Timed out while enabling automation mode.`。用来感知等待密码的状态，并作为 `initialization_for_ui_testing_did_fail`
/// 之外的日志兜底
#[derive(Debug, PartialEq)]
enum AutomationSignal {
    /// 开始等 automation mode（已授权时会马上结束）
    Waiting,
    /// 等待结束（成功或超时都有这一行）
    Done,
    /// UI 测试初始化失败，消息里带原因
    Failed,
}

/// Extract the `pid <N>` token from a testmanagerd automation-mode log message, if present
fn testmanagerd_pid(msg: &str) -> Option<u64> {
    let lower = msg.to_ascii_lowercase();
    let rest = lower.split_once(" pid ")?.1;
    let digits: &str = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// 手机系统日志里 testmanagerd 关于 automation mode 的信号。后台启动的 runner 没有 XCTest 会话，收不到上面那些
/// runner 调试日志（它们不进系统日志），只能看 testmanagerd 的：已授权时「Enabling…」和「Finished…」在同一秒；
/// 手机重启后要先在手机上输密码，输之前一直没有「Finished」。字符串来自开发者镜像 27A5228h 里的 testmanagerd
fn testmanagerd_signal(msg: &str) -> Option<AutomationSignal> {
    if msg.to_ascii_lowercase().starts_with("failed to enable automation mode") {
        Some(AutomationSignal::Failed)
    } else if msg.starts_with("Enabling Automation Mode") {
        Some(AutomationSignal::Waiting)
    } else if msg.starts_with("Finished enabling Automation Mode") {
        Some(AutomationSignal::Done)
    } else {
        None
    }
}

/// Like [`testmanagerd_signal`], but ignores failure lines attributed to a different (e.g. just-killed) WDA PID
fn testmanagerd_signal_for_pid(msg: &str, expected_pid: Option<u64>) -> Option<AutomationSignal> {
    let signal = testmanagerd_signal(msg)?;
    if signal == AutomationSignal::Failed
        && let (Some(want), Some(got)) = (expected_pid, testmanagerd_pid(msg))
        && got != want
    {
        return None;
    }
    Some(signal)
}

/// 后台读系统日志的任务，丢掉就停
struct Watcher(JoinHandle<()>);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 读手机系统日志，把 testmanagerd 的 automation mode 信号记进 `progress`
fn watch_automation(mut log: LogStream, progress: Arc<Mutex<Progress>>, expected_pid: Option<u64>) -> Watcher {
    Watcher(tokio::spawn(async move {
        while let Ok(e) = log.next().await {
            if !e.process.ends_with("/testmanagerd") {
                continue;
            }
            let signal = testmanagerd_signal_for_pid(&e.message, expected_pid);
            if signal.is_some() {
                tracing::debug!("testmanagerd: {}", e.message);
            }
            let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
            match signal {
                Some(AutomationSignal::Waiting) => {
                    p.automation_wait.get_or_insert_with(tokio::time::Instant::now);
                }
                Some(AutomationSignal::Done) => p.automation_wait = None,
                Some(AutomationSignal::Failed) => p.errors.push(e.message),
                None => {}
            }
        }
    }))
}

#[cfg(any(feature = "debug-cmds", test))]
fn automation_signal(msg: &str) -> Option<AutomationSignal> {
    if msg.contains("Failed to initialize for UI testing") {
        Some(AutomationSignal::Failed)
    } else if msg.contains("entering wait loop") && msg.contains("enabling automation mode") {
        Some(AutomationSignal::Waiting)
    } else if msg.contains("cleaning up enabling automation mode") {
        Some(AutomationSignal::Done)
    } else {
        None
    }
}

/// 设备拒绝启动 runner（见 `launch_hint`）：还没信任开发者，或签 WDA 的证书已被吊销。守护进程据此判断要不要重签
pub fn launch_refused(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    // 锁屏拒绝不是签名/信任问题，不能据此触发重签；`did_fail_to_bootstrap` 会用
    // `IdeviceError::UnexpectedResponse` 包装底层错误，因此必须在 `unexpected response` 之前判定
    if lower.contains("locked") || lower.contains("passcode") {
        return false;
    }
    if lower.contains("unexpected response") {
        return true;
    }
    [
        "code signature",
        "not been explicitly trusted",
        "untrusted",
        "could not be verified",
        "unable to verify",
        "no longer valid",
        "provisioning profile",
        "fbsopenapplicationerrordomain",
        "fbsopenapplicationserviceerrordomain",
        "requestdenied",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 手机拒绝启动 runner 时回的是 NSError（解开后的说明，或未解开时的 `unexpected response`）。首次安装后最常见的
/// 原因是还没信任开发者（iPad mini 5 / iPadOS 26.6.1 真机：点「信任」之前这样报，之后下一次就能启动）；用过的设备
/// 则可能是签 WDA 的证书变了（给另一台设备重签时换了证书，同一台 iPad 上点 runner 图标提示「无法验证 App」，重签这台
/// 后就能启动），两种都在报错里提示一句
#[cfg(any(feature = "debug-cmds", test))]
fn launch_hint(msg: String) -> ictl_l10n::Text {
    if launch_refused(&msg) {
        ictl_l10n::textf!(
            "{msg}(第一次在这台设备上装 WDA 的:到 设置 → 通用 → VPN 与设备管理 里信任你的 Apple ID 开发者,需要联网;已经信任过的,可能是签名证书变了:运行 iphone-control sign 重签这台)",
            "{msg} (first WDA install on this device: trust your Apple ID developer under Settings → General → VPN & Device Management, which needs internet; already trusted: the signing certificate may have changed, run iphone-control sign to re-sign this device)"
        )
    } else {
        msg.into()
    }
}

/// XCTest 过程中收集的信息：报错文字（识别密码框超时用），以及 runner 是否正在等 automation mode
#[derive(Default)]
struct Progress {
    errors: Vec<String>,
    automation_wait: Option<tokio::time::Instant>,
    /// 新 runner 已开始执行测试计划（WDA 的 HTTP 服务在测试里启动，一定晚于它）
    #[cfg(feature = "debug-cmds")]
    plan_started: bool,
}

#[cfg(feature = "debug-cmds")]
struct ErrorListener(Arc<Mutex<Progress>>);

#[cfg(feature = "debug-cmds")]
impl ErrorListener {
    fn push(&self, s: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).errors.push(s.to_owned());
    }
}

// 其余回调只记 debug 日志，用于排查启动卡住
#[cfg(feature = "debug-cmds")]
impl XCUITestListener for ErrorListener {
    async fn log_message(&mut self, message: &str) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("xctest log: {message}");
        Ok(())
    }

    async fn log_debug_message(&mut self, message: &str) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("xctest debug: {message}");
        let mut p = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match automation_signal(message) {
            Some(AutomationSignal::Waiting) => p.automation_wait = Some(tokio::time::Instant::now()),
            Some(AutomationSignal::Done) => p.automation_wait = None,
            Some(AutomationSignal::Failed) => p.errors.push(message.to_owned()),
            None => {}
        }
        Ok(())
    }

    async fn did_begin_initializing_for_ui_testing(&mut self) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("{}", ictl_l10n::log_tr!("xctest: 开始初始化 UI 测试", "xctest: initializing the UI test"));
        Ok(())
    }

    async fn test_bundle_ready(&mut self) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("xctest: test bundle ready");
        Ok(())
    }

    async fn test_runner_ready_with_capabilities(&mut self) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("xctest: runner ready");
        Ok(())
    }

    async fn did_begin_executing_test_plan(&mut self) -> std::result::Result<(), IdeviceError> {
        tracing::debug!("{}", ictl_l10n::log_tr!("xctest: 开始执行测试计划", "xctest: running the test plan"));
        self.0.lock().unwrap_or_else(|e| e.into_inner()).plan_started = true;
        Ok(())
    }

    async fn initialization_for_ui_testing_did_fail(
        &mut self,
        description: &str,
    ) -> std::result::Result<(), IdeviceError> {
        self.push(description);
        Ok(())
    }

    async fn did_fail_to_bootstrap(&mut self, description: &str) -> std::result::Result<(), IdeviceError> {
        self.push(description);
        Err(IdeviceError::UnexpectedResponse(format!("test runner failed to bootstrap: {description}")))
    }
}

pub struct WdaRunner {
    /// None：后台启动的 runner，本进程没有 XCTest 会话（[`WdaRunner::attach`]）
    #[cfg(feature = "debug-cmds")]
    task: Option<JoinHandle<std::result::Result<(), IdeviceError>>>,
    #[cfg(not(feature = "debug-cmds"))]
    _private: (),
}

/// Polling interval for [`WdaRunner::attach_for_pid`]: fast early polling while a freshly launched or already-running
/// WDA comes up (100 ms for the first 1 s, 200 ms up to 3 s), then 500 ms steady-state so waiting for an automation
/// passcode prompt does not spin unnecessarily.
fn attach_poll_delay(elapsed: Duration) -> Duration {
    if elapsed < Duration::from_secs(1) {
        Duration::from_millis(100)
    } else if elapsed < Duration::from_secs(3) {
        Duration::from_millis(200)
    } else {
        Duration::from_millis(500)
    }
}

impl WdaRunner {
    /// 启动 runner 并等到 `/status` ready。`bundle_id` 是签名后带团队 ID 的 xctrunner Bundle ID。
    #[cfg(feature = "debug-cmds")]
    pub async fn start(
        provider: Arc<dyn IdeviceProvider>,
        bundle_id: &str,
        timeout: Duration,
    ) -> Result<(Self, WdaClient<DeviceTransport>)> {
        let lookup = async {
            let mut ip = InstallationProxyClient::connect(&*provider)
                .await
                .map_err(|e| WdaError::Unavailable(e.to_string().into()))?;
            TestConfig::from_installation_proxy(&mut ip, bundle_id, None).await.map_err(|e| match e {
                IdeviceError::AppNotInstalled => WdaError::NotInstalled(bundle_id.to_owned()),
                other => WdaError::StartFailed(other.to_string().into()),
            })
        };
        let mut cfg = tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await.map_err(|_| {
            WdaError::StartFailed(ictl_l10n::textf!(
                "查 WDA 安装信息超时（{} 秒）",
                "querying the WDA install info timed out ({} s)",
                LOOKUP_TIMEOUT.as_secs()
            ))
        })??;
        let env = cfg.runner_env.get_or_insert_with(plist::Dictionary::new);
        for (k, v) in launch_env(WDA_BIND_IP) {
            env.insert(k.into(), v.into());
        }

        let progress = Arc::new(Mutex::new(Progress::default()));
        let task = {
            let (provider, progress) = (provider.clone(), progress.clone());
            tokio::spawn(
                async move { XCUITestService::new(provider).run(cfg, &mut ErrorListener(progress), None).await },
            )
        };
        let mut runner = Self { task: Some(task) };
        let client = WdaClient::new(DeviceTransport::new(provider, WDA_PORT));

        let failure = |extra: Option<String>| {
            let p = progress.lock().unwrap_or_else(|e| e.into_inner());
            let mut text = p.errors.clone();
            text.extend(extra);
            let joined = text.join("; ");
            // 报错文字没收到、但 runner 停在等 automation mode 也算
            if is_automation_pin_error(&joined) || p.automation_wait.is_some() {
                WdaError::NeedsAutomationPin
            } else {
                WdaError::StartFailed(launch_hint(joined))
            }
        };

        let t0 = tokio::time::Instant::now();
        let mut deadline = t0 + timeout;
        let mut announced = false;
        let mut fallback_logged = false;
        loop {
            // runner 在等手机上输密码：等满它自己的 60 秒，期间输了密码就能直接就绪
            if let Some(since) = progress.lock().unwrap_or_else(|e| e.into_inner()).automation_wait {
                deadline = deadline.max(since + AUTOMATION_WAIT);
                if !announced {
                    announced = true;
                    tracing::info!(
                        "{}",
                        ictl_l10n::log_tr!(
                            "runner 在等手机上的「Enable UI Automation」密码",
                            "the runner is waiting for the “Enable UI Automation” passcode on the phone"
                        )
                    );
                }
            }
            let task = runner.task.as_mut().expect("XCTest 会话");
            if task.is_finished() {
                let r = task.await;
                let msg = match r {
                    Ok(Ok(())) => ictl_l10n::tr!("runner 提前结束", "the runner ended early").to_owned(),
                    Ok(Err(e)) => e.to_string(),
                    Err(e) => e.to_string(),
                };
                return Err(failure(Some(msg)));
            }
            let plan_started = progress.lock().unwrap_or_else(|e| e.into_inner()).plan_started;
            if !plan_started && t0.elapsed() >= PLAN_START_FALLBACK && !fallback_logged {
                fallback_logged = true;
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "{} 秒内没收到 runner 开始执行测试计划的回调，改为直接查 /status",
                        "No callback that the runner started the test plan within {} seconds; querying /status directly",
                        PLAN_START_FALLBACK.as_secs()
                    )
                );
            }
            if (plan_started || fallback_logged) && client.ready().await.unwrap_or(false) {
                return Ok((runner, client));
            }
            if tokio::time::Instant::now() >= deadline {
                runner.stop();
                return Err(
                    match failure(Some(
                        ictl_l10n::tr!("WDA 在限定时间内没有就绪", "WDA didn't become ready in time").to_owned(),
                    )) {
                        WdaError::StartFailed(m) => WdaError::NotReadyInTime(m),
                        e => e,
                    },
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// 接上一个本进程没有 XCTest 会话的 runner（后台启动的，或上一个守护进程启动后留下的）：等 `/status` ready。
    ///
    /// `log`：启动 runner **之前**打开的手机系统日志流。有它就能认出 runner 卡在「Enable UI Automation」密码框
    /// （testmanagerd 开始启用 automation mode 后迟迟没完成），像 `Self::start` 一样等满 runner 的 60 秒、
    /// 等不到报 [`WdaError::NeedsAutomationPin`]；没有就只能按超时报错
    pub async fn attach(
        transport: DeviceTransport,
        timeout: Duration,
        log: Option<LogStream>,
    ) -> Result<(Self, WdaClient<DeviceTransport>, serde_json::Value)> {
        Self::attach_for_pid(transport, timeout, log, None).await
    }

    /// Same as [`Self::attach`], ignoring `testmanagerd` automation-mode failures that name a different PID
    /// (for example a previous runner terminated by `KillExisting` right after the syslog stream was opened)
    pub async fn attach_for_pid(
        transport: DeviceTransport,
        timeout: Duration,
        log: Option<LogStream>,
        expected_pid: Option<u64>,
    ) -> Result<(Self, WdaClient<DeviceTransport>, serde_json::Value)> {
        let client = WdaClient::new(transport);
        let watching = log.is_some();
        let progress = Arc::new(Mutex::new(Progress::default()));
        let _watcher = log.map(|l| watch_automation(l, progress.clone(), expected_pid));
        let started = tokio::time::Instant::now();
        let mut deadline = started + timeout;
        let mut announced = false;
        loop {
            let (wait, failed) = {
                let p = progress.lock().unwrap_or_else(|e| e.into_inner());
                (p.automation_wait, p.errors.first().cloned())
            };
            // testmanagerd 启用 automation mode 失败：runner 起不来了（多半是密码框等超时或被取消）
            if let Some(e) = failed {
                tracing::info!("testmanagerd: {e}");
                return Err(WdaError::NeedsAutomationPin);
            }
            if let Some(since) = wait {
                deadline = deadline.max(since + AUTOMATION_WAIT);
                if !announced && since.elapsed() >= AUTOMATION_PROMPT_AFTER {
                    announced = true;
                    tracing::info!(
                        "{}",
                        ictl_l10n::log_tr!(
                            "后台启动的 runner 在等手机上的「Enable UI Automation」密码",
                            "the runner launched in the background is waiting for the “Enable UI Automation” passcode on the phone"
                        )
                    );
                }
            }
            if let Ok(status) = client.status().await
                && status["value"]["ready"] == true
            {
                #[cfg(feature = "debug-cmds")]
                let runner = Self { task: None };
                #[cfg(not(feature = "debug-cmds"))]
                let runner = Self { _private: () };
                return Ok((runner, client, status));
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                if wait.is_some() {
                    return Err(WdaError::NeedsAutomationPin);
                }
                return Err(WdaError::NotReadyInTime(if watching {
                    ictl_l10n::textf!(
                        "后台启动的 WDA {} 秒内没有就绪",
                        "WDA launched in the background wasn't ready within {} s",
                        timeout.as_secs()
                    )
                } else {
                    ictl_l10n::textf!(
                        "后台启动的 WDA {} 秒内没有就绪（手机重启后第一次启动要在手机上输入密码，允许 UI 自动化）",
                        "WDA launched in the background wasn't ready within {} s (after a reboot the phone asks for its passcode to allow UI automation)",
                        timeout.as_secs()
                    )
                }));
            }
            let delay =
                attach_poll_delay(now.saturating_duration_since(started)).min(deadline.saturating_duration_since(now));
            tokio::time::sleep(delay).await;
        }
    }

    /// runner 任务是否还活着。死了就算手机上的 WDA 还在响应也不能用。
    /// 后台启动的 runner 没有任务可看，总是 true，健康只看 `/status`
    pub fn alive(&self) -> bool {
        #[cfg(feature = "debug-cmds")]
        {
            self.task.as_ref().is_none_or(|t| !t.is_finished())
        }
        #[cfg(not(feature = "debug-cmds"))]
        {
            true
        }
    }

    /// 是不是后台启动、本进程没有 XCTest 会话的 runner
    pub fn detached(&self) -> bool {
        #[cfg(feature = "debug-cmds")]
        {
            self.task.is_none()
        }
        #[cfg(not(feature = "debug-cmds"))]
        {
            true
        }
    }

    /// 停掉 runner（即丢掉它，见 Drop）
    pub fn stop(self) {}
}

/// 丢掉就停：守护进程的后台启动任务可能在 start() 中途被取消，不能留下一个没人管的 XCTest 会话。
/// 后台启动的 runner 不停（它本来就不依赖本进程），要停得结束手机上的进程
impl Drop for WdaRunner {
    fn drop(&mut self) {
        #[cfg(feature = "debug-cmds")]
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_developer_hint_only_for_unexpected_response() {
        let m = launch_hint("unexpected response from device: unexpected response".into());
        // both languages carry the hint, whichever is current when it is made
        let (zh, en) = (m.get(ictl_l10n::Lang::Zh), m.get(ictl_l10n::Lang::En));
        assert!(
            zh.contains("VPN 与设备管理")
                && en.contains("VPN & Device Management")
                && zh.contains("iphone-control sign")
        );
        let m = m.to_string();
        assert_eq!(launch_hint("WDA 在限定时间内没有就绪".into()).to_string(), "WDA 在限定时间内没有就绪");
        // 守护进程据此决定要不要查证书、自动重签：带不带提示都认，兼容旧 unexpected response 和解开后的 NSError 文本
        assert!(launch_refused("unexpected response from device: unexpected response"));
        assert!(launch_refused(&m));
        assert!(launch_refused(
            "Unable to launch com.example.wda because it has an invalid code signature or has not been explicitly trusted"
        ));
        assert!(launch_refused("The identity used to sign the executable is no longer valid."));
        assert!(launch_refused("FBSOpenApplicationErrorDomain (code 3)"));
        assert!(!launch_refused("The operation couldn't be completed: RequestDenied (The device is locked.)"));
        assert!(!launch_refused("WDA 在限定时间内没有就绪"));
    }

    /// B3: `did_fail_to_bootstrap` wraps lock-screen errors in `IdeviceError::UnexpectedResponse`; locked/passcode
    /// must take precedence over `"unexpected response"` in both `launch_refused` and `launch_hint`.
    #[test]
    fn unexpected_response_wrapping_locked_or_passcode_is_not_launch_refused() {
        for locked_msg in [
            "unexpected response from device: test runner failed to bootstrap: Device Locked",
            "unexpected response from device: test runner failed to bootstrap: RequestDenied (The device is locked.)",
            "unexpected response from device: test runner failed to bootstrap: Passcode required to launch",
        ] {
            assert!(!launch_refused(locked_msg), "locked/passcode must not be treated as refused: {locked_msg}");
            let hinted = launch_hint(locked_msg.into());
            assert_eq!(hinted.get(ictl_l10n::Lang::Zh), locked_msg, "Zh hint must stay untouched");
            assert_eq!(hinted.get(ictl_l10n::Lang::En), locked_msg, "En hint must stay untouched");
        }
        let non_locked = "unexpected response from device: test runner failed to bootstrap: Unable to launch runner";
        assert!(launch_refused(non_locked));
        assert!(launch_hint(non_locked.into()).get(ictl_l10n::Lang::En).contains("VPN & Device Management"));
    }

    #[test]
    fn automation_signals_from_runner_debug_log() {
        // iOS 27.0.1 手机重启后真机日志（去掉时间和进程号前缀）
        let wait =
            "<XCTWaiter: 0x1089cebb0> entering wait loop for 60.00s with expectations: `enabling automation mode`";
        let done = "cleaning up enabling automation mode";
        let fail = "Failed to initialize for UI testing: Error Domain=com.apple.dt.XCTest.XCTFuture Code=1000 \
                    \"Timed out while enabling automation mode.\" UserInfo={NSLocalizedDescription=Timed out while enabling automation mode.}";
        assert_eq!(automation_signal(wait), Some(AutomationSignal::Waiting));
        assert_eq!(automation_signal(done), Some(AutomationSignal::Done));
        assert_eq!(automation_signal(fail), Some(AutomationSignal::Failed));
        assert!(is_automation_pin_error(fail));
        // 创建 future 那一行不算开始等待（已授权时也有）
        assert_eq!(automation_signal("Creating future for 'enabling automation mode' with timeout 60.00"), None);
        assert_eq!(automation_signal("Loading test bundle at: file:///..."), None);
    }

    #[test]
    fn automation_signals_from_testmanagerd_log() {
        // iOS 27.0.1 真机系统日志里 testmanagerd 的原文（已授权时这两行在同一秒）
        assert_eq!(testmanagerd_signal("Enabling Automation Mode..."), Some(AutomationSignal::Waiting));
        assert_eq!(testmanagerd_signal("Finished enabling Automation Mode"), Some(AutomationSignal::Done));
        // 失败的格式串来自开发者镜像 27A5228h 里的 testmanagerd
        for m in [
            "Failed to enable automation mode for test session with pid 3869: Error Domain=x Code=1",
            "Failed to enable Automation Mode: Error Domain=x Code=1",
        ] {
            assert_eq!(testmanagerd_signal(m), Some(AutomationSignal::Failed), "{m}");
        }
        for m in [
            "Test session with pid 3869 requesting automation mode",
            "Automation already enabled, nothing to do.",
            "Disabling Automation Mode...",
            "Finished disabling Automation Mode",
            "Added Automation Mode client <XCTestSession: 0x7a828cabc0> pid 3869. Total clients: 1",
        ] {
            assert_eq!(testmanagerd_signal(m), None, "{m}");
        }
        // Stale failure from a killed previous runner PID is ignored when expected_pid is known
        let stale = "Failed to enable automation mode for test session with pid 3869: Error Domain=x Code=1";
        assert_eq!(testmanagerd_signal_for_pid(stale, Some(4000)), None);
        assert_eq!(testmanagerd_signal_for_pid(stale, Some(3869)), Some(AutomationSignal::Failed));
        assert_eq!(testmanagerd_signal_for_pid(stale, None), Some(AutomationSignal::Failed));
        // PID-less failure still reports Failed regardless of expected_pid
        let generic = "Failed to enable Automation Mode: Error Domain=x Code=1";
        assert_eq!(testmanagerd_signal_for_pid(generic, Some(4000)), Some(AutomationSignal::Failed));
    }

    #[test]
    fn attach_poll_delay_ramps_from_100ms_to_200ms_to_500ms() {
        assert_eq!(attach_poll_delay(Duration::ZERO), Duration::from_millis(100));
        assert_eq!(attach_poll_delay(Duration::from_millis(999)), Duration::from_millis(100));
        assert_eq!(attach_poll_delay(Duration::from_secs(1)), Duration::from_millis(200));
        assert_eq!(attach_poll_delay(Duration::from_millis(2999)), Duration::from_millis(200));
        assert_eq!(attach_poll_delay(Duration::from_secs(3)), Duration::from_millis(500));
        assert_eq!(attach_poll_delay(Duration::from_secs(60)), Duration::from_millis(500));
    }

    #[tokio::test]
    async fn attach_for_pid_fast_early_poll_detects_ready_without_500ms_wait() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut count = 0u32;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 1024];
                if sock.read(&mut buf).await.unwrap_or(0) == 0 {
                    continue;
                }
                count += 1;
                let body = if count == 1 { r#"{"value":{"ready":false}}"# } else { r#"{"value":{"ready":true}}"# };
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                if count >= 2 {
                    break;
                }
            }
        });

        let t0 = std::time::Instant::now();
        let transport = DeviceTransport::for_test_tcp(addr);
        let (_runner, _client, status) =
            WdaRunner::attach_for_pid(transport, Duration::from_secs(3), None, Some(123)).await.unwrap();
        let elapsed = t0.elapsed();
        server.await.unwrap();

        assert_eq!(status["value"]["ready"], true);
        assert!(
            elapsed < Duration::from_millis(450),
            "early poll backoff should detect ready on 2nd poll (~100 ms), not wait 500 ms (took {elapsed:?})"
        );
    }
}
