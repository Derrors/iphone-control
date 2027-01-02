//! Guided phone setup: USB detection, pairing, Developer Mode, signing WDA or native iOS 27 readiness.

use std::path::Path;
use std::time::Duration;

use anyhow::bail;
use ictl_protocol::Request;

use crate::Cli;
use crate::account::login;
use crate::client::{account_dir, ask, devices_dir, print_text_expecting, snapshot, target_device};
use ictl_protocol::{Response, SetupStepKind};

/// 每隔 `every` 检查一次，直到 `check` 返回 true 或超时
pub(crate) async fn wait_until<F, Fut>(timeout: Duration, every: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(every).await;
    }
}

const DEFAULT_PAIR_TIMEOUT: Duration = Duration::from_secs(300);
const PAIR_POLL_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairOutcome {
    AlreadyPaired,
    Paired,
    Pending,
}

/// What [`wait_for_pair_with`] has to tell the user meanwhile.
enum PairNote<'a> {
    /// The phone waits for the user, said once: it shows the Trust prompt, or is locked and can't show it yet.
    Confirm,
    Error(&'a anyhow::Error),
}

fn trust_prompt() -> &'static str {
    ictl_l10n::tr!(
        "  解锁手机，弹出「要信任此电脑吗？」时点「信任」，再输入锁屏密码。",
        "  Unlock the phone, tap “Trust” when it asks “Trust This Computer?”, and enter the passcode."
    )
}

async fn is_paired_with<F, Fut>(step: &mut F) -> anyhow::Result<bool>
where
    F: FnMut(SetupStepKind) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    match step(SetupStepKind::PairStatus).await?.as_str() {
        "paired" => Ok(true),
        "unpaired" => Ok(false),
        other => bail!(
            "{}",
            ictl_l10n::trf!(
                "查询配对状态返回了意外的结果：{other}",
                "Checking pairing status returned an unexpected result: {other}"
            )
        ),
    }
}

/// Checks `PairStatus` before calling `Pair` so trusting the phone externally (e.g. in Finder)
/// finishes without generating a new keypair and popping a second Trust prompt.
async fn attempt_pair_with<F, Fut>(step: &mut F) -> anyhow::Result<PairOutcome>
where
    F: FnMut(SetupStepKind) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    if is_paired_with(step).await? {
        return Ok(PairOutcome::AlreadyPaired);
    }
    match step(SetupStepKind::Pair).await?.as_str() {
        "paired" => Ok(PairOutcome::Paired),
        "pending" => Ok(PairOutcome::Pending),
        other => bail!(
            "{}",
            ictl_l10n::trf!("配对返回了意外的状态：{other}", "Pairing returned an unexpected status: {other}")
        ),
    }
}

/// Recognizes pairing-denial errors from both this version and older daemons (which emit the
/// earlier wording without the `UserDeniedPairing` token).
fn is_pairing_denied_message(msg: &str) -> bool {
    msg.contains("UserDeniedPairing")
        || msg.contains("用户在手机上拒绝了配对")
        || msg.contains("Pairing was declined on the phone")
}

/// Recognizes errors that retrying `Pair` cannot fix during a non-interactive wait.
fn is_non_retryable_pair_error(msg: &str) -> bool {
    is_pairing_denied_message(msg)
        || msg.contains("此操作需要 USB 连接")
        || msg.contains("This operation requires a USB connection")
}

