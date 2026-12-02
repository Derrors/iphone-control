//! iphone-control：唯一的可执行程序。守护进程、MCP 服务和运维命令都在这里。
//!
//! 不带参数运行是首次运行引导（[`guide`]）：没设置好就一步步引导，设置好以后只显示状态。
//! 运维命令（status、doctor、resign、unlock-reset）经控制接口问守护进程；
//! setup、login、passcode 需要交互，直接在本进程里做。除静态补全外，命令启动时先读 ~/.config/iphone-control/env（[`envfile`]）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::bail;
use clap::{Parser, Subcommand};
use client::{account_dir, print_text, snapshot, target_device};
use ictl_daemon::config::env as env_nonempty;
use ictl_daemon::protocol::{self, Request};

mod agent;
mod client;
mod completions;
#[cfg(feature = "debug-cmds")]
mod debug;
mod envfile;
mod guide;
mod mcp_bridge;
mod netguard;
mod procgroup;
mod remote;
mod schedule;
mod service;
mod task;
mod update;
mod video;
mod viewer;

#[derive(Parser)]
#[command(name = "iphone-control", version, about = ictl_l10n::tr!("在 Linux 或 macOS 上控制 iPhone，并提供 MCP 工具", "Control an iPhone from Linux or macOS, with MCP tools"))]
struct Cli {
    #[arg(help = ictl_l10n::tr!("数据根目录（账号、描述文件、日志等）。默认：root 是 /var/lib/iphone-control，普通用户是 ~/.local/share/iphone-control", "Data directory (account, provisioning profiles, logs, ...). Default: /var/lib/iphone-control for root, ~/.local/share/iphone-control for a regular user"))]
    #[arg(long, env = ictl_daemon::protocol::env::DATA_DIR, default_value_os_t = protocol::default_data_dir())]
    data_dir: PathBuf,
    #[arg(help = ictl_l10n::tr!("守护进程控制接口。默认：root 是 /run/iphone-control/ctl.sock，普通用户是 $XDG_RUNTIME_DIR/iphone-control/ctl.sock", "Daemon control socket. Default: /run/iphone-control/ctl.sock for root, $XDG_RUNTIME_DIR/iphone-control/ctl.sock for a regular user"))]
    #[arg(long, env = ictl_daemon::protocol::env::SOCKET, default_value_os_t = protocol::default_socket())]
    socket: PathBuf,
    /// 不给就是首次运行引导（设置好以后显示状态）
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = ictl_l10n::tr!("生成 Bash、Zsh 或 Fish 补全脚本到标准输出（不读取设置或连接设备）", "Generate Bash, Zsh or Fish completions on stdout (without loading settings or connecting to devices)"))]
    #[command(after_help = ictl_l10n::tr!("用法示例：iphone-control completions bash > iphone-control.bash\n通过 IPHONE_CONTROL_LANG=en 或 zh 选择补全说明的语言。升级后重新生成脚本。", "Example: iphone-control completions bash > iphone-control.bash\nSet IPHONE_CONTROL_LANG=en or zh to choose completion descriptions. Regenerate after upgrading."))]
    Completions {
        #[arg(value_enum, help = ictl_l10n::tr!("要生成补全脚本的 shell", "Shell to generate completions for"))]
        shell: completions::Shell,
    },
    #[command(about = ictl_l10n::tr!("检查主机软件版本，有新版时升级", "Check for a new host software release and install it if available"))]
    Update {
        #[arg(short, long, help = ictl_l10n::tr!("不询问，直接升级（脚本里或没有终端时用）", "Upgrade without asking (for scripts, or without a terminal)"))]
        yes: bool,
        #[command(subcommand)]
        action: Option<UpdateAction>,
    },
    #[command(about = ictl_l10n::tr!("常驻守护进程（安装时装成用户服务：macOS 是 launchd，Linux 是 systemd；也可以手动启动）", "The long-running daemon (installed as a user service: launchd on macOS, systemd on Linux; can also be started by hand)"))]
    Daemon,
    #[command(about = ictl_l10n::tr!("开发者镜像：唯一会联网的命令，只在你运行时联网", "The developer disk image: the only commands that use the network, and only when you run them"))]
    Ddi {
        #[command(subcommand)]
        action: DdiAction,
    },
    #[command(about = ictl_l10n::tr!("MCP stdio 服务（由 agent 拉起）。--url（或 IPHONE_CONTROL_URL）时转接另一台机器的控制台 /mcp：给只能填命令的 MCP 客户端用", "MCP stdio server (started by the agent). With --url (or IPHONE_CONTROL_URL), a bridge to another machine's viewer /mcp, for MCP clients that only start a command"))]
    Mcp {
        #[arg(long, value_name = "URL", env = ictl_daemon::protocol::env::URL, help = ictl_l10n::tr!("手机接在另一台机器上：那台机器的控制台地址。有任务口令（IPHONE_CONTROL_TASK_TOKEN）就只带它，否则用 IPHONE_CONTROL_VIEWER_TOKEN 登录；task run --url 启动的命令会自动设好", "The phone is on another machine: that machine's viewer. With a task's token (IPHONE_CONTROL_TASK_TOKEN) only that is sent, otherwise the login from IPHONE_CONTROL_VIEWER_TOKEN; a command under task run --url has it set already"))]
        url: Option<String>,
        #[arg(long, value_name = "PEM", env = ictl_daemon::protocol::env::CA, help = ictl_l10n::tr!("--url 是本机生成的自签证书时，信任这张证书", "With --url and a self-signed certificate: trust it"))]
        ca: Option<PathBuf>,
        /// The task's token, from this file instead of IPHONE_CONTROL_TASK_TOKEN: the control page starts its agent's
        /// MCP server this way, so the token isn't on a command line every user can read
        #[arg(long, value_name = "FILE", hide = true, conflicts_with = "url")]
        task_token_file: Option<PathBuf>,
    },
    #[command(about = ictl_l10n::tr!("打印把 MCP 注册到 Claude Code 的命令", "Print the command that registers the MCP server with Claude Code"))]
    McpConfig,
    #[command(about = ictl_l10n::tr!("守护进程和设备状态、最近的日志", "Daemon and device state, recent log"))]
    Status,
    #[command(about = ictl_l10n::tr!("逐层诊断，每项失败都给出修复办法", "Layer-by-layer health check with a fix for each failure"))]
    Doctor,
    #[command(about = ictl_l10n::tr!("设置引导：语言、代理、后台服务、配对、开发者模式、Apple ID、安装 WDA、自动解锁、通知、注册 MCP（可重复运行，做过的步骤跳过）", "Guided setup: language, proxy, background service, pairing, Developer Mode, Apple ID, WDA, auto-unlock, notifications, MCP registration (safe to re-run; done steps are skipped)"))]
    Setup {
        #[arg(help = ictl_l10n::tr!("重新设置：全部重走，或只改其中一项", "Set up again: all of it, or one part"))]
        #[arg(long)]
        reconfigure: bool,
    },
    #[command(about = ictl_l10n::tr!("后台服务（macOS 是 launchd，Linux 是 systemd 用户服务）：install / uninstall / start / stop / restart / status", "The background service (launchd on macOS, a systemd user service on Linux): install / uninstall / start / stop / restart / status"))]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    #[command(about = ictl_l10n::tr!("登录 Apple ID（密码和双重认证验证码只在这里输入）", "Sign in to the Apple ID (the password and two-factor code are only entered here)"))]
    Login {
        #[arg(help = ictl_l10n::tr!("Apple ID 邮箱；不给就交互输入", "Apple ID email; asked for interactively if not given"))]
        email: Option<String>,
    },
    #[command(about = ictl_l10n::tr!("立即签名并安装 WDA", "Sign and install WDA now"))]
    Sign,
    #[command(about = ictl_l10n::tr!("检查描述文件，快过期就重签；--force 立即重签", "Check the provisioning profile and re-sign if it expires soon; --force re-signs now"))]
    Resign {
        #[arg(long)]
        force: bool,
    },
    #[command(about = ictl_l10n::tr!("设置/删除锁屏密码（自动解锁，默认关闭）", "Set or remove the passcode (auto-unlock, off by default)"))]
    Passcode {
        #[command(subcommand)]
        action: PasscodeAction,
    },
    #[command(about = ictl_l10n::tr!("解除自动解锁的停用（输错或中途出错后停用）。只删停用标记，不核对密码：先确认保存的密码对，必要时 passcode set 重设", "Re-enable auto-unlock after it was disabled (by a wrong passcode or an error midway). Only removes the flag, doesn't check the passcode: make sure the saved one is right first, or set it again with passcode set"))]
    UnlockReset,
    #[command(about = ictl_l10n::tr!("列出 USB 上接着的设备，标出正在控制哪台", "List devices connected over USB and mark the one being controlled"))]
    Devices,
    #[command(about = ictl_l10n::tr!("改为控制另一台设备，重启后还记得；auto 改回自动选（正在控制的那台断开才换）", "Control another device, remembered across restarts; auto goes back to automatic (switches only when the controlled one disconnects)"))]
    Select {
        #[arg(help = ictl_l10n::tr!("UDID、设备名或 auto", "UDID, device name or auto"))]
        device: String,
    },
    #[command(about = ictl_l10n::tr!("显式把 WDA 桥接到 127.0.0.1 供外部工具使用（默认不监听任何端口）", "Explicitly expose WDA on 127.0.0.1 for other tools (by default no port is opened)"))]
    WdaBridge {
        #[arg(long, default_value_t = 8100)]
        port: u16,
    },
    #[command(about = ictl_l10n::tr!("浏览器里的控制台：实时画面上直接操作手机、看设备状态，把任务交给本机的 Claude Code 或 Codex 执行。默认只开在 127.0.0.1（--lan 也对局域网开放，走 HTTPS），要用令牌登录（iphone-control viewer token），操作都经守护进程（不开控制台时不监听任何端口）", "Control page in a browser: act on the live screen, see the device's state, and hand tasks to a local Claude Code or Codex. Serves 127.0.0.1 by default (--lan opens it to the local network too, over HTTPS), behind a login token (iphone-control viewer token); every action goes through the daemon (without the viewer no port is opened)"))]
    Viewer {
        #[arg(long, env = ictl_daemon::protocol::env::VIEWER_PORT, default_value_t = 8200)]
        port: u16,
        // from the settings file as 1/0, yes/no, on/off or true/false (a plain flag's parser only takes true/false)
        #[arg(long, env = ictl_daemon::protocol::env::VIEWER_LAN, value_parser = clap::builder::BoolishValueParser::new(), help = ictl_l10n::tr!("也对局域网开放（同一个端口，局域网里用 HTTPS，要令牌登录：iphone-control viewer token），只接受局域网地址来的连接", "Also open to the local network (same port, HTTPS there, login with the token: iphone-control viewer token); only connections from local-network addresses"))]
        lan: bool,
        #[arg(long = "lan-host", value_name = "HOST", env = ictl_daemon::protocol::env::VIEWER_LAN_HOSTS, value_delimiter = ',', help = ictl_l10n::tr!("--lan 时还认可的主机名（可写多次）；本机主机名、<主机名>.local 和各网卡 IP 已自动认可", "With --lan, another host name the page answers to (repeatable); this machine's name, <name>.local and its addresses are already accepted"))]
        lan_hosts: Vec<String>,
        #[arg(long, value_enum, env = ictl_daemon::protocol::env::VIEWER_TLS, default_value = "auto", help = ictl_l10n::tr!("HTTPS（同一个端口，本机仍可用 http://127.0.0.1）：auto 在 --lan 或给了证书时开启；on、off", "HTTPS (same port; http://127.0.0.1 still works on this machine): auto turns it on with --lan or a certificate; on, off"))]
        tls: viewer::tls::Mode,
        #[arg(long = "tls-cert", value_name = "PEM", env = ictl_daemon::protocol::env::VIEWER_TLS_CERT, requires = "tls_key", help = ictl_l10n::tr!("自己的证书（PEM，可带证书链），比如 mkcert 或 tailscale cert 生成的；不给就用本机生成的自签证书", "Your own certificate (PEM, chain allowed), such as one from mkcert or tailscale cert; without it a self-signed one made on this machine"))]
        tls_cert: Option<PathBuf>,
        #[arg(long = "tls-key", value_name = "PEM", env = ictl_daemon::protocol::env::VIEWER_TLS_KEY, requires = "tls_cert", help = ictl_l10n::tr!("--tls-cert 的私钥（PEM）", "The private key of --tls-cert (PEM)"))]
        tls_key: Option<PathBuf>,
        #[arg(long, env = ictl_daemon::protocol::env::VIEWER_MCP, value_name = "on|off", default_value = "on", action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new(), help = ictl_l10n::tr!("同一个端口上的 MCP（HTTP）：/mcp，本机和（--lan 时）局域网的客户端用 URL 接入；off 关掉", "MCP over HTTP on the same port: /mcp, for clients on this machine and (with --lan) the local network that connect by URL; off turns it off"))]
        mcp: bool,
        #[command(subcommand)]
        action: Option<ViewerAction>,
    },
    #[command(about = ictl_l10n::tr!("AI 任务：在任务里运行外部 agent（task run），查看、暂停、接管、停止、确认任务", "AI tasks: run an external agent in a task (task run); list, pause, take over, stop and confirm tasks"))]
    Task {
        #[arg(long, global = true, value_name = "URL", env = ictl_daemon::protocol::env::URL, help = ictl_l10n::tr!("手机接在另一台机器上：那台机器的控制台地址，比如 https://192.168.1.5:8200；登录令牌放在 IPHONE_CONTROL_VIEWER_TOKEN 里（task finish 用任务口令）", "The phone is on another machine: that machine's viewer, such as https://192.168.1.5:8200; the login token goes in IPHONE_CONTROL_VIEWER_TOKEN (task finish uses the task's token)"))]
        url: Option<String>,
        #[arg(long, global = true, value_name = "PEM", env = ictl_daemon::protocol::env::CA, help = ictl_l10n::tr!("--url 是本机生成的自签证书时，信任这张证书（那台机器上的 viewer-tls/cert.pem）", "With --url and a self-signed certificate made there: trust it (viewer-tls/cert.pem on that machine)"))]
        ca: Option<PathBuf>,
        #[command(subcommand)]
        action: task::TaskAction,
    },
    #[command(about = ictl_l10n::tr!("真机诊断（开发用，要用 `--features debug-cmds` 编译）。`wda`/`e2e`/`hid` 会和守护进程抢 XCTest、HID，先停掉守护进程", "Real-device diagnostics (for development, build with `--features debug-cmds`). `wda`/`e2e`/`hid` compete with the daemon for XCTest and HID, so stop the daemon first"))]
    #[cfg(feature = "debug-cmds")]
    #[command(hide = true)]
    Debug(debug::DebugArgs),
    #[command(about = ictl_l10n::tr!("按已配置的渠道发测试通知：每类事件各一条（标题带「[测试]」），或只发指定的一类", "Send test notifications over the configured channels: one per event type (title starts with “[test]”), or only the given one"))]
    NotifyTest {
        #[arg(help = ictl_l10n::tr!("resign / session / pin / pin-recovered / unlock / offline / online；不给就全发", "resign / session / pin / pin-recovered / unlock / offline / online; all if not given"))]
        event: Option<String>,
    },
}

