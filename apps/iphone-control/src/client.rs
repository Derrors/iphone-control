//! Talking to the daemon from this program: the CLI's commands, the setup guide, the viewer and the updater ask
//! through these, not through the CLI's entry point

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use ictl_daemon::config::env as env_nonempty;
use ictl_protocol::{self as protocol, DaemonSnapshot, Request, Response};

pub async fn ask(socket: &Path, req: Request) -> anyhow::Result<Response> {
    ask_expecting(socket, req, None).await
}

/// Like [`ask`], with [`protocol::EXPECT_UDID`]: the daemon refuses the request if it no longer controls that device (a `select` elsewhere may have switched)
pub async fn ask_expecting(socket: &Path, req: Request, expect_udid: Option<&str>) -> anyhow::Result<Response> {
    // 签名要等装完，不设时限；其余命令守护进程忙也最多等 3 分钟
    let timeout = match req {
        Request::Resign { .. } => None,
        _ => Some(req.client_timeout(Duration::from_secs(180))),
    };
    protocol::call_expecting(socket, &req, timeout, expect_udid).await.with_context(|| {
        ictl_l10n::trf!("连不上守护进程（{}）：先启动它（iphone-control service start；没装后台服务的，运行 iphone-control 按引导装，或在另一个终端运行 iphone-control daemon）；\
             守护进程以别的用户运行时，用 --socket 或 ICTL_SOCKET 指到它的控制接口", "Can't reach the daemon ({}): start it first (iphone-control service start; without a background service, run iphone-control and let the guide set one up, or run iphone-control daemon in another terminal); if the daemon runs as another user, point --socket or ICTL_SOCKET at its control socket",
            socket.display()
        )
    })
}

pub async fn print_text(socket: &Path, req: Request) -> anyhow::Result<()> {
    print_text_expecting(socket, req, None).await
}

/// Like [`print_text`], with [`protocol::EXPECT_UDID`]
pub async fn print_text_expecting(socket: &Path, req: Request, expect_udid: Option<&str>) -> anyhow::Result<()> {
    match ask_expecting(socket, req, expect_udid).await? {
        Response::Text { text, .. } => {
            println!("{text}");
            Ok(())
        }
        Response::Error { message, .. } => bail!("{message}"),
        Response::Image { caption, .. } => {
            println!("{caption}");
            Ok(())
        }
    }
}

pub async fn snapshot(socket: &Path) -> anyhow::Result<DaemonSnapshot> {
    let resp = ask(socket, Request::Daemon).await?;
    protocol::decode_snapshot(resp)?.map_err(anyhow::Error::msg)
}

/// 账号目录和 anisette 地址：与守护进程同一份配置（路径、环境变量的读法都在 Config 里）
pub fn account_dir(data_dir: &Path) -> ictl_sign::AccountDir {
    let cfg = ictl_daemon::Config::from_env(data_dir);
    cfg.account()
}

/// The device leases' directory, as the daemon of this command's instance and data directory sees it: the one a
/// daemon started with the same `--data-dir` locks
pub fn devices_dir(data_dir: &Path) -> std::path::PathBuf {
    ictl_daemon::Config::from_env(data_dir).devices_dir()
}

/// 命令要针对哪台设备：`IPHONE_UDID` > 守护进程正在控制的（或选定的）> USB 上唯一的一台。
/// 给了 `query`（UDID 或设备名）就在接着的设备里找
pub async fn target_device(
    socket: &Path,
    data_dir: &Path,
    query: Option<&str>,
) -> anyhow::Result<ictl_device::DeviceInfo> {
    let snap = snapshot(socket).await.ok();
    target_from_snapshot(snap.as_ref(), data_dir, query).await
}

pub(super) async fn target_from_snapshot(
    snap: Option<&DaemonSnapshot>,
    data_dir: &Path,
    query: Option<&str>,
) -> anyhow::Result<ictl_device::DeviceInfo> {
    let mut infos = snap.map(|s| s.devices.clone()).unwrap_or_default();
    if infos.is_empty() {
        let dir = devices_dir(data_dir);
        for d in ictl_device::list_devices().await.unwrap_or_default() {
            // a device another instance controls isn't read: its lease says what it is
            let i = match ictl_daemon::lease::holder(&dir, &d.udid) {
                Some(h) => ictl_device::DeviceInfo {
                    name: h.name,
                    product_type: h.model,
                    product_version: h.ios,
                    ..Default::default()
                },
                None => ictl_device::Device::from_usb(&d).info().await.unwrap_or_default(),
            };
            infos.push(ictl_device::DeviceInfo { udid: d.udid, ..i });
        }
    }
    let pick = |u: &str| {
        infos
            .iter()
            .find(|d| d.udid.eq_ignore_ascii_case(u))
            .cloned()
            .unwrap_or_else(|| ictl_device::DeviceInfo { udid: u.to_owned(), ..Default::default() })
    };
    if let Some(q) = query {
        let i = ictl_daemon::devices::resolve_device(&infos, q).map_err(anyhow::Error::msg)?;
        return Ok(infos[i].clone());
    }
    if let Some(u) = env_nonempty(protocol::env::UDID) {
        return Ok(pick(&u));
    }
    if let Some(s) = snap {
        if let Some(d) = &s.device {
            return Ok(d.clone());
        }
        if let Some(p) = &s.pinned {
            return Ok(pick(p));
        }
    }
    match &infos[..] {
        [one] => Ok(one.clone()),
        [] => bail!(
            "{}",
            ictl_l10n::tr!(
                "没接设备：用数据线接好并解锁",
                "No device connected: plug it in with a data cable and unlock it"
            )
        ),
        _ => bail!(
            "{}",
            ictl_l10n::trf!(
                "接着 {} 台设备，不知道是哪台：先用 iphone-control select 选一台，或加 --device 指定",
                "{} devices connected, not sure which one: choose one with iphone-control select, or pass --device",
                infos.len()
            )
        ),
    }
}