/// Polls pairing until paired or `deadline`, which also cuts short an attempt that is still running;
/// `Pending` means the deadline passed. When `fail_fast` is true a non-retryable error such as
/// `UserDeniedPairing` or `UsbRequired` ends it; any other error is retried, the first attempt's included.
/// Consecutive duplicate errors are noted once so persistent failures don't spam stderr.
async fn wait_for_pair_with<F, Fut, N>(
    deadline: tokio::time::Instant,
    every: Duration,
    fail_fast: bool,
    mut step: F,
    mut note: N,
) -> anyhow::Result<PairOutcome>
where
    F: FnMut(SetupStepKind) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
    N: FnMut(PairNote),
{
    let mut last_error: Option<String> = None;
    let mut asked = false;
    loop {
        let Ok(attempt) = tokio::time::timeout_at(deadline, attempt_pair_with(&mut step)).await else {
            return Ok(PairOutcome::Pending);
        };
        match attempt {
            Ok(PairOutcome::Pending) => {
                last_error = None;
                if !std::mem::replace(&mut asked, true) {
                    note(PairNote::Confirm);
                }
            }
            Ok(done) => return Ok(done),
            Err(e) if fail_fast && is_non_retryable_pair_error(&e.to_string()) => return Err(e),
            Err(e) => {
                let msg = e.to_string();
                if last_error.as_deref() != Some(msg.as_str()) {
                    note(PairNote::Error(&e));
                    last_error = Some(msg);
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(PairOutcome::Pending);
        }
        tokio::time::sleep(every.min(deadline - now)).await;
    }
}

/// Non-interactive `iphone-control pair [--device DEVICE] [--wait [--timeout SECS]]`.
pub(crate) async fn pair_cmd(
    cli: &Cli,
    device: Option<&str>,
    wait: bool,
    timeout_secs: Option<u64>,
) -> anyhow::Result<()> {
    let timeout = timeout_secs.map(Duration::from_secs).unwrap_or(DEFAULT_PAIR_TIMEOUT);
    let deadline = tokio::time::Instant::now().checked_add(timeout).ok_or_else(|| {
        anyhow::anyhow!("{}", ictl_l10n::tr!("配对等待超时时间过大", "The pairing wait timeout is too large"))
    })?;
    let socket = &cli.socket;
    let target = if wait {
        // --wait: the deadline bounds the lookup too, not only the pairing wait
        tokio::time::timeout_at(deadline, target_device(socket, &cli.data_dir, device)).await.map_err(|_| {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::trf!("{} 秒内没完成配对", "Pairing not completed within {} seconds", timeout.as_secs())
            )
        })??
    } else {
        target_device(socket, &cli.data_dir, device).await?
    };
    println!("{}", ictl_l10n::trf!("  手机 {}", "  Phone {}", ictl_daemon::core::device_label(&target)));

    let mut step = |kind| setup_step(socket, &cli.data_dir, &target.udid, kind);
    let outcome = if wait {
        wait_for_pair_with(deadline, PAIR_POLL_EVERY, true, step, |n| match n {
            PairNote::Confirm => println!("{}", trust_prompt()),
            PairNote::Error(e) => eprintln!("  {e}"),
        })
        .await?
    } else {
        attempt_pair_with(&mut step).await?
    };
    match outcome {
        PairOutcome::AlreadyPaired => println!("{}", ictl_l10n::tr!("  已配对", "  Already paired")),
        PairOutcome::Paired => println!("{}", ictl_l10n::tr!("  配对成功", "  Paired")),
        PairOutcome::Pending if wait => bail!(
            "{}",
            ictl_l10n::trf!("{} 秒内没完成配对", "Pairing not completed within {} seconds", timeout.as_secs())
        ),
        PairOutcome::Pending => bail!(
            "{}",
            ictl_l10n::tr!(
                "等待手机确认配对：解锁手机，点「信任」并输入锁屏密码，然后再运行一次；或运行 iphone-control pair --wait 一直等到配对完成",
                "Waiting for pairing confirmation: unlock the phone, tap “Trust” and enter the passcode, then run this again; or run iphone-control pair --wait to wait until it is done"
            )
        ),
    }
    Ok(())
}

/// The phone's part of the guide: connect, pair, Developer Mode, Apple ID, sign and install WDA, wait for WDA.
/// Needs the daemon running ([`crate::guide`] starts it first)
pub(crate) async fn device_setup(cli: &Cli) -> anyhow::Result<String> {
    use ictl_device::Device;
    let socket = &cli.socket;

    println!("{}", ictl_l10n::tr!("[1/6] 等待手机连接", "[1/6] Waiting for the phone"));
    let found = wait_until(Duration::from_secs(600), Duration::from_secs(5), || async {
        ictl_device::list_devices().await.map(|d| !d.is_empty()).unwrap_or(false)
    })
    .await;
    if !found {
        bail!(
            "{}",
            ictl_l10n::tr!(
                "10 分钟内没检测到手机：用数据线接好并解锁手机",
                "No phone detected within 10 minutes: plug it in with a data cable and unlock it"
            )
        );
    }
    // 和守护进程控制同一台：第 5 步的签名安装是守护进程对它正在控制的那台做的
    let target = target_device(socket, &cli.data_dir, None).await?;
    let udid = Some(target.udid.clone());
    let device = Device::find(udid.as_deref()).await?;
    println!("{}", ictl_l10n::trf!("  手机 {}", "  Phone {}", ictl_daemon::core::device_label(&target)));

    println!("{}", ictl_l10n::tr!("[2/6] 配对", "[2/6] Pairing"));
    let mut pair_step = |kind| setup_step(socket, &cli.data_dir, &device.udid, kind);
    // a status that can't be read ends the guide: waiting for “Trust” wouldn't help (a task is active, say)
    if is_paired_with(&mut pair_step).await? {
        println!("{}", ictl_l10n::tr!("  已配对", "  Already paired"));
    } else {
        println!("{}", trust_prompt());
        let deadline = tokio::time::Instant::now() + DEFAULT_PAIR_TIMEOUT;
        let outcome = wait_for_pair_with(deadline, PAIR_POLL_EVERY, false, pair_step, |n| {
            if let PairNote::Error(e) = n {
                eprintln!("  {e}");
            }
        })
        .await?;
        if outcome == PairOutcome::Pending {
            bail!("{}", ictl_l10n::tr!("5 分钟内没完成配对", "Pairing not completed within 5 minutes"));
        }
        println!("{}", ictl_l10n::tr!("  配对成功", "  Paired"));
    }

    println!("{}", ictl_l10n::tr!("[3/6] 开发者模式", "[3/6] Developer Mode"));
    let dev_mode_on = || async {
        setup_step(socket, &cli.data_dir, &device.udid, SetupStepKind::DevModeStatus).await.is_ok_and(|s| s == "on")
    };
    if dev_mode_on().await {
        println!("{}", ictl_l10n::tr!("  已打开", "  Already on"));
    } else {
        let _ = setup_step(socket, &cli.data_dir, &device.udid, SetupStepKind::DevModeReveal).await;
        println!(
            "{}",
            ictl_l10n::tr!(
                "  请在手机上:设置 → 隐私与安全性 → 开发者模式 → 打开 → 重新启动;",
                "  On the phone: Settings → Privacy & Security → Developer Mode → on → Restart;"
            )
        );
        println!(
            "{}",
            ictl_l10n::tr!(
                "  重启后解锁,在弹窗里点「打开」并输入密码。手机重启期间连接会断开,会自动恢复。",
                "  after the restart, unlock it, tap “Turn On” in the prompt and enter the passcode. The connection drops while the phone restarts and recovers by itself."
            )
        );
        // the phone restarts meanwhile: the daemon holds it again once it is back
        let ok = wait_until(Duration::from_secs(900), Duration::from_secs(10), dev_mode_on).await;
        if !ok {
            bail!(
                "{}",
                ictl_l10n::tr!("15 分钟内没检测到开发者模式打开", "Developer Mode not turned on within 15 minutes")
            );
        }
        println!("{}", ictl_l10n::tr!("  已打开", "  Turned on"));
    }

    // iOS 27 起默认原生控制：不用 WDA，也就不用 Apple ID 和签名（ICTL_IOS_BACKEND=wda 时照旧）
    let backend =
        ictl_daemon::config::IosBackend::parse(std::env::var(ictl_protocol::env::IOS_BACKEND).ok().as_deref());
    if backend.drives_natively(Some(&target)) {
        native_setup(socket, &device.udid).await?;
        return Ok(device.udid);
    }

    println!("{}", ictl_l10n::tr!("[4/6] 登录 Apple ID", "[4/6] Apple ID sign-in"));
    match account_dir(&cli.data_dir).selected_email().await {
        Ok(e) => println!("{}", ictl_l10n::trf!("  已登录 {e}", "  Signed in as {e}")),
        Err(_) => login(&cli.data_dir, None).await?,
    }

    println!(
        "{}",
        ictl_l10n::tr!(
            "[5/6] 注册设备、签名 WDA 并安装到手机（手机要保持解锁）",
            "[5/6] Registering the device, signing WDA and installing it on the phone (keep the phone unlocked)"
        )
    );
    // 前几步直接问 usbmuxd，重签却由守护进程做：它每 10 秒巡检一次才认到手机。手机刚重启完、usbmuxd 刚重启时
    // 这里会先看到手机，马上请求重签就报「手机未连接」，所以先等守护进程认到同一台
    let seen = wait_until(Duration::from_secs(60), Duration::from_secs(2), || async {
        snapshot(socket)
            .await
            .is_ok_and(|s| s.state != ictl_daemon::machine::DeviceState::Absent && snapshot_device_is(&s, &device.udid))
    })
    .await;
    if !seen {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "守护进程 1 分钟内没认到手机 {}，运行 iphone-control doctor 看看卡在哪",
                "The daemon didn't pick up the phone {} within a minute; run iphone-control doctor to see where it is stuck",
                device.udid
            )
        );
    }
    // already on the phone, signed by this Apple ID, and not about to expire: running the guide again doesn't re-sign
    // (the daemon re-signs by itself before it expires)
    resign_if_needed(socket, &device.udid).await?;

    println!("{}", ictl_l10n::tr!("[6/6] 等待 WDA 启动", "[6/6] Waiting for WDA to start"));
    let ready_now = snapshot(socket).await.is_ok_and(|s| snapshot_ready_for(&s, &device.udid));
    if !ready_now {
        println!(
            "{}",
            ictl_l10n::tr!(
                "  首次安装:在手机 设置 → 通用 → VPN 与设备管理 里找到你的 Apple ID,点「信任」(需要联网)。",
                "  First install: on the phone, open Settings → General → VPN & Device Management, find your Apple ID and tap “Trust” (needs internet)."
            )
        );
        println!(
            "{}",
            ictl_l10n::tr!(
                "  如果弹出「为 XCTest 输入 iPhone 密码」,输入锁屏密码。",
                "  If “Enter iPhone passcode for XCTest” appears, enter the passcode."
            )
        );
    }
    let ready = wait_device_ready(socket, &device.udid, Duration::from_secs(600), Duration::from_secs(10)).await;
    println!(
        "  {}",
        if ready {
            ictl_l10n::tr!("WDA 就绪", "WDA ready")
        } else {
            ictl_l10n::tr!(
                "10 分钟内 WDA 没就绪,运行 iphone-control doctor 看看卡在哪",
                "WDA wasn't ready within 10 minutes; run iphone-control doctor to see where it is stuck"
            )
        }
    );
    Ok(device.udid)
}