#[derive(Subcommand)]
enum DdiAction {
    #[command(about = ictl_l10n::tr!("从 GitHub 下载镜像文件（一次即可）", "Download the image files from GitHub (needed once)"))]
    Fetch,
    #[command(about = ictl_l10n::tr!("把镜像挂到手机上：向苹果的 gs.apple.com 请求签名（手机重启后要再做）", "Mount the image on the phone: asks Apple's gs.apple.com for a signature (again after the phone restarts)"))]
    Mount,
}

#[derive(Subcommand)]
enum UpdateAction {
    /// Check the latest stable release for this build and installation
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Save the local update policy and configure its user job
    Policy { policy: update::Policy },
    /// Install a verified release without asking (managed user service only)
    Apply,
    /// Release an explicit installer version pin without enabling automatic updates
    Unpin,
    /// Recover an interrupted replacement
    Recover {
        #[arg(long, hide = true)]
        scheduled: bool,
    },
    #[command(hide = true)]
    Schedule,
    #[command(hide = true)]
    Run,
}

#[derive(Subcommand)]
enum ServiceAction {
    #[command(about = ictl_l10n::tr!("装成登录后自动启动的后台服务并启动（已有就直接启动）", "Set up the service that starts at login and start it (just start it if it exists)"))]
    Install,
    #[command(about = ictl_l10n::tr!("停止并移除本程序装的后台服务（数据保留），后台启动的 WDA 也一并结束", "Stop and remove the service this program set up (data is kept), and the WDA launched in the background with it"))]
    Uninstall,
    Start,
    #[command(about = ictl_l10n::tr!("停止后台服务；守护进程在后台启动的 WDA 也一并结束（restart 和升级不会）", "Stop the service, and the WDA the daemon launched in the background with it (restart and updates leave it running)"))]
    Stop,
    #[command(about = ictl_l10n::tr!("重启，改过 ~/.config/iphone-control/env 后用", "Restart, after editing ~/.config/iphone-control/env"))]
    Restart,
    Status,
    #[command(about = ictl_l10n::tr!("控制台（viewer）的后台服务：install / uninstall / start / stop / restart。设置在 ~/.config/iphone-control/env 的 IPHONE_CONTROL_VIEWER_*", "The viewer's own service: install / uninstall / start / stop / restart. Settings: IPHONE_CONTROL_VIEWER_* in ~/.config/iphone-control/env"))]
    Viewer {
        #[command(subcommand)]
        action: ViewerServiceAction,
    },
}

