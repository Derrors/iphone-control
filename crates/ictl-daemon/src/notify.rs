//! 通知：Bark、Telegram。同一事件去重（[`Dedup`]），恢复时推送一次。

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::config::NotifyConfig;

/// Why the previous daemon exited abnormally before this one started
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestartReason {
    /// The watchdog found no heartbeat progress for `silent_secs` and exited so the service manager restarts it
    Watchdog { silent_secs: u64 },
    /// The previous daemon disappeared without a clean shutdown (crash, OOM, SIGKILL, power loss)
    Unexpected,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Event {
    ResignFailed(String),
    SessionExpired(String),
    NeedsAutomationPin,
    WdaRecovered,
    UnlockDisabled,
    WifiIdentity(String),
    WifiOffline {
        minutes: u64,
    },
    DeviceOffline {
        minutes: u64,
    },
    DeviceOnline {
        minutes: u64,
    },
    /// 签名时新建了证书；`revoked`：团队里证书满了，还吊销了一张旧的
    CertificateChanged {
        revoked: bool,
    },
    /// 上一次守护进程异常退出或由看门狗触发重启，重启后由新进程自感知并告警（带持久化防风暴冷却）
    DaemonRestarted {
        reason: RestartReason,
        /// 近 1 小时内异常重启总次数（含本次）
        recent: u32,
        /// 自上次通知后在冷却期内被合并的异常重启次数
        suppressed: u32,
    },
    /// AI 任务里一个确认问题过了 [`ictl_tasks::UNANSWERED_AFTER`] 还没人答（人可能没在看控制台）。只带标题和要做的事，
    /// 不带确认详情：详情可能引用要发出去的内容，不经第三方通知服务
    TaskWaiting {
        title: String,
        action: String,
    },
    /// 来电/通话保护触发：已阻止操作并暂停 AI 任务。只带任务标题（或“独立操作”），严禁携带来电人姓名/号码等 PII
    CallPaused {
        title: String,
    },
    /// `iphone_wait_auth` 请求人工完成 Face ID / 验证码 / 登录等认证。`reason` 须经脱敏与截断，绝不经第三方转发明文敏感信息
    AuthRequired {
        title: String,
        reason: String,
    },
}

/// Which device a notification is about: its name for the title, and its kind for the words iOS itself shows
/// (the passcode prompt says “iPad passcode” on an iPad)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub kind: &'static str,
}

impl Target {
    /// The device as the daemon knows it; without its details, the device in general
    pub fn of(info: Option<&ictl_device::DeviceInfo>) -> Self {
        let Some(i) = info else {
            return Self { name: ictl_l10n::tr!("设备", "Device").into(), kind: "iPhone" };
        };
        let kind = if i.product_type.starts_with("iPad") {
            "iPad"
        } else if i.product_type.starts_with("iPod") {
            "iPod"
        } else {
            "iPhone"
        };
        let name = i.name.trim();
        Self { name: if name.is_empty() { kind.into() } else { name.into() }, kind }
    }

    /// For `notify-test`
    pub fn sample() -> Self {
        Self { name: "iPhone".into(), kind: "iPhone" }
    }
}