/// Returns whether snapshot `s` belongs to `udid` (matched case-insensitively, or with no device UDID populated yet).
fn snapshot_device_is(s: &ictl_protocol::DaemonSnapshot, udid: &str) -> bool {
    s.device.as_ref().is_none_or(|d| d.udid.eq_ignore_ascii_case(udid))
}

/// Returns whether snapshot `s` reports `Ready` for `udid`.
fn snapshot_ready_for(s: &ictl_protocol::DaemonSnapshot, udid: &str) -> bool {
    s.state == ictl_daemon::machine::DeviceState::Ready && snapshot_device_is(s, udid)
}

/// Polls the daemon snapshot until `udid` reaches `DeviceState::Ready` or `timeout` elapses.
async fn wait_device_ready(socket: &Path, udid: &str, timeout: Duration, every: Duration) -> bool {
    wait_until(timeout, every, || async { snapshot(socket).await.is_ok_and(|s| snapshot_ready_for(&s, udid)) }).await
}

/// A step of the phone's setup, done by the instance that holds the phone (docs/dev/multi-instance-plan.md 4.5): the
/// daemon this command talks to. When no instance holds it (the daemon hasn't taken it yet, or doesn't run), here,
/// under a short lease of this command's own, let go of before anything else is asked of the daemon. Answers as
/// [`SetupStepKind`] says
async fn setup_step(socket: &Path, data_dir: &Path, udid: &str, step: SetupStepKind) -> anyhow::Result<String> {
    use ictl_daemon::lease::{Claim, Holder};
    let refused = match ask(socket, Request::SetupStep { udid: udid.to_owned(), step }).await {
        Ok(Response::Text { text, .. }) => return Ok(text),
        Ok(Response::Error { message, .. }) => message,
        Ok(Response::Image { .. }) => {
            bail!("{}", ictl_l10n::tr!("守护进程返回了意外的响应", "The daemon sent an unexpected response"))
        }
        Err(e) => e.to_string(),
    };
    let _lease = match ictl_daemon::lease::try_claim(&devices_dir(data_dir), udid, Holder::probe("setup"))? {
        Claim::Got(l) => l,
        // an instance holds it, and refused: its answer stands
        Claim::Held(_) => bail!("{refused}"),
    };
    let device = ictl_device::Device::find(Some(udid)).await?;
    Ok(match step {
        SetupStepKind::PairStatus => if device.paired().await? { "paired" } else { "unpaired" }.into(),
        SetupStepKind::Pair => match device.pair("iphone-control").await {
            Ok(()) => "paired".into(),
            Err(ictl_device::DeviceError::PairingPending | ictl_device::DeviceError::PasswordProtected) => {
                "pending".into()
            }
            Err(e) => return Err(e.into()),
        },
        SetupStepKind::DevModeReveal => {
            device.reveal_developer_mode().await?;
            "revealed".into()
        }
        SetupStepKind::DevModeStatus => if device.developer_mode_enabled().await? { "on" } else { "off" }.into(),
    })
}