#[derive(Subcommand)]
enum ViewerAction {
    #[command(about = ictl_l10n::tr!("控制台的登录令牌。不带子命令：显示 owner 令牌、点开就能登录的链接和 HTTP MCP 的接入方式（--new 换一个新的）；add / list / show / remove 管理有名字的令牌，可以是只读的", "The viewer's login tokens. Alone: show the owner token, links that log in and how to connect to its HTTP MCP (--new replaces it); add / list / show / remove manage named tokens, which may be read-only"))]
    Token {
        #[command(subcommand)]
        action: Option<TokenAction>,
        #[arg(long, help = ictl_l10n::tr!("换一个新的 owner 令牌（用它登录的浏览器都要重新登录）", "Replace the owner token (browsers logged in with it log in again)"))]
        new: bool,
    },
}

#[derive(Subcommand)]
enum TokenAction {
    #[command(about = ictl_l10n::tr!("加一个有名字的令牌（比如每人一个、每台设备一个），显示它和登录链接；--read-only 只能看画面、设备状态和任务，不能操作", "Add a named token (one per person or device, say) and show it with links that log in; --read-only can watch the picture, the device's state and tasks but not act"))]
    Add {
        name: String,
        #[arg(long)]
        read_only: bool,
    },
    #[command(about = ictl_l10n::tr!("列出令牌的名字和权限（不显示令牌本身）", "List the tokens' names and roles (not the tokens)"))]
    List,
    #[command(about = ictl_l10n::tr!("显示一个令牌和它的登录链接；--new 换一个新的", "Show a token and links that log in with it; --new replaces it"))]
    Show {
        name: String,
        #[arg(long)]
        new: bool,
    },
    #[command(about = ictl_l10n::tr!("删掉一个令牌，用它登录的浏览器和程序马上进不来；最后一个能操作的令牌不能删", "Remove a token: browsers and programs logged in with it are out at once; the last token that may operate stays"))]
    Remove { name: String },
}

#[derive(Subcommand)]
enum ViewerServiceAction {
    #[command(about = ictl_l10n::tr!("装成登录后自动启动的服务并启动；会记下当前终端的 PATH（找 claude、codex 用），PATH 变了再装一次", "Set up the service that starts at login and start it; it keeps this shell's PATH (to find claude and codex), so install again if that changes"))]
    Install,
    Uninstall,
    Start,
    Stop,
    #[command(about = ictl_l10n::tr!("重启，改过 IPHONE_CONTROL_VIEWER_* 设置后用", "Restart, after changing the IPHONE_CONTROL_VIEWER_* settings"))]
    Restart,
}

/// 锁屏密码按设备分开存：一台的密码不会输进另一台
#[derive(Subcommand)]
enum PasscodeAction {
    Set {
        #[arg(help = ictl_l10n::tr!("哪台设备（UDID 或设备名）；不给就是守护进程正在控制的那台", "Which device (UDID or name); defaults to the one the daemon controls"))]
        #[arg(long)]
        device: Option<String>,
    },
    Clear {
        #[arg(help = ictl_l10n::tr!("哪台设备（UDID 或设备名）；不给就是守护进程正在控制的那台", "Which device (UDID or name); defaults to the one the daemon controls"))]
        #[arg(long)]
        device: Option<String>,
        #[arg(help = ictl_l10n::tr!("删掉所有设备的密码", "Delete the passcodes of all devices"))]
        #[arg(long, conflicts_with = "device")]
        all: bool,
    },
}

fn main() -> anyhow::Result<()> {
    // 静态补全必须在读含密钥的设置、创建线程和维护锁之前返回。
    if completions::requested(std::env::args_os().skip(1)) {
        let cli = Cli::parse();
        if let Some(Command::Completions { shell }) = cli.command {
            return completions::write(shell, &mut std::io::stdout().lock());
        }
    }
    // 设置文件先读进环境（命令行上已设的优先），要在启动任何线程之前：语言、代理、通知等对所有命令都生效。
    // 控制台给它的 agent 起的 MCP 服务（`mcp --task-token-file`）只连本机：设置文件里给自己的命令连别处用的地址不读，
    // 读了会和这个参数冲突、服务起不来
    let local_only = mcp_with_token_file(std::env::args_os().skip(1));
    let skip: &[&str] =
        if local_only { &[ictl_daemon::protocol::env::URL, ictl_daemon::protocol::env::CA] } else { &[] };
    envfile::load_into_process(skip);
    tokio::runtime::Runtime::new()?.block_on(run())
}

/// `mcp --task-token-file FILE` (or `=FILE`): read off the raw arguments, before clap (which caches the language,
/// known only once the settings are loaded). Not taken for an argument of another command that happens to read the
/// same (a prompt of `task run`), and arguments that aren't UTF-8 are read too
fn mcp_with_token_file(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    let mut args = args.into_iter();
    if completions::command(&mut args).is_none_or(|c| c != "mcp") {
        return false;
    }
    while let Some(arg) = args.next() {
        if arg == "--task-token-file" || arg.as_encoded_bytes().starts_with(b"--task-token-file=") {
            return true;
        }
        if arg == "--" {
            return false;
        }
        // an option's value isn't an option (`--ca --task-token-file` is a certificate of that name)
        if arg == "--url" || arg == "--ca" {
            args.next();
        }
    }
    false
}

/// Commands that ask once, print the result and end; see [`restore_sigpipe`]
fn prints_and_exits(command: Option<&Command>) -> bool {
    matches!(
        command,
        Some(
            Command::Status
                | Command::Doctor
                | Command::Devices
                | Command::McpConfig
                | Command::Select { .. }
                | Command::UnlockReset
                | Command::NotifyTest { .. }
                | Command::Update { action: Some(UpdateAction::Check { .. }), .. }
        )
    ) || matches!(command, Some(Command::Task { action, .. }) if task::prints_and_exits(action))
}