impl Event {
    /// 去重用的键：同一类事件只推一次，直到被对应的恢复事件清掉或过了冷却时间
    fn key(&self) -> &'static str {
        match self {
            Self::ResignFailed(_) => "resign",
            Self::SessionExpired(_) => "session",
            Self::NeedsAutomationPin => "pin",
            Self::WdaRecovered => "pin-recovered",
            Self::UnlockDisabled => "unlock",
            Self::WifiIdentity(_) => "wifi-identity",
            Self::WifiOffline { .. } | Self::DeviceOffline { .. } => "offline",
            Self::DeviceOnline { .. } => "online",
            Self::CertificateChanged { .. } => "cert",
            Self::DaemonRestarted { .. } => "daemon",
            Self::TaskWaiting { .. } => "task-waiting",
            Self::CallPaused { .. } => "call-paused",
            Self::AuthRequired { .. } => "auth-required",
        }
    }

    /// 每类事件一个样例（`iphone-control notify-test` 用），顺序与枚举一致
    pub fn samples() -> Vec<Event> {
        vec![
            Self::ResignFailed(
                ictl_l10n::tr!("（测试）苹果服务器返回错误", "(test) Apple's server returned an error").into(),
            ),
            Self::SessionExpired(ictl_l10n::tr!("（测试）令牌已过期", "(test) the token expired").into()),
            Self::NeedsAutomationPin,
            Self::WdaRecovered,
            Self::UnlockDisabled,
            Self::DeviceOffline { minutes: 10 },
            Self::DeviceOnline { minutes: 12 },
            Self::CertificateChanged { revoked: true },
            Self::DaemonRestarted { reason: RestartReason::Watchdog { silent_secs: 600 }, recent: 1, suppressed: 0 },
            Self::TaskWaiting {
                title: ictl_l10n::tr!("（测试）给妈妈发消息", "(test) Message Mom").into(),
                action: ictl_l10n::tr!("发送消息", "Send a message").into(),
            },
            Self::CallPaused { title: ictl_l10n::tr!("（测试）给妈妈发消息", "(test) Message Mom").into() },
            Self::AuthRequired {
                title: ictl_l10n::tr!("（测试）登录银行 App", "(test) Sign in to banking app").into(),
                reason: ictl_l10n::tr!("（测试）需要完成 Face ID 认证", "(test) Complete Face ID authentication")
                    .into(),
            },
        ]
    }

    /// 样例的短名，`notify-test <名字>` 只发这一类
    pub fn sample_name(&self) -> &'static str {
        self.key()
    }

    /// `t`: the device it is about (titles name it; the passcode prompt is called what iOS calls it there)
    pub fn title_body(&self, t: &Target) -> (String, String) {
        let (name, kind) = (&t.name, t.kind);
        match self {
            Self::WifiIdentity(udid) => (ictl_l10n::tr!("Wi-Fi 连接已停用", "Wi-Fi connection blocked").into(), format!("{udid}: {}", crate::wifi::identity_message())),
            Self::WifiOffline { minutes } => (ictl_l10n::trf!("{name} Wi-Fi 离线", "{name} offline on Wi-Fi"), ictl_l10n::trf!("已离线 {minutes} 分钟。可能锁屏休眠了，请唤醒或插线。", "Unreachable for {minutes} minutes. Wake the phone or reconnect USB.")),
            Self::ResignFailed(why) => (
                ictl_l10n::trf!("{name} WDA 重签失败", "{name}: re-signing WDA failed"),
                ictl_l10n::trf!("{why}\n描述文件过期后 WDA 将无法启动(截图/点击的 HID 路线不受影响)。\n排查: iphone-control doctor", "{why}\nOnce the provisioning profile expires WDA can't start (the HID path for screenshots/taps is not affected).\nTroubleshoot: iphone-control doctor"),
            ),
            Self::SessionExpired(why) => (
                ictl_l10n::tr!("Apple ID 会话已失效", "Apple ID session expired").into(),
                ictl_l10n::trf!("{why}\n下次重签前需要重新登录: iphone-control login", "{why}\nSign in again before the next re-sign: iphone-control login"),
            ),
            Self::NeedsAutomationPin => (
                ictl_l10n::trf!("{name} 需要输入锁屏密码", "{name} needs the passcode"),
                ictl_l10n::trf!("设备重启后要启用 UI 自动化:请解锁 {kind},在「为 XCTest 输入 {kind} 密码」弹窗里输入锁屏密码。弹窗没出现或已关闭的话,1 分钟内会重新弹出。", "After a reboot, UI automation has to be enabled: unlock the {kind} and enter the passcode in the “Enter {kind} passcode for XCTest” prompt. If the prompt didn't appear or was dismissed, it comes back within a minute."),
            ),
            Self::WdaRecovered => (ictl_l10n::trf!("{name} WDA 已恢复", "{name}: WDA is back"), ictl_l10n::tr!("已输入密码,WDA 重新就绪,可以正常操作了。", "Passcode entered, WDA is ready again and everything works.").into()),
            Self::UnlockDisabled => (
                ictl_l10n::trf!("{name} 自动解锁失败,已停用", "{name}: auto-unlock failed and was disabled"),
                ictl_l10n::tr!("整串密码输完手机仍锁着(可能密码配置不对),或输入途中出错、无法确认密码是否已提交。为免累计输错,自动解锁已停用。\n请人工解锁手机、核对密码(iphone-control passcode set),再运行 iphone-control unlock-reset。", "The phone stayed locked after entering the whole passcode (the configured passcode may be wrong), or an error happened while entering it so it's unclear whether it was submitted. Auto-unlock is now disabled so wrong attempts don't pile up.\nUnlock the phone by hand, check the passcode (iphone-control passcode set), then run iphone-control unlock-reset.").into(),
            ),
            Self::DeviceOffline { minutes } => (
                ictl_l10n::trf!("{name} 已离线 {minutes} 分钟", "{name} offline for {minutes} minutes"),
                ictl_l10n::tr!("连不上手机:检查 USB 线、手机是否没电关机。重新连上后会自动恢复。", "Can't reach the phone: check the USB cable and whether the phone ran out of battery. It recovers automatically once reconnected.").into(),
            ),
            Self::DeviceOnline { minutes } => (ictl_l10n::trf!("{name} 已重新连上", "{name} reconnected"), ictl_l10n::trf!("离线约 {minutes} 分钟,正在自动恢复。", "Offline for about {minutes} minutes, recovering automatically.")),
            Self::CertificateChanged { revoked: true } => (
                ictl_l10n::tr!("签名证书换了,旧证书已被吊销", "Signing certificate replaced, an old one was revoked").into(),
                ictl_l10n::tr!("这次签名新建了证书;免费 Apple ID 最多两张,满了就吊销了一张旧的。用旧证书签的 WDA(可能在别的设备,或用同一个 Apple ID 的其他机器、其他侧载工具上)起不来了:这里控制的设备切过去时会自动重签,也可以运行 iphone-control sign。", "This signing created a new certificate; a free Apple ID holds at most two, so an old one was revoked. WDA signed with it (maybe on other devices, or on other machines or sideloading tools using the same Apple ID) won't start any more: devices controlled here are re-signed automatically when you switch to them, or run iphone-control sign.").into(),
            ),
            Self::CertificateChanged { revoked: false } => (
                ictl_l10n::tr!("签名证书换了", "Signing certificate replaced").into(),
                ictl_l10n::tr!("这次签名新建了证书(第一次在这台机器上签名,或原来的证书已被别处吊销)。之前用别的证书签的设备,WDA 起不来时会自动重签,也可以运行 iphone-control sign。", "This signing created a new certificate (the first signing on this machine, or the previous one was revoked elsewhere). Devices signed with another certificate are re-signed automatically when their WDA won't start, or run iphone-control sign.").into(),
            ),
            Self::TaskWaiting { title, action } => {
                let title = short(title, 80);
                let action = short(action, 80);
                (
                    ictl_l10n::trf!("{name}：AI 任务在等你确认", "{name}: an AI task is waiting for you"),
                    ictl_l10n::trf!(
                        "任务「{title}」要做：{action}\n打开控制台同意或拒绝；若启用了超时，未答复的任务会自动拒绝。",
                        "Task “{title}” wants to: {action}\nOpen the viewer to approve or reject it; if a timeout is enabled, unanswered tasks are automatically denied."
                    ),
                )
            }
            Self::CallPaused { title } => {
                let title = short(title, 80);
                (
                    ictl_l10n::trf!("{name}：来电保护已暂停操作", "{name}: paused by incoming-call guard"),
                    ictl_l10n::trf!(
                        "检测到手机来电或通话界面，已暂停「{title}」并阻止操作，避免误点接听/挂断。通话结束后请在控制台恢复任务。",
                        "Detected an incoming or active call; paused “{title}” and blocked actions to avoid accidental taps. Resume the task in the viewer after the call."
                    ),
                )
            }
            Self::AuthRequired { title, reason } => {
                let title = short(title, 80);
                let reason = short(&ictl_ui::redact::redact_diagnostics(reason).0, 120);
                (
                    ictl_l10n::trf!("{name}：需要你手动完成认证", "{name}: manual authentication required"),
                    ictl_l10n::trf!(
                        "「{title}」等待人工认证：{reason}\n请在手机上完成 Face ID / 验证码 / 登录操作，完成后自动化会自动继续。",
                        "“{title}” is waiting for manual authentication: {reason}\nComplete Face ID / verification / sign-in on the phone; automation will resume automatically once finished."
                    ),
                )
            }
            Self::DaemonRestarted { reason, recent, suppressed } => {
                let extra = if *suppressed > 0 && *recent > *suppressed {
                    ictl_l10n::trf!(
                        "\n冷却期内已合并 {suppressed} 次异常重启（近 1 小时共 {recent} 次）；如持续发生请排查循环崩溃。",
                        "\n{suppressed} earlier abnormal restart(s) were suppressed during cooldown ({recent} in the last hour); check for a crash loop if this keeps happening."
                    )
                } else if *suppressed > 0 {
                    ictl_l10n::trf!(
                        "\n自上次通知起冷却期内已合并 {suppressed} 次异常重启；如持续发生请排查循环崩溃。",
                        "\n{suppressed} earlier abnormal restart(s) were suppressed since the previous alert; check for a crash loop if this keeps happening."
                    )
                } else if *recent > 1 {
                    ictl_l10n::trf!(
                        "\n近 1 小时内已异常重启 {recent} 次。",
                        "\n{recent} abnormal restarts in the last hour."
                    )
                } else {
                    String::new()
                };
                match reason {
                    RestartReason::Watchdog { silent_secs } => (
                        ictl_l10n::tr!("守护进程卡死，已由看门狗重启", "Daemon stuck, restarted by watchdog").into(),
                        ictl_l10n::trf!(
                            "上一个守护进程已 {silent_secs} 秒没有进展，看门狗退出后已由后台服务重新拉起。{extra}\n排查：iphone-control status（或查看 logs/daemon.log）",
                            "The previous daemon made no progress for {silent_secs} s; the watchdog exited and the service restarted it.{extra}\nCheck: iphone-control status (or logs/daemon.log)"
                        ),
                    ),
                    RestartReason::Unexpected => (
                        ictl_l10n::tr!("守护进程异常退出后已重启", "Daemon restarted after unexpected exit").into(),
                        ictl_l10n::trf!(
                            "上一个守护进程未正常关闭就退出了（可能是崩溃、被系统终止或主机断电），现已重新启动。{extra}\n排查：iphone-control status（或查看 logs/daemon.log）",
                            "The previous daemon exited without shutting down cleanly (crash, killed by the OS, or power loss) and has been restarted.{extra}\nCheck: iphone-control status (or logs/daemon.log)"
                        ),
                    ),
                }
            }
        }
    }
}

