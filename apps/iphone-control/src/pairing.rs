use crate::client;
use anyhow::{Context, bail};
use ictl_daemon::{
    config::Config,
    protocol::{RemoteAccess, Request, Response},
};
use std::{path::Path, time::Duration};

#[derive(clap::Subcommand)]
pub(super) enum Action {
    #[command(about = ictl_l10n::tr!("临时广播本机并显示配对码", "Advertise this host temporarily and display a pairing code"))]
    Pair {
        #[arg(long, default_value = "iphone-control")]
        name: String,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=600))]
        wait: u64,
    },
    #[command(about = ictl_l10n::tr!("列出配对记录及发现状态", "List paired phones and discovery status"))]
    List,
    #[command(about = ictl_l10n::tr!("启用已配对设备", "Enable a paired phone"))]
    On {
        udid: String,
        #[arg(long, help = ictl_l10n::tr!("优先于原有 Wi-Fi，USB 仍然优先", "Prefer RemotePairing over lockdown Wi-Fi, keeping USB first"))]
        prefer: bool,
    },
    #[command(about = ictl_l10n::tr!("关闭自动连接并保留记录", "Disable reconnection and keep credentials"))]
    Off { udid: String },
    #[command(about = ictl_l10n::tr!("删除此设备的本机配对记录", "Remove the local pairing record for this phone"))]
    Unpair { udid: String },
}

pub(super) async fn run(socket: &Path, dir: &Path, action: Action) -> anyhow::Result<()> {
    let (udid, access) = match action {
        Action::List => return client::print_text(socket, Request::RemoteList).await,
        Action::Off { udid } => (udid, RemoteAccess::Disable),
        Action::On { udid, prefer } => (udid, if prefer { RemoteAccess::Prefer } else { RemoteAccess::Enable }),
        Action::Unpair { udid } => (udid, RemoteAccess::Forget),
        Action::Pair { name, wait } => return pair(socket, dir, &name, wait).await.map(drop),
    };
    client::print_text(socket, Request::Remote { udid, access }).await
}

pub(super) async fn pair(socket: &Path, dir: &Path, name: &str, wait: u64) -> anyhow::Result<String> {
    let cfg = Config::from_env(dir);
    if cfg.ios_backend == ictl_daemon::config::IosBackend::Wda {
        bail!("{}", ictl_l10n::tr!("请先取消强制 WDA 模式", "Disable forced WDA mode first"));
    }
    if let Response::Error { message, .. } = client::ask(socket, Request::RemoteList).await? {
        bail!("{message}")
    }
    let store = ictl_device::remote::Store::new(&cfg.root);
    eprintln!(
        "{}",
        ictl_l10n::trf!(
            "iOS 27+，请保持同一局域网。在手机打开「设置 → 隐私与安全 → 开发者模式 → 其他设备」，选择「{name}」并在手机上确认。等待 {wait} 秒。",
            "On the same LAN, open Settings → Privacy & Security → Developer Mode → Other Devices on iOS 27+, choose {name} and confirm on the phone. Waiting {wait}s."
        )
    );
    let pair = store.pair(name, Duration::from_secs(wait), |pin| {
        eprintln!("{}", ictl_l10n::trf!("在手机上输入配对码 {pin}", "Enter {pin} on the phone"));
    });
    let id = tokio::select! {
        result=pair=>result?,
        result=tokio::signal::ctrl_c()=>{result?;bail!("{}",ictl_l10n::tr!("已取消配对", "Pairing cancelled"))}
    };
    client::print_text(socket, Request::Remote { udid: id.clone(), access: RemoteAccess::Enable }).await.with_context(
        || {
            ictl_l10n::trf!(
                "配对已保存。解决问题后运行 iphone-control remote on {id}",
                "Pairing saved. After fixing the error run iphone-control remote on {id}"
            )
        },
    )?;
    Ok(id)
}