/// Rust starts every program with SIGPIPE ignored, so once the reader of stdout has gone (`iphone-control status |
/// head -1`), the next write is an EPIPE error and `println!` panics on it (exit 101 and a panic message). Commands
/// that only print a result get the usual behaviour back: the reader going away ends the process quietly, like any
/// other command-line tool. Not for the long-running commands (daemon, mcp, viewer, wda-bridge), nor for those
/// that keep talking to the daemon across its restarts (update, service, setup): there a write to a socket or a
/// child's pipe whose other end closed would end the process instead of returning an error it handles
fn restore_sigpipe() {
    // SAFETY: setting a signal's disposition back to its default, before any other thread exists that writes
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// The task's token from `mcp --task-token-file`. Given the file, there must be a token in it: without one the server
/// would run outside the task (no scope, no pause, no confirmation), so it doesn't start at all
fn read_task_token(f: &std::path::Path) -> anyhow::Result<String> {
    let t = std::fs::read_to_string(f).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
    let t = t.trim();
    anyhow::ensure!(
        !t.is_empty(),
        "{}: {}",
        f.display(),
        ictl_l10n::tr!("任务口令文件是空的", "the task token file is empty")
    );
    Ok(t.to_owned())
}

async fn run() -> anyhow::Result<()> {
    // 依赖树里 rustls 的 ring 和 aws-lc-rs 都开着，不装默认 provider 的话第一个 HTTPS 请求就 panic
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut cli = Cli::parse();
    if !matches!(cli.command, Some(Command::Ddi { .. })) {
        netguard::deny()?;
    }
    if prints_and_exits(cli.command.as_ref()) {
        restore_sigpipe();
    }
    let quiet = matches!(cli.command, Some(Command::Mcp { .. }));
    // ICTL_LOG 留空（配置文件里常见的 `ICTL_LOG=`）当作没设；原来空值会生成一个什么都不放行的过滤器
    let filter = env_nonempty(ictl_daemon::protocol::env::LOG)
        .and_then(|v| tracing_subscriber::EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| {
            tracing_subscriber::EnvFilter::new(if quiet { "warn" } else { "info,idevice=warn,apple_codesign=warn" })
        });
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(filter)
        .init();

    // Lifetime clients hold this through pauses and confirmations, and direct-device CLI
    // commands participate even when they bypass the daemon. The MCP server, which agents keep running for hours,
    // takes it for each tool call instead (`ictl_mcp::serve_stdio`); over --url it talks to another machine.
    let _client = match &cli.command {
        Some(
            Command::Daemon
            | Command::Update { .. }
            | Command::McpConfig
            | Command::Mcp { .. }
            | Command::Status
            | Command::Completions { .. },
        ) => None,
        _ => Some(ictl_daemon::maintenance::shared()?),
    };
    let Some(command) = cli.command.take() else { return guide::first_run(&cli).await };
    match command {
        Command::Completions { shell } => completions::write(shell, &mut std::io::stdout().lock()),
        Command::Update { action: None, yes } => update::upgrade(&cli.socket, update::check(false).await?, yes).await,
        Command::Update { action: Some(action), .. } => update_command(action, &cli.socket).await,
        Command::Daemon => {
            let mut cfg = ictl_daemon::Config::from_env(&cli.data_dir);
            cfg.socket = cli.socket;
            ictl_daemon::run(cfg).await
        }
        Command::Ddi { action } => ddi(&cli.data_dir, action).await,
        Command::Mcp { url: Some(url), ca, .. } => mcp_bridge::run(&url, ca.as_deref()).await,
        Command::Mcp { url: None, task_token_file, .. } => {
            let token = task_token_file.as_deref().map(read_task_token).transpose()?;
            ictl_mcp::serve_stdio(cli.socket, Some(ictl_daemon::maintenance::shared), token).await
        }
        Command::McpConfig => {
            println!("{}", mcp_config(&cli.socket)?);
            Ok(())
        }
        Command::Status => status(&cli.socket).await,
        Command::Doctor => print_text(&cli.socket, Request::Doctor).await,
        Command::Setup { reconfigure } => guide::setup(&cli, reconfigure).await,
        Command::Service { action } => service_cmd(&cli.socket, &cli.data_dir, action).await,
        Command::Login { .. } => netguard::refuse("login"),
        Command::Sign => netguard::refuse("sign"),
        Command::Resign { .. } => netguard::refuse("resign"),
        Command::Passcode { action } => passcode(&cli.data_dir, &cli.socket, action).await,
        Command::UnlockReset => print_text(&cli.socket, Request::UnlockReset).await,
        Command::Devices => print_text(&cli.socket, Request::ListDevices).await,
        Command::Select { device } => print_text(&cli.socket, Request::SelectDevice { device }).await,
        Command::WdaBridge { port } => wda_bridge(&cli.socket, port).await,
        Command::Viewer { port, lan, lan_hosts, tls, tls_cert, tls_key, mcp, action } => {
            let tls = viewer::tls::Setting { mode: tls, cert: tls_cert, key: tls_key };
            match action {
                Some(ViewerAction::Token { action, new }) => {
                    let at = ViewerAt { port, lan, lan_hosts: &lan_hosts, tls: &tls, mcp };
                    viewer_token(&cli.data_dir, &at, action, new)
                }
                None => viewer::run(&cli.socket, &cli.data_dir, port, lan, &lan_hosts, &tls, mcp).await,
            }
        }
        Command::Task { url, ca, action } => task::run(&cli.socket, url, ca, action).await,
        #[cfg(feature = "debug-cmds")]
        Command::Debug(args) => debug::run(env_nonempty(ictl_daemon::protocol::env::UDID).as_deref(), args).await,
        Command::NotifyTest { .. } => netguard::refuse("notify-test"),
    }
}

async fn ddi(data_dir: &Path, action: DdiAction) -> anyhow::Result<()> {
    use ictl_device::ddi;
    let cfg = ictl_daemon::Config::from_env(data_dir);
    let device = ictl_device::Device::find(cfg.udid.as_deref()).await?;
    let legacy = ddi::legacy(device.info().await?.major_version());
    let cache = cfg.ddi_cache_for(legacy);
    let files = ddi::files_for(legacy);
    match action {
        DdiAction::Fetch => {
            let url = if legacy { ddi::personalized_url(&cfg.ddi_url) } else { cfg.ddi_url.clone() };
            println!("{}", ddi::ensure_cache(&cache, &url, files).await?.display());
        }
        DdiAction::Mount => {
            if !device.developer_mode_enabled().await? {
                device.reveal_developer_mode().await?;
                bail!(
                    "{}",
                    ictl_l10n::tr!(
                        "先在手机上打开 设置 → 隐私与安全性 → 开发者模式",
                        "First turn on Settings → Privacy & Security → Developer Mode on the phone"
                    )
                );
            }
            if cfg.ddi_dir.is_none() && !ddi::cache_complete(&cache, files) {
                bail!(
                    "{}",
                    ictl_l10n::tr!(
                        "还没有镜像文件：先运行 iphone-control ddi fetch",
                        "No image files yet: run iphone-control ddi fetch first"
                    )
                );
            }
            let dir = ddi::require_complete(cfg.ddi_dir.as_deref().unwrap_or(&cache), files)?;
            let mut t = device.open_tunnel().await?;
            let mounted = if legacy {
                device.legacy_ddi_mounted().await?.then(|| "personalized".to_owned())
            } else {
                t.ddi_mounted().await?
            };
            let version = match mounted {
                Some(v) => v,
                None if legacy => {
                    device.mount_legacy_ddi(&dir).await?;
                    "personalized".into()
                }
                None => t.mount_ddi(&dir).await?,
            };
            t.close().await;
            println!("{}", ictl_l10n::trf!("开发者镜像已挂载 {version}", "Developer disk image mounted: {version}"));
        }
    }
    Ok(())
}

async fn report_daemon(report: &mut update::Report, socket: &Path) {
    report.daemon_version = tokio::time::timeout(Duration::from_secs(1), snapshot(socket))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|s| s.version);
}

async fn update_command(action: UpdateAction, socket: &Path) -> anyhow::Result<()> {
    use update::transaction;
    match action {
        UpdateAction::Check { json } => {
            let mut report = update::check(false).await?;
            report_daemon(&mut report, socket).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{report}");
            }
            if let Some(code) = report.error_code {
                bail!("{}", ictl_l10n::trf!("检查更新失败：{code}", "Update check failed: {code}"))
            }
            Ok(())
        }
        UpdateAction::Policy { policy } => schedule::set_policy(socket, policy),
        UpdateAction::Schedule => schedule::configure(socket),
        UpdateAction::Apply => transaction::apply(socket, false, update::check(false).await?).await,
        UpdateAction::Unpin => transaction::unpin(),
        UpdateAction::Recover { scheduled } => transaction::recover(socket, scheduled).await,
        UpdateAction::Run => {
            let report = update::check(true).await?;
            if report.automatic_patch() {
                transaction::apply(socket, true, report).await?;
            }
            Ok(())
        }
    }
}

/// MCP 进程由客户端直接拉起本程序：显式带上 socket，免得 Claude Code 的环境里没有 XDG_RUNTIME_DIR 时算出别的位置。
/// 英文、开发者工具开关写进注册命令：MCP 客户端不带用户 shell 的环境
fn mcp_config(socket: &Path) -> anyhow::Result<String> {
    Ok(mcp_command(&service::stable_exe()?, socket))
}