/// `s` on one line, cut to `max` characters
fn short(s: &str, max: usize) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line,
    }
}

/// 事件去重：同一键在冷却期内只放行一次；`clear` 后可以再次放行
#[derive(Debug, Default)]
pub struct Dedup {
    sent: HashMap<&'static str, Instant>,
}

/// 冷却：重签失败、会话失效 20 小时内不重复推；异常重启 30 分钟冷却（持久化防风暴）；其余等恢复事件清除
fn cooldown(e: &Event) -> Option<Duration> {
    match e {
        Event::ResignFailed(_) | Event::SessionExpired(_) => Some(Duration::from_secs(20 * 3600)),
        Event::DaemonRestarted { .. } => Some(crate::watchdog::ALERT_COOLDOWN),
        // 证书每换一次都要知道
        Event::WifiIdentity(_)
        | Event::WdaRecovered
        | Event::DeviceOnline { .. }
        | Event::CertificateChanged { .. } => Some(Duration::ZERO),
        // each question is told once by the task (`ictl_tasks::Unanswered`), and every one of them waits for an answer
        Event::TaskWaiting { .. } => Some(Duration::ZERO),
        // call guard uses a 60 s storm-prevention cooldown so repeated retries during the same call don't spam
        Event::CallPaused { .. } => Some(Duration::from_secs(60)),
        // every explicit `iphone_wait_auth` call needs to reach the human immediately
        Event::AuthRequired { .. } => Some(Duration::ZERO),
        // each device is disabled once (it isn't unlocked again until unlock-reset), and another device failing later
        // must be told too
        Event::UnlockDisabled => Some(Duration::ZERO),
        _ => None,
    }
}