/// The last steps of [`device_setup`] for a phone driven natively: no Apple ID, no signing, the daemon only mounts
/// the developer disk image and connects to the accessibility service
async fn native_setup(socket: &Path, udid: &str) -> anyhow::Result<()> {
    println!(
        "{}",
        ictl_l10n::tr!(
            "[4/6] 登录 Apple ID：跳过（iOS 27 起原生控制，不用 WDA，不用签名）\n[5/6] 签名安装 WDA：跳过（要改回 WDA，在 ~/.config/iphone-control/env 里设 ICTL_IOS_BACKEND=wda）",
            "[4/6] Apple ID sign-in: skipped (native control from iOS 27, no WDA, no signing)\n[5/6] Signing and installing WDA: skipped (to go back to WDA, set ICTL_IOS_BACKEND=wda in ~/.config/iphone-control/env)"
        )
    );
    println!(
        "{}",
        ictl_l10n::tr!(
            "[6/6] 等待手机准备好（挂载开发者镜像、连接无障碍服务；手机要保持解锁）",
            "[6/6] Waiting for the phone to get ready (mounting the developer disk image, connecting to the accessibility service; keep the phone unlocked)"
        )
    );
    let ready = wait_device_ready(socket, udid, Duration::from_secs(300), Duration::from_secs(3)).await;
    println!(
        "  {}",
        if ready {
            ictl_l10n::tr!("就绪（原生控制）", "Ready (native control)")
        } else {
            ictl_l10n::tr!(
                "5 分钟内没准备好，运行 iphone-control doctor 看看卡在哪",
                "Not ready within 5 minutes; run iphone-control doctor to see where it is stuck"
            )
        }
    );
    Ok(())
}