/// After `service stop` / `uninstall`: the WDA launched in the background doesn't end with the
/// daemon, so restarts and updates don't interrupt it; stopping the service on purpose ends it too. Not while a
/// daemon still answers (one run by hand): it keeps using its WDA
async fn end_background_wda(socket: &Path, data_dir: &Path) {
    use ictl_daemon::detached::StoppedWda;
    if tokio::net::UnixStream::connect(socket).await.is_ok() {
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

async fn service_cmd(socket: &Path, data_dir: &Path, action: ServiceAction) -> anyhow::Result<()> {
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
            service::uninstall()?;
            end_background_wda(socket, data_dir).await;
        }
        ServiceAction::Start => service::start(&service::find().ok_or_else(none)?)?,
        ServiceAction::Stop => {
            service::stop(&service::find().ok_or_else(none)?)?;
            end_background_wda(socket, data_dir).await;
        }
        ServiceAction::Restart => service::restart(&service::find().ok_or_else(none)?)?,
        ServiceAction::Viewer { action } => viewer_service_cmd(action)?,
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

/// `s` padded to `width` columns, CJK and other wide characters taking two
fn pad(s: &str, width: usize) -> String {
    let w: usize =
        s.chars().map(|c| if ('\u{1100}'..='\u{ffdc}').contains(&c) && c > '\u{2e7f}' { 2 } else { 1 }).sum();
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

/// Where the viewer listens, for links that log in
struct ViewerAt<'a> {
    port: u16,
    lan: bool,
    lan_hosts: &'a [String],
    tls: &'a viewer::tls::Setting,
    mcp: bool,
}

/// `viewer token …`: the viewer's login tokens. The viewer reads the file again when it changes
fn viewer_token(data_dir: &Path, at: &ViewerAt, action: Option<TokenAction>, new: bool) -> anyhow::Result<()> {
    use viewer::auth;
    let entry = match action {
        None if new => auth::renew(data_dir, auth::OWNER)?,
        None => auth::get(data_dir, auth::OWNER)?,
        Some(TokenAction::Show { name, new: true }) => auth::renew(data_dir, &name)?,
        Some(TokenAction::Show { name, new: false }) => auth::get(data_dir, &name)?,
        Some(TokenAction::Add { name, read_only }) => {
            auth::add(data_dir, &name, if read_only { auth::Role::View } else { auth::Role::Operate })?
        }
        Some(TokenAction::List) => {
            for e in auth::load(data_dir)? {
                let role = match e.role {
                    auth::Role::Operate => ictl_l10n::tr!("可操作", "operate"),
                    auth::Role::View => ictl_l10n::tr!("只读", "read-only"),
                };
                let created = chrono::DateTime::from_timestamp(e.created as i64, 0)
                    .map(|t| t.format("%Y-%m-%d").to_string())
                    .unwrap_or_default();
                println!("{} {} {created}", pad(&e.name, 24), pad(role, 10));
            }
            println!("{}", ictl_l10n::trf!("（存在 {}）", "(kept in {})", auth::tokens_file(data_dir).display()));
            return Ok(());
        }
        Some(TokenAction::Remove { name }) => {
            auth::remove(data_dir, &name)?;
            println!(
                "{}",
                ictl_l10n::trf!(
                    "已删掉 {name}：用它登录的浏览器和程序马上进不来了。",
                    "Removed {name}: browsers and programs logged in with it are out now."
                )
            );
            return Ok(());
        }
    };
    let (token, port) = (&entry.token, at.port);
    let role = match entry.role {
        auth::Role::Operate => ictl_l10n::tr!("可操作", "may operate"),
        auth::Role::View => ictl_l10n::tr!(
            "只读：只能看画面、设备状态和任务",
            "read-only: watches the picture, the device's state and tasks"
        ),
    };
    println!("{}", ictl_l10n::trf!("令牌    {}（{role}）", "Token   {} ({role})", entry.name));
    println!("        {token}");
    println!(
        "{}",
        ictl_l10n::trf!(
            "本机    http://127.0.0.1:{port}/?token={token}",
            "Here    http://127.0.0.1:{port}/?token={token}"
        )
    );
    let scheme = if at.tls.enabled(at.lan) { "https" } else { "http" };
    if at.lan {
        for a in viewer::lan_addresses(at.lan_hosts) {
            println!(
                "{}",
                ictl_l10n::trf!(
                    "局域网  {scheme}://{a}:{port}/?token={token}",
                    "Network {scheme}://{a}:{port}/?token={token}"
                )
            );
        }
    }
    if at.mcp && entry.role == auth::Role::Operate {
        println!(
            "MCP     claude mcp add --transport http iphone http://127.0.0.1:{port}/mcp --header \"Authorization: Bearer {token}\""
        );
    }
    println!(
        "{}",
        ictl_l10n::tr!(
            "链接里带着令牌：别发到聊天或公开的地方。打开一次后浏览器会记住登录（30 天），地址栏里的令牌会被去掉。",
            "The links carry the token: don't paste them into chats or anywhere public. Opened once, the browser stays logged in (30 days) and the token leaves the address bar."
        )
    );
    if new {
        println!(
            "{}",
            ictl_l10n::tr!(
                "已换成新令牌，马上生效：用旧令牌登录的浏览器和 MCP 客户端都要用新的。",
                "The token was replaced, effective now: browsers and MCP clients that used the old one need the new one."
            )
        );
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
                    ictl_l10n::tr!(
                        "这个终端的 PATH 里没有 claude 或 codex，服务里的控制台也用不了 AI 任务；装好后在 PATH 里能找到它们的终端里再装一次。",
                        "Neither claude nor codex is on this shell's PATH, so the service's viewer can't run AI tasks either; install again from a shell where they are."
                    )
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

fn mcp_command(exe: &Path, socket: &Path) -> String {
    let lang = if ictl_l10n::is_en() { format!("-e {}=en ", ictl_l10n::ENV) } else { String::new() };
    let dev = if ictl_mcp::dev_tools_enabled() { "-e IPHONE_CONTROL_DEV_TOOLS=1 " } else { "" };
    format!(
        "claude mcp add iphone -s user {lang}{dev}-- {} --socket {} mcp",
        shell_quote(&exe.to_string_lossy()),
        shell_quote(&socket.to_string_lossy())
    )
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+=:@%".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

async fn status(socket: &Path) -> anyhow::Result<()> {
    let s = snapshot(socket).await?;
    println!("{}", ictl_l10n::trf!("状态      {}", "State     {}", s.state.describe()));
    if let Some(d) = &s.device {
        println!(
            "{}",
            ictl_l10n::trf!(
                "手机      {} {} iOS {}",
                "Phone     {} {} iOS {}",
                d.udid,
                d.product_type,
                d.product_version
            )
        );
    }
    let current = s.device.as_ref().map(|d| d.udid.as_str());
    let others: Vec<String> =
        s.devices.iter().filter(|d| Some(d.udid.as_str()) != current).map(ictl_daemon::core::device_label).collect();
    if !others.is_empty() {
        println!(
            "{}",
            ictl_l10n::trf!(
                "另外接着  {}（iphone-control select 切换）",
                "Also on   {} (switch with iphone-control select)",
                others.join(ictl_l10n::tr!("、", ", "))
            )
        );
    }
    match (&s.pinned, s.pinned_by_env) {
        (Some(p), true) => println!(
            "{}",
            ictl_l10n::trf!("选设备    IPHONE_UDID 固定为 {p}", "Device    pinned by IPHONE_UDID to {p}")
        ),
        (Some(p), false) => println!(
            "{}",
            ictl_l10n::trf!(
                "选设备    选定了 {p}（iphone-control select auto 改回自动选）",
                "Device    {p} selected (iphone-control select auto for automatic)"
            )
        ),
        (None, _) if !others.is_empty() => println!(
            "{}",
            ictl_l10n::tr!(
                "选设备    自动（正在控制的那台断开才换）",
                "Device    automatic (switches only when the controlled one disconnects)"
            )
        ),
        (None, _) => {}
    }
    let p = &s.persisted;
    if s.native {
        // 原生控制用不到 WDA 和签名：不提示装 WDA（签名详情见 doctor）
        println!(
            "{}",
            ictl_l10n::tr!(
                "控制方式  原生（iOS 27 起不用 WDA；要改回 WDA，在 ~/.config/iphone-control/env 里设 ICTL_IOS_BACKEND=wda）",
                "Control   native (no WDA from iOS 27; to go back to WDA, set ICTL_IOS_BACKEND=wda in ~/.config/iphone-control/env)"
            )
        );
    } else {
        println!("WDA       {}", p.wda_bundle.as_deref().unwrap_or(ictl_l10n::tr!("未签名", "not signed")));
        match &s.device_profile {
            ictl_daemon::core::DeviceProfile::Missing => {
                println!(
                    "{}",
                    ictl_l10n::tr!(
                        "描述文件  这台手机上没有装当前 Apple ID 签的 WDA（iphone-control setup）",
                        "Profile   no WDA signed by the current Apple ID on this phone (iphone-control setup)"
                    )
                )
            }
            dp => {
                if let Some(left) = dp.left(p) {
                    let whose = if matches!(dp, ictl_daemon::core::DeviceProfile::Expires(_)) {
                        ictl_l10n::tr!("手机上的", "on the phone, ")
                    } else {
                        ictl_l10n::tr!("上次签的", "last signed, ")
                    };
                    println!(
                        "{}",
                        ictl_l10n::trf!(
                            "描述文件  {whose}还剩 {} 小时",
                            "Profile   {whose}{} hours left",
                            left.as_secs() / 3600
                        )
                    );
                }
            }
        }
        if let Some(r) = p.last_resign_text() {
            println!("{}", ictl_l10n::trf!("上次重签  {r}", "Re-signed {r}"));
        }
    }
    let unlock = match (s.auto_unlock, s.unlock_disabled) {
        (_, true) => ictl_l10n::tr!(
            "已停用（之前输错过，iphone-control unlock-reset）",
            "disabled (a wrong passcode earlier; iphone-control unlock-reset)"
        ),
        (true, false) => ictl_l10n::tr!("已启用", "enabled"),
        (false, false) => ictl_l10n::tr!("未启用", "off"),
    };
    println!("{}", ictl_l10n::trf!("自动解锁  {unlock}", "Unlock    {unlock}"));
    println!(
        "{}",
        ictl_l10n::trf!(
            "通知      {}",
            "Notify    {}",
            if s.notify_configured {
                ictl_l10n::tr!("已配置", "configured")
            } else {
                ictl_l10n::tr!("未配置", "not configured")
            }
        )
    );
    println!("{}", ictl_l10n::tr!("\n最近日志：", "\nRecent log:"));
    for l in s.log_tail {
        println!("  {l}");
    }
    Ok(())
}

fn read_line(prompt: &str) -> anyhow::Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    // Do not use Stdin's global BufReader here: it can read ahead into the
    // next menu's pasted answer, which the raw terminal reader cannot see.
    use std::io::Read;
    use std::os::fd::AsFd;
    let mut input = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut bytes = Vec::new();
    let mut byte = [0];
    let mut overflow = false;
    loop {
        match input.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => {
                if bytes.len() < 4096 {
                    bytes.push(byte[0]);
                } else {
                    overflow = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::ensure!(!overflow, "{}", ictl_l10n::tr!("输入超过 4096 字节", "Input exceeds 4096 bytes"));
    if byte[0] != b'\n' {
        bail!(
            "{}",
            ictl_l10n::tr!(
                "读不到输入（标准输入已关闭）：在终端里运行",
                "Can't read input (stdin is closed): run it in a terminal"
            )
        );
    }
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

/// 不回显地读一行（用 stty 关回显，不引入额外依赖）
fn read_secret(prompt: &str) -> anyhow::Result<String> {
    let stty = |arg: &str| {
        std::process::Command::new("stty")
            .arg(arg)
            .stdin(
                std::fs::File::open("/dev/tty").map(std::process::Stdio::from).unwrap_or(std::process::Stdio::null()),
            )
            .status()
    };
    let echo_off = stty("-echo").map(|s| s.success()).unwrap_or(false);
    let r = read_line(prompt);
    if echo_off {
        let _ = stty("echo");
        println!();
    }
    r
}

async fn login(data_dir: &Path, email: Option<String>) -> anyhow::Result<()> {
    println!(
        "{}",
        ictl_l10n::tr!(
            "建议用一个专门的免费 Apple ID，不要用主账号。",
            "Use a dedicated free Apple ID, not your main account."
        )
    );
    println!(
        "{}",
        ictl_l10n::tr!(
            "密码和验证码由本程序直接发给苹果；登录时会请求 anisette 服务生成设备标识（默认第三方，可用 ICTL_ANISETTE_URL 改成自建）。",
            "The password and verification code go straight from this program to Apple; signing in asks an anisette service for device identifiers (a third-party one by default, set ICTL_ANISETTE_URL to use your own)."
        )
    );
    let email = match email {
        Some(e) => e,
        None => read_line(ictl_l10n::tr!("Apple ID 邮箱: ", "Apple ID email: "))?,
    };
    if email.is_empty() {
        bail!("{}", ictl_l10n::tr!("没有输入 Apple ID 邮箱", "No Apple ID email entered"));
    }
    let password = read_secret(ictl_l10n::tr!("密码(输入不显示): ", "Password (hidden): "))?;
    if password.is_empty() {
        bail!("{}", ictl_l10n::tr!("没有输入密码", "No password entered"));
    }
    let two_factor = |req: ictl_sign::TwoFactorRequest| -> Result<ictl_sign::TwoFactorAction, String> {
        let sms = !req.trusted_phone_numbers.is_empty();
        let prompt = match req.method {
            ictl_sign::TwoFactorMethod::Sms => ictl_l10n::tr!("短信验证码: ", "SMS code: "),
            ictl_sign::TwoFactorMethod::Device if sms => ictl_l10n::tr!(
                "设备上收到的验证码(输入 sms 改为短信接收): ",
                "Code shown on your device (enter sms to get it by text message): "
            ),
            ictl_sign::TwoFactorMethod::Device => ictl_l10n::tr!("设备上收到的验证码: ", "Code shown on your device: "),
        };
        let code = read_line(prompt).map_err(|e| e.to_string())?;
        if sms && code.eq_ignore_ascii_case("sms") {
            return Ok(ictl_sign::TwoFactorAction::SendSms(req.trusted_phone_numbers[0].id));
        }
        Ok(ictl_sign::TwoFactorAction::SubmitCode(code))
    };
    account_dir(data_dir).login(&email, &password, two_factor).await?;
    println!(
        "{}",
        ictl_l10n::trf!(
            "登录成功，会话已保存到 {}",
            "Signed in, session saved to {}",
            account_dir(data_dir).dir.display()
        )
    );
    Ok(())
}

async fn passcode(data_dir: &Path, socket: &Path, action: PasscodeAction) -> anyhow::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let cfg = ictl_daemon::Config::from_env(data_dir);
    match action {
        PasscodeAction::Clear { all: true, .. } => {
            let _ = std::fs::remove_dir_all(cfg.passcodes_dir());
            let _ = std::fs::remove_file(cfg.legacy_passcode_file());
            println!(
                "{}",
                ictl_l10n::tr!(
                    "已删除所有设备的锁屏密码，自动解锁关闭。",
                    "Deleted the passcodes of all devices, auto-unlock is off."
                )
            );
        }
        PasscodeAction::Clear { device, .. } => {
            let d = target_device(socket, device.as_deref()).await?;
            let _ = std::fs::remove_file(cfg.passcode_file_for(&d.udid));
            println!(
                "{}",
                ictl_l10n::trf!(
                    "已删除 {} 的锁屏密码，这台的自动解锁关闭。",
                    "Deleted the passcode of {}, auto-unlock is off for it.",
                    ictl_daemon::core::device_label(&d)
                )
            );
        }
        PasscodeAction::Set { device } => {
            let d = target_device(socket, device.as_deref()).await?;
            let path = cfg.passcode_file_for(&d.udid);
            println!("{}", ictl_l10n::trf!("设备：{}", "Device: {}", ictl_daemon::core::device_label(&d)));
            println!(
                "{}",
                ictl_l10n::tr!(
                    "自动解锁：锁屏后，MCP 操作前会用这个密码解锁手机。",
                    "Auto-unlock: when the phone is locked, MCP actions use this passcode to unlock it first."
                )
            );
            println!(
                "{}",
                ictl_l10n::tr!(
                    "风险：能登录这台机器、或能调用这个 MCP 的人，都能解锁你的手机。",
                    "Risk: anyone who can log in to this machine or call this MCP server can unlock your phone."
                )
            );
            println!(
                "{}",
                ictl_l10n::tr!(
                    "保护：每按一位都核对；整串输完仍锁着就停用自动解锁并推送通知，不会累计输错。只支持纯数字。",
                    "Safeguards: every digit is checked; if the phone is still locked after the whole passcode, auto-unlock is disabled and a notification is sent, so wrong attempts don't pile up. Numeric passcodes only."
                )
            );
            let p = read_secret(ictl_l10n::tr!("锁屏密码(输入不显示): ", "Passcode (hidden): "))?;
            if p.len() < 4 || !p.bytes().all(|b| b.is_ascii_digit()) {
                bail!(
                    "{}",
                    ictl_l10n::tr!(
                        "只支持 4 位以上的纯数字密码",
                        "Only numeric passcodes with 4 or more digits are supported"
                    )
                );
            }
            cfg.ensure_passcodes_dir()?;
            let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&path)?;
            // mode() 只在新建时生效：已有文件也收紧
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(p.as_bytes())?;
            println!(
                "{}",
                ictl_l10n::tr!(
                    "已保存（只用于这台设备）。别忘了在手机上把「自动锁定」从「永不」改回较短时间。",
                    "Saved (for this device only). Remember to set Auto-Lock on the phone back from “Never” to a shorter time."
                )
            );
        }
    }
    Ok(())
}

/// 每隔 `every` 检查一次，直到 `check` 返回 true 或超时
async fn wait_until<F, Fut>(timeout: Duration, every: Duration, mut check: F) -> bool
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

/// The phone's part of the guide: connect, pair, Developer Mode, Apple ID, sign and install WDA, wait for WDA.
/// Needs the daemon running ([`guide`] starts it first)
async fn device_setup(cli: &Cli) -> anyhow::Result<()> {
    use ictl_device::{Device, DeviceError};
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
    let target = target_device(socket, None).await?;
    let udid = Some(target.udid.clone());
    let device = Device::find(udid.as_deref()).await?;
    println!("{}", ictl_l10n::trf!("  手机 {}", "  Phone {}", ictl_daemon::core::device_label(&target)));

    println!("{}", ictl_l10n::tr!("[2/6] 配对", "[2/6] Pairing"));
    if device.paired().await? {
        println!("{}", ictl_l10n::tr!("  已配对", "  Already paired"));
    } else {
        println!(
            "{}",
            ictl_l10n::tr!(
                "  手机上会弹出「要信任此电脑吗?」:点「信任」,再输入锁屏密码。",
                "  The phone shows “Trust This Computer?”: tap “Trust” and enter the passcode."
            )
        );
        let ok = wait_until(Duration::from_secs(300), Duration::from_secs(5), || async {
            match device.pair("iphone-control").await {
                Ok(()) => true,
                Err(DeviceError::PairingPending | DeviceError::PasswordProtected) => false,
                Err(e) => {
                    eprintln!("  {e}");
                    false
                }
            }
        })
        .await;
        if !ok {
            bail!("{}", ictl_l10n::tr!("5 分钟内没完成配对", "Pairing not completed within 5 minutes"));
        }
        println!("{}", ictl_l10n::tr!("  配对成功", "  Paired"));
    }

    println!("{}", ictl_l10n::tr!("[3/6] 开发者模式", "[3/6] Developer Mode"));
    if device.developer_mode_enabled().await.unwrap_or(false) {
        println!("{}", ictl_l10n::tr!("  已打开", "  Already on"));
    } else {
        let _ = device.reveal_developer_mode().await;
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
        let ok = wait_until(Duration::from_secs(900), Duration::from_secs(10), || async {
            match Device::find(udid.as_deref()).await {
                Ok(d) => d.developer_mode_enabled().await.unwrap_or(false),
                Err(_) => false,
            }
        })
        .await;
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
        ictl_daemon::config::IosBackend::parse(std::env::var(ictl_daemon::protocol::env::IOS_BACKEND).ok().as_deref());
    if backend.drives_natively(Some(&target)) {
        return native_setup(socket, &device.udid).await;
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
    let target = device.udid.clone();
    let seen = wait_until(Duration::from_secs(60), Duration::from_secs(2), || async {
        snapshot(socket).await.is_ok_and(|s| {
            s.state != ictl_daemon::machine::DeviceState::Absent && s.device.as_ref().is_none_or(|d| d.udid == target)
        })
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
    let left = snapshot(socket).await.ok().and_then(|s| match s.device_profile {
        ictl_daemon::core::DeviceProfile::Expires(_) => s.device_profile.left(&s.persisted),
        _ => None,
    });
    match left.filter(|l| *l > Duration::from_secs(2 * 86400)) {
        Some(l) => println!(
            "{}",
            ictl_l10n::trf!(
                "  已签名安装，描述文件还剩 {} 天，到期前会自动重签",
                "  Already signed and installed, the profile has {} days left and is re-signed automatically before it expires",
                l.as_secs() / 86400
            )
        ),
        None => print_text(socket, Request::Resign { force: true }).await?,
    }

    println!("{}", ictl_l10n::tr!("[6/6] 等待 WDA 启动", "[6/6] Waiting for WDA to start"));
    let ready_now = snapshot(socket).await.is_ok_and(|s| s.state == ictl_daemon::machine::DeviceState::Ready);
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
    let ready = wait_until(Duration::from_secs(600), Duration::from_secs(10), || async {
        snapshot(socket).await.map(|s| s.state == ictl_daemon::machine::DeviceState::Ready).unwrap_or(false)
    })
    .await;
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
    Ok(())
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
    let ready = wait_until(Duration::from_secs(300), Duration::from_secs(3), || async {
        snapshot(socket).await.is_ok_and(|s| {
            s.state == ictl_daemon::machine::DeviceState::Ready && s.device.as_ref().is_none_or(|d| d.udid == udid)
        })
    })
    .await;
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

/// 显式开启：127.0.0.1:port → 手机上的 WDA 8100。只绑本机回环地址。
/// 本机的其他用户、浏览器里的网页都能访问到，而 WDA 没有认证。
/// 浏览器那条路（DNS rebinding）靠检查 Host 头挡住；本机其他用户挡不住，用完就停。
async fn wda_bridge(socket: &Path, port: u16) -> anyhow::Result<()> {
    // 和守护进程控制同一台（WDA 只在那台上跑着）
    let target = target_device(socket, None).await?;
    let device = ictl_device::Device::find(Some(&target.udid)).await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "{}",
        ictl_l10n::trf!(
            "WDA 桥接 127.0.0.1:{port} → 手机 {} 的 8100 端口（Ctrl-C 停止）",
            "WDA bridge 127.0.0.1:{port} → port 8100 on phone {} (Ctrl-C to stop)",
            device.udid
        )
    );
    println!(
        "{}",
        ictl_l10n::tr!(
            "注意：本机所有用户都能经这个端口控制手机（WDA 没有认证），用完就停掉。",
            "Note: every user on this machine can control the phone through this port (WDA has no authentication); stop it when you're done."
        )
    );
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (client, _) = listener.accept().await?;
        // 连接太多就不接新的（见 MAX_CONNECTIONS）
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let device = device.clone();
        tokio::spawn(async move {
            if let Err(e) = bridge_conn(client, &device).await {
                tracing::warn!("{}", ictl_l10n::log_trf!("桥接连接出错：{e}", "Bridge connection error: {e}"));
            }
            drop(slot);
        });
    }
}

/// 先读到第一个请求的头部，Host 必须是本机回环地址才转发：恶意网页借 DNS rebinding 发到 127.0.0.1 的请求，
/// Host 头是它自己的域名
async fn bridge_conn(mut client: tokio::net::TcpStream, device: &ictl_device::Device) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let (head, body) = read_head(&mut client).await?;
    if !host_is_loopback(&head) {
        client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    }
    let mut remote = device.connect_port(8100).await?;
    remote.write_all(&head).await?;
    remote.write_all(&body).await?;
    tokio::io::copy_bidirectional(&mut client, &mut remote).await?;
    Ok(())
}

/// 本机端口（`wda-bridge`、`viewer`）同时接的连接数上限，满了新连接直接断开（比如开了太多标签页）
const MAX_CONNECTIONS: usize = 32;
const MAX_HEAD: usize = 16 * 1024;
/// 客户端发请求头、请求体时单次读的等待上限：连上不发的连接不能一直占着名额
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// 整个请求头（以及 TLS 握手）的时限：每隔几秒发一个字节的连接也不能一直占着名额
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// 读到请求头结束；返回头部和跟着一起到的那部分请求体
async fn read_head(client: &mut (impl tokio::io::AsyncRead + Unpin)) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    read_head_from(client, Vec::new()).await
}

/// [`read_head`] for the next request on a connection kept open: `data` is what already came of it
async fn read_head_from(
    client: &mut (impl tokio::io::AsyncRead + Unpin),
    data: Vec<u8>,
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let read = async {
        let mut data = data;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let body = data.split_off(i + 4);
                return Ok((data, body));
            }
            if data.len() > MAX_HEAD {
                bail!("{}", ictl_l10n::tr!("请求头太长", "request headers too long"));
            }
            let n = tokio::time::timeout(READ_TIMEOUT, client.read(&mut buf)).await??;
            if n == 0 {
                bail!("{}", ictl_l10n::tr!("连接已关闭", "connection closed"));
            }
            data.extend_from_slice(&buf[..n]);
        }
    };
    tokio::time::timeout(HEAD_TIMEOUT, read)
        .await
        .map_err(|_| anyhow::anyhow!("{}", ictl_l10n::tr!("请求头没有按时发完", "request headers took too long")))?
}

/// HTTP 请求头里的 Host 是不是 localhost / 127.0.0.1 / [::1]（端口不限）
fn host_is_loopback(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let Some(host) = text.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("host").then(|| v.trim().to_ascii_lowercase())
    }) else {
        return false;
    };
    let name = match host.strip_prefix('[') {
        Some(rest) => format!("[{}]", rest.split(']').next().unwrap_or_default()),
        None => host.split(':').next().unwrap_or_default().to_owned(),
    };
    matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

#[cfg(test)]
mod tests {
    use super::{host_is_loopback, mcp_command};

    /// The viewer's settings come from the settings file as environment variables (also for the viewer service):
    /// `IPHONE_CONTROL_VIEWER_LAN=1` turns `--lan` on. A plain flag only took true/false, so the service didn't start
    /// `--url` anywhere in `task …`, or from IPHONE_CONTROL_URL (which `task run --url` gives its command), and for
    /// `mcp`
    /// Given a token file, the server works for that task or doesn't start: an empty one isn't "no task"
    #[test]
    fn an_empty_task_token_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("ictl-token-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.token");
        for (content, ok) in [("", false), (" \n\t", false), ("abc\n", true)] {
            std::fs::write(&f, content).unwrap();
            assert_eq!(super::read_task_token(&f).ok().as_deref(), ok.then_some("abc"), "{content:?}");
        }
        assert!(super::read_task_token(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_remote_viewer_from_a_flag_or_the_environment() {
        use clap::Parser;
        let task = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Task { url, .. }) => url,
            _ => panic!("not task"),
        };
        let mcp = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Mcp { url, .. }) => url,
            _ => panic!("not mcp"),
        };
        // SAFETY: only this test sets this variable
        unsafe { std::env::remove_var(ictl_daemon::protocol::env::URL) };
        assert_eq!(task(&["i", "task", "pause", "abc"]), None);
        assert_eq!(mcp(&["i", "mcp"]), None, "the local stdio server, as before");
        assert_eq!(task(&["i", "task", "--url", "https://a:1", "pause", "abc"]).as_deref(), Some("https://a:1"));
        assert_eq!(task(&["i", "task", "approve", "abc", "--url", "https://a:1"]).as_deref(), Some("https://a:1"));
        assert_eq!(mcp(&["i", "mcp", "--url", "https://a:1"]).as_deref(), Some("https://a:1"));
        // the token file is for the local server only: never silently dropped for a bridge
        let both = ["i", "mcp", "--url", "https://a:1", "--task-token-file", "/x/t.token"];
        assert!(super::Cli::try_parse_from(both).is_err());
        assert!(super::Cli::try_parse_from(["i", "mcp", "--task-token-file", "/x/t.token"]).is_ok());
        unsafe { std::env::set_var(ictl_daemon::protocol::env::URL, "https://b:2") };
        assert!(
            super::Cli::try_parse_from(["i", "mcp", "--task-token-file", "/x/t.token"]).is_err(),
            "nor for one from the environment"
        );
        assert_eq!(task(&["i", "task", "finish", "done"]).as_deref(), Some("https://b:2"));
        assert_eq!(mcp(&["i", "mcp"]).as_deref(), Some("https://b:2"));
        unsafe { std::env::remove_var(ictl_daemon::protocol::env::URL) };
    }

    #[test]
    fn token_names_line_up_in_columns() {
        assert_eq!(super::pad("owner", 8), "owner   ");
        assert_eq!(super::pad("客厅电视", 10), "客厅电视  ", "four wide characters are eight columns");
        assert_eq!(super::pad("toolongname", 4), "toolongname");
    }

    #[test]
    fn viewer_settings_from_the_environment() {
        use clap::Parser;
        let parse = |lan: Option<&str>| {
            // SAFETY: only this test sets these variables
            unsafe {
                match lan {
                    Some(v) => std::env::set_var(ictl_daemon::protocol::env::VIEWER_LAN, v),
                    None => std::env::remove_var(ictl_daemon::protocol::env::VIEWER_LAN),
                }
                std::env::set_var(ictl_daemon::protocol::env::VIEWER_PORT, "8202");
                std::env::set_var(ictl_daemon::protocol::env::VIEWER_LAN_HOSTS, "nas.example,nas2");
            }
            match super::Cli::try_parse_from(["iphone-control", "viewer"]).map(|c| c.command) {
                Ok(Some(super::Command::Viewer { port, lan, lan_hosts, action: None, .. })) => (port, lan, lan_hosts),
                other => panic!("{lan:?}: {:?}", other.err()),
            }
        };
        for v in ["1", "yes", "on", "true"] {
            assert!(parse(Some(v)).1, "{v}");
        }
        for v in ["0", "no", "off", "false"] {
            assert!(!parse(Some(v)).1, "{v}");
        }
        assert_eq!(parse(None), (8202, false, vec!["nas.example".to_owned(), "nas2".to_owned()]));
        unsafe {
            std::env::remove_var(ictl_daemon::protocol::env::VIEWER_PORT);
            std::env::remove_var(ictl_daemon::protocol::env::VIEWER_LAN_HOSTS);
        }
    }
    use ictl_l10n::{Lang, with_lang};
    use std::path::Path;

    /// Only the commands that print once and end get SIGPIPE's default disposition back
    #[test]
    fn sigpipe_default_only_for_commands_that_print_and_end() {
        use super::{Cli, prints_and_exits};
        use clap::Parser;

        let prints = |args: &[&str]| {
            let cli = Cli::try_parse_from(std::iter::once("iphone-control").chain(args.iter().copied())).unwrap();
            prints_and_exits(cli.command.as_ref())
        };
        for args in [&["status"][..], &["doctor"], &["devices"], &["mcp-config"], &["update", "check", "--json"]] {
            assert!(prints(args), "{args:?}");
        }
        for args in [
            &["daemon"][..],
            &["mcp"],
            &["viewer"],
            &["wda-bridge"],
            &["update"],
            &["update", "apply"],
            &["service", "restart"],
            &["setup"],
            &[],
        ] {
            assert!(!prints(args), "{args:?}");
        }
    }

    #[test]
    fn update_accepts_no_subcommand_and_preserves_read_only_check() {
        use super::{Cli, Command, UpdateAction};
        use clap::Parser;

        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        assert!(matches!(parse(&["iphone-control", "update"]), Some(Command::Update { action: None, yes: false })));
        assert!(matches!(
            parse(&["iphone-control", "update", "-y"]),
            Some(Command::Update { action: None, yes: true })
        ));
        assert!(matches!(
            parse(&["iphone-control", "update", "check", "--json"]),
            Some(Command::Update { action: Some(UpdateAction::Check { json: true }), .. })
        ));
        assert!(Cli::try_parse_from(["iphone-control", "update", "rollback"]).is_err(), "rollback was removed");
    }

    /// 英文时注册命令带上语言（MCP 客户端不带用户 shell 的环境）；中文时不带
    #[test]
    fn mcp_config_carries_english() {
        let cmd = |l| with_lang(l, || mcp_command(Path::new("/b/iphone-control"), Path::new("/s")));
        assert_eq!(cmd(Lang::Zh), "claude mcp add iphone -s user -- /b/iphone-control --socket /s mcp");
        assert_eq!(
            cmd(Lang::En),
            "claude mcp add iphone -s user -e IPHONE_CONTROL_LANG=en -- /b/iphone-control --socket /s mcp"
        );
    }

    #[test]
    fn bridge_only_accepts_loopback_host() {
        assert!(host_is_loopback(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1:8100\r\n\r\n"));
        assert!(host_is_loopback(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n"));
        assert!(host_is_loopback(b"GET / HTTP/1.1\r\nHost: [::1]:8100\r\n\r\n"));
        assert!(!host_is_loopback(b"GET / HTTP/1.1\r\nHost: evil.example:8100\r\n\r\n"));
        assert!(!host_is_loopback(b"GET / HTTP/1.1\r\nHost: localhost.evil.example\r\n\r\n"));
        assert!(!host_is_loopback(b"GET / HTTP/1.1\r\n\r\n"));
    }

    /// Only `mcp`'s own option, in either form, after any root options; not a prompt that reads the same, and an
    /// argument that isn't UTF-8 doesn't stop it
    #[test]
    fn the_token_file_option_is_found_only_for_mcp() {
        use super::mcp_with_token_file;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let found = |args: &[&str]| mcp_with_token_file(args.iter().map(OsString::from));
        assert!(found(&["mcp", "--task-token-file", "/t"]));
        assert!(found(&["mcp", "--task-token-file=/t"]));
        assert!(found(&["--socket", "/s.sock", "--data-dir=/d", "mcp", "--task-token-file", "/t"]));
        assert!(!found(&["mcp"]));
        assert!(!found(&["task", "run", "--", "echo", "--task-token-file"]), "another command's argument");
        assert!(!found(&["--socket", "mcp", "status", "--task-token-file"]), "a root option's value isn't the command");
        assert!(!found(&["mcp", "--ca", "--task-token-file"]), "an option's value");
        let odd =
            vec![OsString::from("mcp"), OsString::from_vec(vec![0xff, 0xfe]), OsString::from("--task-token-file=/t")];
        assert!(mcp_with_token_file(odd));
    }
}