impl Dedup {
    pub fn should_send(&mut self, e: &Event, now: Instant) -> bool {
        let key = e.key();
        let ok = match (self.sent.get(key), cooldown(e)) {
            (None, _) => true,
            (Some(_), Some(cd)) if cd.is_zero() => true,
            (Some(t), Some(cd)) => now.duration_since(*t) >= cd,
            (Some(_), None) => false,
        };
        if ok {
            self.sent.insert(key, now);
        }
        ok
    }

    pub fn clear(&mut self, key: &'static str) {
        self.sent.remove(key);
    }

    /// 之前是否推过（用来决定恢复时要不要推「已恢复」）
    pub fn was_sent(&self, key: &'static str) -> bool {
        self.sent.contains_key(key)
    }
}

const NOTIFY_TIMEOUT: Duration = Duration::from_secs(20);

/// 复用同一个通知 HTTP 客户端（TLS 配置与连接池）；仅在成功构建后写入 `OnceLock`，
/// 避免偶发构建失败被永久锁死在静态槽中。
static NOTIFY_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn get_or_try_init_client<T, E>(slot: &OnceLock<T>, build: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
    if let Some(client) = slot.get() {
        return Ok(client);
    }
    let client = build()?;
    Ok(slot.get_or_init(|| client))
}