/// Re-signs WDA for `udid` unless the daemon already reports a profile for that exact device with more than 2 days left.
async fn resign_if_needed(socket: &Path, udid: &str) -> anyhow::Result<()> {
    let left =
        snapshot(socket).await.ok().filter(|s| snapshot_device_is(s, udid)).and_then(|s| match s.device_profile {
            ictl_daemon::core::DeviceProfile::Expires(_) => s.device_profile.left(&s.persisted),
            _ => None,
        });
    match left.filter(|l| *l > Duration::from_secs(2 * 86400)) {
        Some(l) => {
            println!(
                "{}",
                ictl_l10n::trf!(
                    "  已签名安装，描述文件还剩 {} 天，到期前会自动重签",
                    "  Already signed and installed, the profile has {} days left and is re-signed automatically before it expires",
                    l.as_secs() / 86400
                )
            );
            Ok(())
        }
        None => print_text_expecting(socket, Request::Resign { force: true }, Some(udid)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn snapshot_with(state: ictl_daemon::machine::DeviceState, udid: Option<&str>) -> ictl_protocol::DaemonSnapshot {
        let mut s: ictl_protocol::DaemonSnapshot =
            serde_json::from_value(serde_json::json!({ "state": state })).unwrap();
        s.device = udid.map(|u| ictl_device::DeviceInfo { udid: u.to_owned(), ..Default::default() });
        s
    }

    #[test]
    fn snapshot_ready_for_matches_target_udid_case_insensitively() {
        use ictl_daemon::machine::DeviceState;
        let target = "00008130-00000000000000AA";
        assert!(snapshot_device_is(&snapshot_with(DeviceState::Absent, Some(target)), target));
        assert!(snapshot_device_is(&snapshot_with(DeviceState::Absent, Some("00008130-00000000000000aa")), target));
        assert!(snapshot_device_is(&snapshot_with(DeviceState::Absent, None), target));
        assert!(!snapshot_device_is(&snapshot_with(DeviceState::Absent, Some("00008130-00000000000000BB")), target));
        assert!(snapshot_ready_for(&snapshot_with(DeviceState::Ready, Some(target)), target));
        assert!(snapshot_ready_for(&snapshot_with(DeviceState::Ready, Some("00008130-00000000000000aa")), target));
        assert!(snapshot_ready_for(&snapshot_with(DeviceState::Ready, None), target));
        assert!(!snapshot_ready_for(&snapshot_with(DeviceState::Ready, Some("00008130-00000000000000BB")), target));
        assert!(!snapshot_ready_for(&snapshot_with(DeviceState::Absent, Some(target)), target));
    }

    #[tokio::test]
    async fn attempt_pair_checks_status_before_requesting_pair() {
        let mut calls = Vec::new();
        let mut step = |kind: SetupStepKind| {
            calls.push(kind);
            let res = match kind {
                SetupStepKind::PairStatus => Ok("paired".to_owned()),
                SetupStepKind::Pair => panic!("must not call Pair when already paired"),
                _ => unreachable!(),
            };
            std::future::ready(res)
        };
        assert_eq!(attempt_pair_with(&mut step).await.unwrap(), PairOutcome::AlreadyPaired);
        assert_eq!(calls, vec![SetupStepKind::PairStatus]);

        let mut calls = Vec::new();
        let mut step = |kind: SetupStepKind| {
            calls.push(kind);
            let res = match kind {
                SetupStepKind::PairStatus => Ok("unpaired".to_owned()),
                SetupStepKind::Pair => Ok("pending".to_owned()),
                _ => unreachable!(),
            };
            std::future::ready(res)
        };
        assert_eq!(attempt_pair_with(&mut step).await.unwrap(), PairOutcome::Pending);
        assert_eq!(calls, vec![SetupStepKind::PairStatus, SetupStepKind::Pair]);

        let mut step = |kind: SetupStepKind| {
            let res = match kind {
                SetupStepKind::PairStatus => Ok("unpaired".to_owned()),
                SetupStepKind::Pair => Ok("weird".to_owned()),
                _ => unreachable!(),
            };
            std::future::ready(res)
        };
        assert!(attempt_pair_with(&mut step).await.is_err());

        let mut step = |kind: SetupStepKind| {
            let res = match kind {
                SetupStepKind::PairStatus => Ok("unexpected-status".to_owned()),
                SetupStepKind::Pair => panic!("must not call Pair on unexpected PairStatus"),
                _ => unreachable!(),
            };
            std::future::ready(res)
        };
        assert!(attempt_pair_with(&mut step).await.is_err());
    }

    /// Runs [`wait_for_pair_with`] for up to `timeout` on scripted answers; returns its outcome and what it noted.
    async fn wait_scripted(
        timeout: Duration,
        fail_fast: bool,
        mut answer: impl FnMut(SetupStepKind) -> anyhow::Result<&'static str>,
    ) -> (anyhow::Result<PairOutcome>, Vec<String>) {
        let mut notes = Vec::new();
        let outcome = wait_for_pair_with(
            tokio::time::Instant::now() + timeout,
            Duration::from_millis(1),
            fail_fast,
            |kind| std::future::ready(answer(kind).map(str::to_owned)),
            |n| {
                notes.push(match n {
                    PairNote::Confirm => "confirm".to_owned(),
                    PairNote::Error(e) => e.to_string(),
                })
            },
        )
        .await;
        (outcome, notes)
    }

    #[tokio::test]
    async fn wait_for_pair_stops_on_errors_retrying_cannot_fix() {
        use ictl_device::DeviceError::{PairingDenied, UsbRequired};
        use ictl_l10n::{Lang, with_lang};
        // the errors as this version says them in both languages, and as older daemons do
        let messages = [
            with_lang(Lang::Zh, || PairingDenied.to_string()),
            with_lang(Lang::En, || PairingDenied.to_string()),
            with_lang(Lang::Zh, || UsbRequired.to_string()),
            with_lang(Lang::En, || UsbRequired.to_string()),
            "用户在手机上拒绝了配对".to_owned(),
            "Pairing was declined on the phone".to_owned(),
        ];
        for msg in messages {
            let mut calls = Vec::new();
            let (outcome, notes) = wait_scripted(Duration::from_secs(5), true, |kind| {
                calls.push(kind);
                match kind {
                    SetupStepKind::PairStatus => Ok("unpaired"),
                    _ => Err(anyhow::anyhow!("{msg}")),
                }
            })
            .await;
            assert_eq!(outcome.unwrap_err().to_string(), msg);
            assert_eq!(calls, [SetupStepKind::PairStatus, SetupStepKind::Pair], "{msg}");
            assert!(notes.is_empty(), "{notes:?}");
        }
    }

    #[tokio::test]
    async fn wait_for_pair_retries_a_temporary_error_of_the_first_attempt() {
        let mut checks = 0;
        let mut pairs = 0;
        let (outcome, notes) = wait_scripted(Duration::from_secs(5), true, |kind| match kind {
            SetupStepKind::PairStatus => {
                checks += 1;
                if checks <= 2 { Err(anyhow::anyhow!("Phone not connected")) } else { Ok("unpaired") }
            }
            _ => {
                pairs += 1;
                Ok(if pairs <= 2 { "pending" } else { "paired" })
            }
        })
        .await;
        assert_eq!(outcome.unwrap(), PairOutcome::Paired);
        assert_eq!(notes, ["Phone not connected", "confirm"], "each said once");
    }

    #[tokio::test]
    async fn wait_for_pair_outlasts_denials_in_the_guide_until_trusted_elsewhere() {
        let mut checks = 0;
        let mut pairs = 0;
        let (outcome, notes) = wait_scripted(Duration::from_secs(5), false, |kind| match kind {
            SetupStepKind::PairStatus => {
                checks += 1;
                Ok(if checks >= 3 { "paired" } else { "unpaired" })
            }
            _ => {
                pairs += 1;
                Err(anyhow::anyhow!("UserDeniedPairing"))
            }
        })
        .await;
        assert_eq!(outcome.unwrap(), PairOutcome::AlreadyPaired);
        assert_eq!(pairs, 2, "external trust should avoid a third Pair call");
        assert_eq!(notes, ["UserDeniedPairing"], "consecutive identical errors should be suppressed");
    }

    #[tokio::test]
    async fn wait_for_pair_ends_at_the_deadline() {
        let (outcome, notes) = wait_scripted(Duration::from_millis(20), true, |kind| match kind {
            SetupStepKind::PairStatus => Ok("unpaired"),
            _ => Ok("pending"),
        })
        .await;
        assert_eq!(outcome.unwrap(), PairOutcome::Pending);
        assert_eq!(notes, ["confirm"]);

        // an attempt that hangs is cut short too
        let started = tokio::time::Instant::now();
        let outcome = wait_for_pair_with(
            started + Duration::from_millis(20),
            PAIR_POLL_EVERY,
            true,
            |_| std::future::pending::<anyhow::Result<String>>(),
            |_| {},
        )
        .await;
        assert_eq!(outcome.unwrap(), PairOutcome::Pending);
        assert!(started.elapsed() >= Duration::from_millis(20));
    }
    /// `resign_if_needed` ignores a profile belonging to another device, sends `expect_udid` on forced resign, skips
    /// resigning when the same device has a long-lived profile, and propagates daemon errors.
    #[tokio::test]
    async fn a_forced_resign_carries_the_expected_udid_and_propagates_daemon_errors() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let sock = dir.path().join("ctl.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();
        let target = "00008130-00000000000000AA";
        let other = "00008130-00000000000000BB";
        let far_future =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 6 * 86400;
        let snap_for = |u: &str| {
            serde_json::json!({
                "version": "0.6.4",
                "state": {"state": "ready"},
                "device": {"udid": u, "name": "iPhone", "product_type": "iPhone16,2", "product_version": "27.3"},
                "persisted": {"profile_expires_at": far_future},
                "device_profile": {"expires": far_future},
                "auto_unlock": false, "unlock_disabled": false, "notify_configured": false, "log_tail": []
            })
            .to_string()
        };
        let snap_other = snap_for(other);
        let snap_target = snap_for(target);

        let server = tokio::spawn(async move {
            // Case 1: snapshot is for `other` (with 6 days left) -> must NOT skip resign; sends Resign with EXPECT_UDID=target.
            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = tokio::io::BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], "snapshot");
            let reply = serde_json::to_string(&Response::text(snap_other)).unwrap() + "\n";
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();

            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = tokio::io::BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], "resign");
            assert_eq!(req[ictl_protocol::EXPECT_UDID], target);
            let reply =
                serde_json::to_string(&Response::error("the daemon controls another phone now")).unwrap() + "\n";
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();

            // Case 2: snapshot is for `target` with 6 days left -> skips resign (no second request arrives).
            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = tokio::io::BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], "snapshot");
            let reply = serde_json::to_string(&Response::text(snap_target)).unwrap() + "\n";
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();
        });

        let err = resign_if_needed(&sock, target).await.unwrap_err();
        assert!(err.to_string().contains("another phone"), "{err}");
        resign_if_needed(&sock, target).await.unwrap();
        server.await.unwrap();
    }

    /// `pair --wait --timeout` bounds the initial device lookup too: a daemon that accepts connections but
    /// never answers the snapshot hits the requested pairing timeout, not the per-request 180 s
    #[tokio::test]
    async fn pair_wait_binds_the_lookup_to_the_deadline_when_the_daemon_stays_silent() {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let sock = dir.path().join("ctl.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            // silent: the connection stays open with no reply
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(conn);
        });
        let cli = Cli::parse_from(["iphone-control", "--socket", sock.to_str().unwrap(), "pair"]);
        let started = std::time::Instant::now();
        let err = pair_cmd(&cli, None, true, Some(1)).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("1 秒内没完成配对") || msg.contains("Pairing not completed within 1 seconds"), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(10), "the lookup must not wait out the per-request 180 s");
        server.abort();
    }
}
