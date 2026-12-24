//! `iphone-control service …` subcommand handlers (daemon and viewer background services).

use std::path::Path;
use std::time::Duration;

use ictl_daemon::config::env as env_nonempty;

use crate::client::snapshot;
use crate::{ServiceAction, ViewerServiceAction, agent, service, viewer};

/// Upper bound to wait for a stopping service daemon (notably macOS `launchctl bootout`, which returns before the
/// daemon finishes `shutdown()` and removes its socket) before checking whether background WDA should be ended.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_WAIT_POLL: Duration = Duration::from_millis(100);

/// Decides whether `end_recorded` should run after `service stop` / `uninstall`:
/// - When the daemon socket is already closed, returns `true` immediately.
/// - When the service was NOT running prior to `stop`/`uninstall`, a still-listening socket belongs to a manually
///   started daemon: returns `false` immediately without waiting so its WDA is left undisturbed.
/// - When the service WAS running, polls up to `timeout` (every `poll`) for the stopping daemon to close its socket;
///   returns `true` as soon as it closes, or `false` if a daemon still listens past the deadline.
async fn should_end_background_wda<F, Fut>(
    was_running: bool,
    timeout: Duration,
    poll: Duration,
    mut is_listening: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if !is_listening().await {
        return true;
    }
    if !was_running {
        return false;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(poll).await;
        if !is_listening().await {
            return true;
        }
    }
    !is_listening().await
}

/// After `service stop` / `uninstall`: the WDA launched in the background doesn't end with the
/// daemon, so restarts and updates don't interrupt it; stopping the service on purpose ends it too. Not while a
/// daemon still answers (one run by hand): it keeps using its WDA
async fn end_background_wda(socket: &Path, data_dir: &Path, was_running: bool) {
    use ictl_daemon::detached::StoppedWda;
    if !should_end_background_wda(was_running, STOP_WAIT_TIMEOUT, STOP_WAIT_POLL, || async {
        ictl_daemon::protocol::ipc::Stream::connect(socket).await.is_ok()
    })
    .await
    {
        return;
    }
    let cfg = ictl_daemon::Config::from_env(data_dir);
    for (udid, s) in ictl_daemon::detached::end_recorded(&cfg).await {
        match s {
            StoppedWda::Ended(pid) => println!(
                "{}",
                ictl_l10n::trf!(
                    "已结束 {udid} 上后台启动的 WDA（进程 {pid}）",
                    "Stopped the WDA launched in the background on {udid} (pid {pid})"
                )
            ),
            StoppedWda::NotRunning(_) => {}
            StoppedWda::Failed(pid, e) => println!(
                "{}",
                ictl_l10n::trf!(
                    "没能结束 {udid} 上后台启动的 WDA（进程 {pid}）：{e}。守护进程下次准备这台手机时会再处理",
                    "Couldn't stop the WDA launched in the background on {udid} (pid {pid}): {e}. The daemon deals with it the next time it prepares this phone"
                )
            ),
        }
    }
}

pub(crate) async fn service_cmd(socket: &Path, data_dir: &Path, action: ServiceAction) -> anyhow::Result<()> {
    let none = || {
        anyhow::anyhow!(
            "{}",
            ictl_l10n::tr!(
                "没有装后台服务：iphone-control service install",
                "No service is set up: iphone-control service install"
            )
        )
    };
    match action {
        ServiceAction::Install => {
            let s = service::install()?;
            println!("{}", ictl_l10n::trf!("已安装并启动：{}", "Installed and started: {}", s.describe()));
        }
        ServiceAction::Uninstall => {
            let was_running = service::find().as_ref().is_some_and(service::running);
            service::uninstall()?;
            end_background_wda(socket, data_dir, was_running).await;
        }
        ServiceAction::Start => service::start(&service::find().ok_or_else(none)?)?,
        ServiceAction::Stop => {
            let s = service::find().ok_or_else(none)?;
            let was_running = service::running(&s);
            service::stop(&s)?;
            end_background_wda(socket, data_dir, was_running).await;
        }
        ServiceAction::Restart => service::restart(&service::find().ok_or_else(none)?)?,
        ServiceAction::Viewer { action } => viewer_service_cmd(action)?,
        #[cfg(windows)]
        ServiceAction::Run { .. } => unreachable!("run before this"),
        ServiceAction::Status => {
            match service::find() {
                Some(s) => println!("{}", ictl_l10n::trf!("后台服务  {}", "Service   {}", s.describe())),
                None => println!(
                    "{}",
                    ictl_l10n::tr!(
                        "后台服务  没有装（iphone-control service install）",
                        "Service   not set up (iphone-control service install)"
                    )
                ),
            }
            match service::viewer_find() {
                Some(s) => println!(
                    "{}",
                    if service::running(&s) {
                        ictl_l10n::trf!("控制台    {}，在运行", "Viewer    {}, running", s.describe())
                    } else {
                        ictl_l10n::trf!("控制台    {}，没在运行", "Viewer    {}, not running", s.describe())
                    }
                ),
                None => println!(
                    "{}",
                    ictl_l10n::tr!(
                        "控制台    没装成服务（iphone-control service viewer install）",
                        "Viewer    no service (iphone-control service viewer install)"
                    )
                ),
            }
            // to check against the browser's warning when the page is opened from another machine
            if let Some(fp) = viewer::tls::made_fingerprint(data_dir) {
                println!(
                    "{}",
                    ictl_l10n::trf!(
                        "          本机生成的 HTTPS 证书 SHA-256 {fp}",
                        "          HTTPS certificate made here, SHA-256 {fp}"
                    )
                );
            }
            let up = snapshot(socket).await.is_ok();
            println!(
                "{}",
                if up {
                    ictl_l10n::tr!("守护进程  在运行", "Daemon    running")
                } else {
                    ictl_l10n::tr!("守护进程  没在运行", "Daemon    not running")
                }
            );
        }
    }
    Ok(())
}