fn notify_client() -> Result<&'static reqwest::Client, reqwest::Error> {
    get_or_try_init_client(&NOTIFY_CLIENT, || reqwest::Client::builder().timeout(NOTIFY_TIMEOUT).build())
}

/// 实际发送，返回成功的渠道数。失败只记日志，不影响守护进程
pub async fn send(cfg: &NotifyConfig, title: &str, body: &str) -> usize {
    let client = match notify_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("通知客户端创建失败：{e}", "Creating the notification client failed: {e}")
            );
            return 0;
        }
    };
    send_with(client, cfg, title, body).await
}

async fn send_with(client: &reqwest::Client, cfg: &NotifyConfig, title: &str, body: &str) -> usize {
    let mut ok = 0;
    if let (Some(token), Some(chat)) = (&cfg.tg_bot_token, &cfg.tg_chat_id) {
        let r = client
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .form(&[("chat_id", chat.as_str()), ("text", &format!("{title}\n{body}"))])
            .send()
            .await
            .and_then(|r| r.error_for_status());
        match r {
            Ok(_) => ok += 1,
            Err(e) => tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("Telegram 发送失败：{}", "Sending via Telegram failed: {}", e.without_url())
            ),
        }
    }
    if let Some(key) = &cfg.bark_key {
        let r = client
            .post(format!("{}/{key}", cfg.bark_server.trim_end_matches('/')))
            .form(&[("title", title), ("body", body), ("group", "iPhone")])
            .send()
            .await
            .and_then(|r| r.error_for_status());
        match r {
            Ok(_) => ok += 1,
            Err(e) => tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("Bark 发送失败：{}", "Sending via Bark failed: {}", e.without_url())
            ),
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_cover_every_event_kind_once() {
        let names: Vec<&str> = Event::samples().iter().map(|e| e.sample_name()).collect();
        let mut uniq = names.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), names.len());
        // 新增事件时这里的数字要跟着改，提醒同时补样例
        assert_eq!(names.len(), 12);
    }

    #[test]
    fn call_paused_has_60s_cooldown_and_auth_required_redacts_and_passes() {
        let mut d = Dedup::default();
        let t = Instant::now();
        let cp = Event::CallPaused { title: "支付账单".into() };
        assert!(d.should_send(&cp, t));
        assert!(!d.should_send(&cp, t + Duration::from_secs(30)));
        assert!(d.should_send(&cp, t + Duration::from_secs(61)));

        let ar = Event::AuthRequired {
            title: "登录".into(),
            reason: format!("Authorization: Bearer secret-token-123456 验证码 482910 {}", "验证".repeat(90)),
        };
        assert!(d.should_send(&ar, t));
        assert!(d.should_send(&ar, t), "AuthRequired must have zero cooldown");
        let (title, body) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || ar.title_body(&Target::sample()));
        assert!(title.contains("认证"), "{title}");
        assert!(!body.contains("secret-token-123456"), "AuthRequired must redact bearer token: {body}");
        assert!(!body.contains("482910"), "AuthRequired must redact OTP code: {body}");
        assert!(body.contains('…'), "long AuthRequired reason must be truncated: {body}");
    }

    #[test]
    fn same_event_is_sent_once_until_cleared() {
        let mut d = Dedup::default();
        let t = Instant::now();
        assert!(d.should_send(&Event::NeedsAutomationPin, t));
        assert!(!d.should_send(&Event::NeedsAutomationPin, t + Duration::from_secs(3600)));
        d.clear("pin");
        assert!(d.should_send(&Event::NeedsAutomationPin, t));
    }

    #[test]
    fn resign_failure_has_20h_cooldown() {
        let mut d = Dedup::default();
        let t = Instant::now();
        assert!(d.should_send(&Event::ResignFailed("x".into()), t));
        assert!(!d.should_send(&Event::ResignFailed("y".into()), t + Duration::from_secs(19 * 3600)));
        assert!(d.should_send(&Event::ResignFailed("z".into()), t + Duration::from_secs(21 * 3600)));
    }

    #[test]
    fn every_unanswered_question_is_told_with_a_short_one_line_title() {
        let mut d = Dedup::default();
        let t = Instant::now();
        let e = Event::TaskWaiting {
            title: format!("给妈妈\n发消息{}", "很".repeat(200)), action: "发送消息".into()
        };
        assert!(d.should_send(&e, t));
        assert!(d.should_send(&e, t), "each question waits for its own answer");
        let (title, body) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || e.title_body(&Target::sample()));
        assert!(title.starts_with("iPhone"), "{title}");
        assert!(body.contains("「给妈妈 发消息") && body.contains("…」") && body.contains("发送消息"), "{body}");
        assert!(body.chars().count() < 200, "{body}");
    }

    #[test]
    fn unanswered_confirmation_notifications_explain_timeout_without_indefinite_claim() {
        let e = Event::TaskWaiting { title: "发消息".into(), action: "发送消息".into() };
        let (title, zh) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || e.title_body(&Target::sample()));
        assert!(title.starts_with("iPhone"), "{title}");
        assert!(zh.contains("若启用了超时") && zh.contains("自动拒绝"), "{zh}");
        assert!(!zh.contains("一直等"), "{zh}");

        let (_, en) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || e.title_body(&Target::sample()));
        assert!(en.contains("if a timeout is enabled") && en.contains("automatically denied"), "{en}");
        assert!(!en.contains("waits until you answer"), "{en}");
    }

    #[test]
    fn recovery_events_always_pass() {
        let mut d = Dedup::default();
        let t = Instant::now();
        assert!(d.should_send(&Event::WdaRecovered, t));
        assert!(d.should_send(&Event::WdaRecovered, t));
    }

    #[test]
    fn texts_match_toolkit() {
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            let t = Target::sample();
            assert_eq!(Event::NeedsAutomationPin.title_body(&t).0, "iPhone 需要输入锁屏密码");
            assert_eq!(Event::DeviceOffline { minutes: 10 }.title_body(&t).0, "iPhone 已离线 10 分钟");
        });
    }

    /// The device by its name, and iOS's own words for an iPad
    #[test]
    fn a_notification_names_its_device() {
        let info = |name: &str, product_type: &str| ictl_device::DeviceInfo {
            name: name.into(),
            product_type: product_type.into(),
            ..Default::default()
        };
        let ipad = Target::of(Some(&info("客厅的iPad", "iPad11,1")));
        assert_eq!((ipad.name.as_str(), ipad.kind), ("客厅的iPad", "iPad"));
        let (title, body) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || Event::NeedsAutomationPin.title_body(&ipad));
        assert_eq!(title, "客厅的iPad 需要输入锁屏密码");
        assert!(body.contains("为 XCTest 输入 iPad 密码") && !body.contains("iPhone"), "{body}");
        assert_eq!(Target::of(Some(&info("", "iPhone16,2"))).name, "iPhone", "no name: its kind");
        let unknown = ictl_l10n::with_lang(ictl_l10n::Lang::En, || Target::of(None));
        assert_eq!(unknown.name, "Device");
        let (title, _) =
            ictl_l10n::with_lang(ictl_l10n::Lang::En, || Event::DeviceOffline { minutes: 3 }.title_body(&ipad));
        assert_eq!(title, "客厅的iPad offline for 3 minutes");
    }

    #[test]
    fn daemon_restarted_messages_render_both_reasons_and_storm_counts() {
        let t = Target::sample();
        let (title, body) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            Event::DaemonRestarted { reason: RestartReason::Watchdog { silent_secs: 615 }, recent: 1, suppressed: 0 }
                .title_body(&t)
        });
        assert!(title.contains("看门狗"), "{title}");
        assert!(body.contains("615") && !body.contains("合并") && !body.contains("近 1 小时"), "{body}");

        let (title, body) = ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            Event::DaemonRestarted { reason: RestartReason::Unexpected, recent: 11, suppressed: 9 }.title_body(&t)
        });
        assert!(title.contains("unexpected exit"), "{title}");
        assert!(body.contains("9 earlier abnormal restart") && body.contains("11 in the last hour"), "{body}");

        let (_, body) = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            Event::DaemonRestarted { reason: RestartReason::Unexpected, recent: 3, suppressed: 0 }.title_body(&t)
        });
        assert!(body.contains("近 1 小时内已异常重启 3 次"), "{body}");

        // Memory Dedup uses the same 30-minute cooldown as persistent throttling.
        let mut d = Dedup::default();
        let now = Instant::now();
        let ev = Event::DaemonRestarted { reason: RestartReason::Unexpected, recent: 1, suppressed: 0 };
        assert!(d.should_send(&ev, now));
        assert!(!d.should_send(&ev, now + Duration::from_secs(10 * 60)));
        assert!(d.should_send(&ev, now + crate::watchdog::ALERT_COOLDOWN));
    }

    #[tokio::test]
    async fn notify_client_reuses_same_instance_retries_after_error_and_pools_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // rustls 0.23.48+ deprecated ring::default_provider (no PQ support); intentionally kept per Cargo.toml.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        // 1. Failed init must not poison OnceLock; subsequent success is cached and reused without rebuilding.
        let slot: OnceLock<u32> = OnceLock::new();
        let mut builds = 0usize;
        let err = get_or_try_init_client(&slot, || {
            builds += 1;
            Err::<u32, _>("transient")
        })
        .unwrap_err();
        assert_eq!(err, "transient");
        assert!(slot.get().is_none(), "failed build must leave OnceLock uninitialized");
        assert_eq!(builds, 1);

        let first = get_or_try_init_client(&slot, || {
            builds += 1;
            Ok::<u32, &str>(42)
        })
        .unwrap();
        let second = get_or_try_init_client(&slot, || {
            builds += 1;
            Ok::<u32, &str>(99)
        })
        .unwrap();
        assert!(std::ptr::eq(first, second));
        assert_eq!(*first, 42);
        assert_eq!(builds, 2, "cached slot must not call builder again");

        // 2. Production `NOTIFY_CLIENT` returns the same static `&reqwest::Client` across calls.
        let c1 = notify_client().unwrap();
        let c2 = notify_client().unwrap();
        assert!(std::ptr::eq(c1, c2), "notify_client must reuse the same static reqwest::Client");
        assert_eq!(send(&NotifyConfig::default(), "t", "b").await, 0);

        // 3. Reused client pools HTTP/1.1 keep-alive connections across consecutive `send_with` calls.
        async fn read_one_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let head_end = loop {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed keep-alive connection early");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let content_len: usize = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < head_end + content_len {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "unexpected EOF while reading request body");
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = String::from_utf8_lossy(&buf[head_end..head_end + content_len]).into_owned();
            (head, body)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Accept only a single TCP connection: both requests must reuse it via keep-alive.
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            for _ in 0..2 {
                let req = read_one_http_request(&mut stream).await;
                seen.push(req);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok")
                    .await
                    .unwrap();
                stream.flush().await.unwrap();
            }
            seen
        });

        let pooled_slot: OnceLock<reqwest::Client> = OnceLock::new();
        let build_pooled = || reqwest::Client::builder().no_proxy().timeout(NOTIFY_TIMEOUT).build();
        let cfg = NotifyConfig {
            bark_server: format!("http://{addr}"),
            bark_key: Some("test-key".into()),
            ..Default::default()
        };
        let client_a = get_or_try_init_client(&pooled_slot, build_pooled).unwrap();
        let client_b = get_or_try_init_client(&pooled_slot, build_pooled).unwrap();
        assert!(std::ptr::eq(client_a, client_b));

        let sent1 = tokio::time::timeout(Duration::from_secs(5), send_with(client_a, &cfg, "t1", "b1"))
            .await
            .expect("first Bark send timed out");
        let sent2 = tokio::time::timeout(Duration::from_secs(5), send_with(client_b, &cfg, "t2", "b2"))
            .await
            .expect("second Bark send must reuse the keep-alive TCP connection");
        assert_eq!((sent1, sent2), (1, 1));

        let seen = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0.starts_with("POST /test-key "), "unexpected head 0: {}", seen[0].0);
        assert_eq!(seen[0].1, "title=t1&body=b1&group=iPhone");
        assert!(seen[1].0.starts_with("POST /test-key "), "unexpected head 1: {}", seen[1].0);
        assert_eq!(seen[1].1, "title=t2&body=b2&group=iPhone");
    }
}