fn viewer_service_cmd(action: ViewerServiceAction) -> anyhow::Result<()> {
    let none = || {
        anyhow::anyhow!(
            "{}",
            ictl_l10n::tr!(
                "没有装控制台服务：iphone-control service viewer install",
                "No viewer service is set up: iphone-control service viewer install"
            )
        )
    };
    match action {
        ViewerServiceAction::Install => {
            let s = service::viewer_install()?;
            let port = env_nonempty(ictl_daemon::protocol::env::VIEWER_PORT)
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(8200);
            println!("{}", ictl_l10n::trf!("已安装并启动：{}", "Installed and started: {}", s.describe()));
            println!("{}", ictl_l10n::trf!("控制台：http://127.0.0.1:{port}/", "Viewer: http://127.0.0.1:{port}/"));
            let lan = env_nonempty(ictl_daemon::protocol::env::VIEWER_LAN)
                .is_some_and(|v| !matches!(v.as_str(), "0" | "false" | "no" | "off"));
            println!(
                "{}",
                if lan {
                    ictl_l10n::tr!(
                        "已对局域网开放（IPHONE_CONTROL_VIEWER_LAN）。登录用的令牌：iphone-control viewer token。",
                        "Open to the local network (IPHONE_CONTROL_VIEWER_LAN). The login token: iphone-control viewer token."
                    )
                } else {
                    ictl_l10n::tr!(
                        "只在本机。要对局域网开放：设置文件里设 IPHONE_CONTROL_VIEWER_LAN=1，再 iphone-control service viewer restart。",
                        "Local only. To open it to the local network: IPHONE_CONTROL_VIEWER_LAN=1 in the settings file, then iphone-control service viewer restart."
                    )
                }
            );
            let found: Vec<&str> = agent::Backend::ALL.iter().filter(|b| b.find().is_some()).map(|b| b.id()).collect();
            if found.is_empty() {
                println!(
                    "{}",
                    if cfg!(windows) {
                        ictl_l10n::tr!(
                            "PATH 里没有 claude 或 codex，控制台用不了 AI 任务；把它们所在的目录加进你的用户 PATH，再 iphone-control service viewer restart。",
                            "Neither claude nor codex is on the PATH, so the viewer can't run AI tasks; add their folder to your user's PATH, then iphone-control service viewer restart."
                        )
                    } else {
                        ictl_l10n::tr!(
                            "这个终端的 PATH 里没有 claude 或 codex，服务里的控制台也用不了 AI 任务；装好后在 PATH 里能找到它们的终端里再装一次。",
                            "Neither claude nor codex is on this shell's PATH, so the service's viewer can't run AI tasks either; install again from a shell where they are."
                        )
                    }
                );
            }
        }
        ViewerServiceAction::Uninstall => service::viewer_uninstall()?,
        ViewerServiceAction::Start => service::start(&service::viewer_find().ok_or_else(none)?)?,
        ViewerServiceAction::Stop => service::stop(&service::viewer_find().ok_or_else(none)?)?,
        ViewerServiceAction::Restart => service::restart(&service::viewer_find().ok_or_else(none)?)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn should_end_background_wda_waits_for_stopping_service_but_skips_manual_daemon() {
        // 1. Service was running (e.g. macOS launchctl bootout returned early) and socket closes on 3rd check -> true.
        let checks = Arc::new(AtomicUsize::new(0));
        let c = checks.clone();
        let end = should_end_background_wda(true, Duration::from_millis(500), Duration::from_millis(10), move || {
            let n = c.fetch_add(1, Ordering::SeqCst);
            async move { n < 2 }
        })
        .await;
        assert!(end, "stopping service whose socket closes within window must run end_recorded");
        assert_eq!(checks.load(Ordering::SeqCst), 3);

        // 2. Service was running, but socket stays open past timeout -> false (don't kill WDA of active daemon).
        let end =
            should_end_background_wda(true, Duration::from_millis(40), Duration::from_millis(10), || async { true })
                .await;
        assert!(!end, "still-listening daemon past deadline must skip end_recorded");

        // 3. Service was NOT running, socket is open (manual daemon) -> false immediately after a single probe.
        let checks = Arc::new(AtomicUsize::new(0));
        let c = checks.clone();
        let end = should_end_background_wda(false, Duration::from_secs(5), Duration::from_millis(10), move || {
            c.fetch_add(1, Ordering::SeqCst);
            async { true }
        })
        .await;
        assert!(!end, "manual daemon must keep its WDA");
        assert_eq!(checks.load(Ordering::SeqCst), 1, "must not sleep when service was not running");

        // 4. Socket already closed -> true immediately regardless of was_running.
        assert!(
            should_end_background_wda(false, Duration::from_secs(5), Duration::from_millis(10), || async { false })
                .await
        );
    }
}
