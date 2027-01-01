//! iphone-control：唯一的可执行程序。守护进程、MCP 服务和运维命令都在这里。
//!
//! 不带参数运行是首次运行引导（[`guide`]）：没设置好就一步步引导，设置好以后只显示状态。
//! 运维命令（status、doctor、resign、unlock-reset）经控制接口问守护进程；
//! setup、login、passcode 需要交互，直接在本进程里做。除静态补全外，命令启动时先读 ~/.config/iphone-control/env（[`envfile`]）。

use std::path::{Path, PathBuf};

use account::{login, passcode, read_line, read_secret};
use anyhow::{Context, bail};
use bridge::wda_bridge;
use clap::{Args, Parser, Subcommand};
use client::print_text;
use ictl_daemon::config::env as env_nonempty;
use ictl_fs::procgroup;
use ictl_protocol::{self as protocol, Request};
use ictl_update::{self as update, envfile, report_daemon, schedule, service, shell_quote};
use ictl_viewer::{self as viewer, agent};
use service_cmd::service_cmd;
use setup::{device_setup, wait_until};
use status::{notify_test, status};
use viewer_cmd::{ViewerAt, viewer_token};

mod account;
mod afc;
mod bridge;
mod client;
mod completions;
#[cfg(feature = "debug-cmds")]
mod debug;
mod diagnose;
mod guide;
mod instance_cmd;
mod interrupt;
mod mcp_bridge;
mod record;
mod remote;
mod service_cmd;
mod setup;
mod status;
mod task;
mod viewer_cmd;

/// CLI `clap::ValueEnum` wrapper for [`protocol::ControlMode`] so `--mode` validates strictly and generates shell
/// completions (`drive`, `dry_run`, `guide`, `read_only`, plus kebab-case aliases `dry-run` and `read-only`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum CliControlMode {
    #[default]
    #[value(name = "drive")]
    Drive,
    #[value(name = "dry_run", alias = "dry-run")]
    DryRun,
    #[value(name = "guide")]
    Guide,
    #[value(name = "read_only", alias = "read-only")]
    ReadOnly,
}

impl From<CliControlMode> for protocol::ControlMode {
    fn from(m: CliControlMode) -> Self {
        match m {
            CliControlMode::Drive => Self::Drive,
            CliControlMode::DryRun => Self::DryRun,
            CliControlMode::Guide => Self::Guide,
            CliControlMode::ReadOnly => Self::ReadOnly,
        }
    }
}

#[derive(Parser)]
#[command(name = "iphone-control", version, about = ictl_l10n::tr!("在 Linux、macOS 或 Windows 上控制 iPhone，并提供 MCP 工具", "Control an iPhone from Linux, macOS or Windows, with MCP tools"))]
struct Cli {
    #[arg(help = ictl_l10n::tr!("数据根目录（账号、描述文件、日志等）。默认：普通用户是 ~/.local/share/iphone-control（Windows 为 %USERPROFILE%\\.local\\share\\iphone-control），root 是 /var/lib/iphone-control", "Data directory (account, provisioning profiles, logs, ...). Default: ~/.local/share/iphone-control (%USERPROFILE%\\.local\\share\\iphone-control on Windows) for a regular user, /var/lib/iphone-control for root"))]
    #[arg(long, env = ictl_protocol::env::DATA_DIR, default_value_os_t = protocol::default_data_dir())]
    data_dir: PathBuf,
    #[arg(help = ictl_l10n::tr!("守护进程控制接口（Windows 上为命名管道）。默认：普通用户是 $XDG_RUNTIME_DIR/iphone-control/ctl.sock（无该变量及 Windows 在数据目录下），root 是 /run/iphone-control/ctl.sock", "Daemon control socket (named pipe on Windows). Default: $XDG_RUNTIME_DIR/iphone-control/ctl.sock (in the data directory when unset or on Windows) for a regular user, /run/iphone-control/ctl.sock for root"))]
    #[arg(long, env = ictl_protocol::env::SOCKET, default_value_os_t = protocol::default_socket())]
    socket: PathBuf,
    /// Read off the raw arguments before the settings are, with IPHONE_CONTROL_INSTANCE ([`invocation`]); here so
    /// clap takes it and lists it
    #[arg(long, value_name = "NAME", help = ictl_l10n::tr!("命名实例（一台设备一个守护进程，instance add 登记的）；也可以用 IPHONE_CONTROL_INSTANCE。不给就是默认实例。命令行上的 --socket 优先于环境和设置文件里的实例名", "A named instance (one daemon per device, registered by instance add); IPHONE_CONTROL_INSTANCE too. The default instance without it. A --socket on the command line wins over an instance named in the environment or the settings file"))]
    #[allow(dead_code)]
    instance: Option<String>,
    /// 不给就是首次运行引导（设置好以后显示状态）
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Args)]
struct McpArgs {
    #[arg(long, value_name = "URL", env = ictl_protocol::env::URL, help = ictl_l10n::tr!("手机接在另一台机器上：那台机器的控制台地址。有任务口令（IPHONE_CONTROL_TASK_TOKEN）就只带它，否则用 IPHONE_CONTROL_VIEWER_TOKEN 登录；task run --url 启动的命令会自动设好", "The phone is on another machine: that machine's viewer. With a task's token (IPHONE_CONTROL_TASK_TOKEN) only that is sent, otherwise the login from IPHONE_CONTROL_VIEWER_TOKEN; a command under task run --url has it set already"))]
    url: Option<String>,
    #[arg(long, value_name = "PEM", env = ictl_protocol::env::CA, help = ictl_l10n::tr!("--url 是本机生成的自签证书时，信任这张证书", "With --url and a self-signed certificate: trust it"))]
    ca: Option<PathBuf>,
    /// The task's token, from this file instead of IPHONE_CONTROL_TASK_TOKEN: the control page starts its agent's
    /// MCP server this way, so the token isn't on a command line every user can read
    #[arg(long, value_name = "FILE", hide = true, conflicts_with = "url")]
    task_token_file: Option<PathBuf>,
    /// Read off the raw arguments before the settings are ([`invocation`]): it changes what is read
    #[arg(long, conflicts_with = "url", help = ictl_l10n::tr!("只连本机的 --socket：不管设置文件和环境里的 IPHONE_CONTROL_URL、IPHONE_CONTROL_CA、IPHONE_CONTROL_INSTANCE（mcp-config 生成的命令带它）", "Only this machine's --socket: IPHONE_CONTROL_URL, IPHONE_CONTROL_CA and IPHONE_CONTROL_INSTANCE in the settings file or the environment are ignored (the command mcp-config prints has it)"))]
    #[allow(dead_code)]
    local: bool,
    #[arg(long, value_enum, env = ictl_protocol::env::MODE, default_value_t = CliControlMode::Drive, help = ictl_l10n::tr!("渐进式安全控制模式：drive（默认自主控制）/ dry_run（预演标注不触屏）/ guide（引导标注禁止写操作）/ read_only（只读观察）", "Progressive safety control mode: drive (default), dry_run, guide, or read_only"))]
    mode: CliControlMode,
}

#[derive(Args)]
struct DoctorArgs {
    #[arg(long, help = ictl_l10n::tr!("显示未脱敏的完整设备 ID、网络地址与路径", "Show unredacted device IDs, network addresses and paths"))]
    raw: bool,
    #[arg(long, help = ictl_l10n::tr!("以结构化 JSON 输出诊断结果（默认已脱敏，配合 --raw 输出原始值）", "Print structured diagnostic report as JSON (redacted by default; pass --raw for unredacted output)"))]
    json: bool,
}

#[derive(Args)]
struct LoginArgs {
    #[arg(help = ictl_l10n::tr!("Apple ID 邮箱；不给就交互输入", "Apple ID email; asked for interactively if not given"))]
    email: Option<String>,
    #[arg(long, conflicts_with_all = ["email", "confirm_anisette_origin"], help = ictl_l10n::tr!("不登录：丢掉 anisette 状态，用现在配置的地址重新生成（旧版本生成的状态没记来源，多实例下要先做这一步或 --confirm-anisette-origin）", "Don't sign in: discard the anisette state and make a new one with the address configured now (a state an older version made has no recorded origin; with several instances do this or --confirm-anisette-origin first)"))]
    reprovision_anisette: bool,
    #[arg(long, conflicts_with = "email", help = ictl_l10n::tr!("不登录：确认现在的 anisette 状态就是用现在配置的地址生成的，记下来（只在确知时用；拿不准就用 --reprovision-anisette）", "Don't sign in: confirm the anisette state was made with the address configured now, and record it (only if you know; otherwise use --reprovision-anisette)"))]
    confirm_anisette_origin: bool,
}

#[derive(Args)]
struct ElementAtArgs {
    #[arg(help = ictl_l10n::tr!("屏幕 X 坐标（点）", "Screen X coordinate in points"))]
    x: f64,
    #[arg(help = ictl_l10n::tr!("屏幕 Y 坐标（点）", "Screen Y coordinate in points"))]
    y: f64,
    #[arg(long, help = ictl_l10n::tr!("以 JSON 输出结构化元素信息", "Print structured element metadata as JSON"))]
    json: bool,
}

#[derive(Args)]
struct PullArgs {
    #[arg(value_name = "REMOTE_PATH", help = ictl_l10n::tr!("设备 /var/mobile/Media 下的 POSIX 路径（如 /Downloads/test.json 或 /DCIM/100APPLE/IMG_0001.JPG）", "POSIX path under /var/mobile/Media on the device (e.g. /Downloads/test.json or /DCIM/100APPLE/IMG_0001.JPG)"))]
    remote_path: String,
    #[arg(value_name = "LOCAL_DEST", help = ictl_l10n::tr!("可选：本机保存路径或目标目录；省略时保存到当前目录同名文件", "Optional: local destination file or directory; defaults to ./<remote_basename>"))]
    local_dest: Option<PathBuf>,
}

#[derive(Args)]
struct PushArgs {
    #[arg(value_name = "LOCAL_SRC", help = ictl_l10n::tr!("本机源文件路径（普通文件，≤ 256 MiB，拒绝符号链接）", "Local source file path (regular file, <= 256 MiB, symlinks refused)"))]
    local_src: PathBuf,
    #[arg(value_name = "REMOTE_PATH", help = ictl_l10n::tr!("设备白名单目录下的目标文件路径（如 /Downloads/test.json）", "Target file path under an allowlisted device directory (e.g. /Downloads/test.json)"))]
    remote_path: String,
}

#[derive(Args)]
struct ViewerArgs {
    #[arg(long, env = ictl_protocol::env::VIEWER_PORT, default_value_t = 8200)]
    port: u16,
    // from the settings file as 1/0, yes/no, on/off or true/false (a plain flag's parser only takes true/false)
    #[arg(long, env = ictl_protocol::env::VIEWER_LAN, value_parser = clap::builder::BoolishValueParser::new(), help = ictl_l10n::tr!("也对局域网开放（同一个端口，局域网里用 HTTPS，要令牌登录：iphone-control viewer token），只接受局域网地址来的连接", "Also open to the local network (same port, HTTPS there, login with the token: iphone-control viewer token); only connections from local-network addresses"))]
    lan: bool,
    #[arg(long = "lan-host", value_name = "HOST", env = ictl_protocol::env::VIEWER_LAN_HOSTS, value_delimiter = ',', help = ictl_l10n::tr!("--lan 时还认可的主机名（可写多次）；本机主机名、<主机名>.local 和各网卡 IP 已自动认可", "With --lan, another host name the page answers to (repeatable); this machine's name, <name>.local and its addresses are already accepted"))]
    lan_hosts: Vec<String>,
    #[arg(long, value_enum, env = ictl_protocol::env::VIEWER_TLS, default_value = "auto", help = ictl_l10n::tr!("HTTPS（同一个端口，本机仍可用 http://127.0.0.1）：auto 在 --lan 或给了证书时开启；on、off", "HTTPS (same port; http://127.0.0.1 still works on this machine): auto turns it on with --lan or a certificate; on, off"))]
    tls: viewer::tls::Mode,
    #[arg(long = "tls-cert", value_name = "PEM", env = ictl_protocol::env::VIEWER_TLS_CERT, requires = "tls_key", help = ictl_l10n::tr!("自己的证书（PEM，可带证书链），比如 mkcert 或 tailscale cert 生成的；不给就用本机生成的自签证书", "Your own certificate (PEM, chain allowed), such as one from mkcert or tailscale cert; without it a self-signed one made on this machine"))]
    tls_cert: Option<PathBuf>,
    #[arg(long = "tls-key", value_name = "PEM", env = ictl_protocol::env::VIEWER_TLS_KEY, requires = "tls_cert", help = ictl_l10n::tr!("--tls-cert 的私钥（PEM）", "The private key of --tls-cert (PEM)"))]
    tls_key: Option<PathBuf>,
    #[arg(long, env = ictl_protocol::env::VIEWER_MCP, value_name = "on|off", default_value = "on", action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new(), help = ictl_l10n::tr!("同一个端口上的 MCP（HTTP）：/mcp，本机和（--lan 时）局域网的客户端用 URL 接入；off 关掉", "MCP over HTTP on the same port: /mcp, for clients on this machine and (with --lan) the local network that connect by URL; off turns it off"))]
    mcp: bool,
    #[command(subcommand)]
    action: Option<ViewerAction>,
}

#[derive(Args)]
struct RecordArgs {
    #[arg(short, long, alias = "output", value_name = "FILE", help = ictl_l10n::tr!("输出 .mp4 文件路径（默认 ./iphone-record-<时间>.mp4）", "Output .mp4 file path (default: ./iphone-record-<timestamp>.mp4)"))]
    out: Option<PathBuf>,
    #[arg(short, long, value_name = "SECS", help = ictl_l10n::tr!("录制时长（秒，正数）；不指定则持续录制直到按 Ctrl-C", "Recording duration in seconds (positive number); omit to record until Ctrl-C"))]
    duration: Option<f64>,
}

#[derive(Args)]
pub(crate) struct TaskArgs {
    #[arg(long, global = true, value_name = "URL", env = ictl_protocol::env::URL, help = ictl_l10n::tr!("手机接在另一台机器上：那台机器的控制台地址，比如 https://192.168.1.5:8200；登录令牌放在 IPHONE_CONTROL_VIEWER_TOKEN 里（task finish 用任务口令）", "The phone is on another machine: that machine's viewer, such as https://192.168.1.5:8200; the login token goes in IPHONE_CONTROL_VIEWER_TOKEN (task finish uses the task's token)"))]
    pub(crate) url: Option<String>,
    #[arg(long, global = true, value_name = "PEM", env = ictl_protocol::env::CA, help = ictl_l10n::tr!("--url 是本机生成的自签证书时，信任这张证书（那台机器上的 viewer-tls/cert.pem）", "With --url and a self-signed certificate made there: trust it (viewer-tls/cert.pem on that machine)"))]
    pub(crate) ca: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) action: task::TaskAction,
}

#[derive(Args)]
struct CompletionsArgs {
    #[arg(value_enum, help = ictl_l10n::tr!("要生成补全脚本的 shell", "Shell to generate completions for"))]
    shell: completions::Shell,
}

#[derive(Args)]
struct UpdateArgs {
    #[arg(short, long, help = ictl_l10n::tr!("不询问，直接升级（脚本里或没有终端时用）", "Upgrade without asking (for scripts, or without a terminal)"))]
    yes: bool,
    #[command(subcommand)]
    action: Option<UpdateAction>,
}

#[derive(Args)]
struct StatusArgs {
    #[arg(long, help = ictl_l10n::tr!("所有实例，各一行", "Every instance, one line each"))]
    all: bool,
}

#[derive(Args)]
struct DiagnoseArgs {
    #[arg(short, long, value_name = "FILE", help = ictl_l10n::tr!("输出路径（默认 ./iphone-control-diagnose-YYYYMMDD-HHMMSS.tar.gz）", "Output archive path (default: ./iphone-control-diagnose-YYYYMMDD-HHMMSS.tar.gz)"))]
    output: Option<PathBuf>,
}

#[derive(Args)]
struct SetupArgs {
    #[arg(help = ictl_l10n::tr!("重新设置：全部重走，或只改其中一项", "Set up again: all of it, or one part"))]
    #[arg(long)]
    reconfigure: bool,
}

#[derive(Args)]
struct PairArgs {
    #[arg(long, value_name = "DEVICE", help = ictl_l10n::tr!("目标设备的 UDID 或设备名；不给时按 IPHONE_UDID、守护进程当前设备、唯一 USB 设备的顺序选择", "Target device UDID or name; defaults to IPHONE_UDID, the daemon's current device, or the sole USB device"))]
    device: Option<String>,
    #[arg(long, help = ictl_l10n::tr!("等待用户在手机上点「信任」（默认 300 秒）", "Wait until “Trust” is confirmed on the phone (default: 300 s)"))]
    wait: bool,
    #[arg(long, value_name = "SECS", requires = "wait", value_parser = clap::value_parser!(u64).range(1..), help = ictl_l10n::tr!("配合 --wait 的超时时间（秒，默认 300）", "Timeout in seconds when using --wait (default: 300)"))]
    timeout: Option<u64>,
}

#[derive(Args)]
struct ResignArgs {
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct UnlockResetArgs {
    #[arg(help = ictl_l10n::tr!("哪台设备的 UDID（iphone-control devices 列出；只收 UDID，不收设备名：名字会变）；不给就是守护进程正在控制的那台", "The UDID of the device (listed by iphone-control devices; a UDID only, not a name: names change); defaults to the one the daemon controls"))]
    #[arg(long, value_name = "UDID")]
    device: Option<String>,
}

#[derive(Args)]
struct SelectArgs {
    #[arg(help = ictl_l10n::tr!("UDID、设备名或 auto", "UDID, device name or auto"))]
    device: String,
}

#[derive(Args)]
struct InstallAppArgs {
    #[arg(value_name = "PATH", help = ictl_l10n::tr!("已签名的 .ipa 文件或 .app 目录路径（相对路径按当前目录解析）", "Path to an already-signed .ipa file or .app bundle (relative paths resolve against the current directory)"))]
    path: PathBuf,
}

#[derive(Args)]
struct WdaBridgeArgs {
    #[arg(long, default_value_t = 8100)]
    port: u16,
}

#[derive(Args)]
struct NotifyTestArgs {
    #[arg(help = ictl_l10n::tr!("resign / session / pin / pin-recovered / unlock / offline / online / cert / daemon / task-waiting / call-paused / auth-required；不给就全发", "resign / session / pin / pin-recovered / unlock / offline / online / cert / daemon / task-waiting / call-paused / auth-required; all if not given"))]
    event: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = ictl_l10n::tr!("生成 Bash、Zsh 或 Fish 补全脚本到标准输出（不读取设置或连接设备）", "Generate Bash, Zsh or Fish completions on stdout (without loading settings or connecting to devices)"))]
    #[command(after_help = ictl_l10n::tr!("用法示例：iphone-control completions bash > iphone-control.bash\n通过 IPHONE_CONTROL_LANG=en 或 zh 选择补全说明的语言。升级后重新生成脚本。", "Example: iphone-control completions bash > iphone-control.bash\nSet IPHONE_CONTROL_LANG=en or zh to choose completion descriptions. Regenerate after upgrading."))]
    Completions(CompletionsArgs),
    #[command(about = ictl_l10n::tr!("检查主机软件版本，有新版时升级", "Check for a new host software release and install it if available"))]
    Update(UpdateArgs),
    #[command(about = ictl_l10n::tr!("常驻守护进程（安装时装成用户服务：macOS 是 launchd，Linux 是 systemd，Windows 是任务计划程序；也可以手动启动）", "The long-running daemon (installed as a user service: launchd on macOS, systemd on Linux, Task Scheduler on Windows; can also be started by hand)"))]
    Daemon,
    #[command(about = ictl_l10n::tr!("MCP stdio 服务（由 agent 拉起）。--url（或 IPHONE_CONTROL_URL）时转接另一台机器的控制台 /mcp：给只能填命令的 MCP 客户端用", "MCP stdio server (started by the agent). With --url (or IPHONE_CONTROL_URL), a bridge to another machine's viewer /mcp, for MCP clients that only start a command"))]
    Mcp(McpArgs),
    #[command(about = ictl_l10n::tr!("打印把 MCP 注册到 Claude Code 的命令", "Print the command that registers the MCP server with Claude Code"))]
    McpConfig,
    #[command(about = ictl_l10n::tr!("守护进程和设备状态、最近的日志", "Daemon and device state, recent log"))]
    Status(StatusArgs),
    #[command(about = ictl_l10n::tr!("命名实例（一台设备一个守护进程）：add / list / remove", "Named instances (one daemon per device): add / list / remove"))]
    Instance {
        #[command(subcommand)]
        action: instance_cmd::InstanceAction,
    },
    #[command(about = ictl_l10n::tr!("逐层诊断，每项失败都给出修复办法（默认隐去设备 ID、网络地址等隐私信息；加 --raw 显示原文，加 --json 输出结构化 JSON）", "Layer-by-layer health check with a fix for each failure (redacts device IDs and network addresses by default; pass --raw for full output, --json for structured JSON)"))]
    Doctor(DoctorArgs),
    #[command(about = ictl_l10n::tr!("收集脱敏后的诊断包（.tar.gz），包含 doctor 报告、守护进程日志尾部和脱敏配置，可直接附在 issue 中排障；绝不含截图、密码或令牌", "Collect a redacted diagnostic bundle (.tar.gz) with doctor output, daemon log tails, and sanitized config for troubleshooting; never includes screenshots, passcodes, or tokens"))]
    Diagnose(DiagnoseArgs),
    #[command(about = ictl_l10n::tr!("设置引导：语言、代理、后台服务、配对、开发者模式、Apple ID、安装 WDA、自动解锁、通知、注册 MCP（可重复运行，做过的步骤跳过）", "Guided setup: language, proxy, background service, pairing, Developer Mode, Apple ID, WDA, auto-unlock, notifications, MCP registration (safe to re-run; done steps are skipped)"))]
    Setup(SetupArgs),
    #[command(about = ictl_l10n::tr!("非交互式发起 USB 配对（已配对则直接成功；配合 --wait 等待手机确认「信任」）", "Trigger USB pairing non-interactively (succeeds immediately if already paired; pass --wait to wait for “Trust” on the phone)"))]
    Pair(PairArgs),
    #[command(about = ictl_l10n::tr!("后台服务（macOS 是 launchd，Linux 是 systemd 用户服务，Windows 是任务计划程序）：install / uninstall / start / stop / restart / status", "The background service (launchd on macOS, a systemd user service on Linux, Task Scheduler on Windows): install / uninstall / start / stop / restart / status"))]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    #[command(about = ictl_l10n::tr!("登录 Apple ID（密码和双重认证验证码只在这里输入）", "Sign in to the Apple ID (the password and two-factor code are only entered here)"))]
    Login(LoginArgs),
    #[command(about = ictl_l10n::tr!("立即签名并安装 WDA", "Sign and install WDA now"))]
    Sign,
    #[command(about = ictl_l10n::tr!("检查描述文件，快过期就重签；--force 立即重签", "Check the provisioning profile and re-sign if it expires soon; --force re-signs now"))]
    Resign(ResignArgs),
    #[command(about = ictl_l10n::tr!("设置/删除锁屏密码（自动解锁，默认关闭）", "Set or remove the passcode (auto-unlock, off by default)"))]
    Passcode {
        #[command(subcommand)]
        action: PasscodeAction,
    },
    #[command(about = ictl_l10n::tr!("解除一台设备的自动解锁停用（输错或中途出错后停用，只停用出错的那台）。只删停用标记，不核对密码：先确认保存的密码对，必要时 passcode set 重设", "Re-enable auto-unlock for one device after it was disabled there (by a wrong passcode or an error midway; only that device is disabled). Only removes the flag, doesn't check the passcode: make sure the saved one is right first, or set it again with passcode set"))]
    UnlockReset(UnlockResetArgs),
    #[command(about = ictl_l10n::tr!("列出经 USB 或 Wi-Fi 连接的设备，标出正在控制哪台", "List devices connected over USB or Wi-Fi and mark the one being controlled"))]
    Devices,
    #[command(about = ictl_l10n::tr!("查看或设置已配对设备的 Wi-Fi 控制", "List or configure Wi-Fi control for paired devices"))]
    Wifi {
        #[command(subcommand)]
        action: Option<WifiAction>,
    },
    #[command(about = ictl_l10n::tr!("改为控制另一台设备，重启后还记得；auto 改回自动选（正在控制的那台断开才换）", "Control another device, remembered across restarts; auto goes back to automatic (switches only when the controlled one disconnects)"))]
    Select(SelectArgs),
    #[command(about = ictl_l10n::tr!("查询屏幕指定坐标 (x, y) 处最上层的界面元素（原生模式走单次 hit-test，无需整树遍历）", "Query the topmost UI element at screen point (x, y) in points (single native hit-test RPC on iOS 27+, no full tree walk)"))]
    ElementAt(ElementAtArgs),
    #[command(about = ictl_l10n::tr!("安装已签名的 .ipa 或 .app 到当前控制的设备（仅安装、不负责签名，无需登录 Apple ID）", "Install an already-signed .ipa or .app onto the controlled device (installs only, does not sign; no Apple ID login needed)"))]
    InstallApp(InstallAppArgs),
    #[command(about = ictl_l10n::tr!("经 AFC 从当前控制设备的 Media 目录拉取文件到本机（单文件 ≤ 256 MiB，校验 SHA-256，支持 USB 与 Wi-Fi）", "Pull a file from the controlled device's Media directory over AFC (up to 256 MiB, SHA-256 verified, USB and Wi-Fi)"))]
    Pull(PullArgs),
    #[command(about = ictl_l10n::tr!("经 AFC 将本机普通文件推送到当前控制设备的白名单 Media 目录（/Downloads/、/PublicStaging/、/DCIM/、/Books/、/Documents/、/Recordings/）", "Push a local regular file to an allowlisted Media directory on the controlled device over AFC (/Downloads/, /PublicStaging/, /DCIM/, /Books/, /Documents/, /Recordings/)"))]
    Push(PushArgs),
    #[command(about = ictl_l10n::tr!("显式把 WDA 桥接到 127.0.0.1 供外部工具使用（默认不监听任何端口）", "Explicitly expose WDA on 127.0.0.1 for other tools (by default no port is opened)"))]
    WdaBridge(WdaBridgeArgs),
    #[command(about = ictl_l10n::tr!("浏览器里的控制台：实时画面上直接操作手机、看设备状态，把任务交给本机的 Claude Code 或 Codex 执行。默认只开在 127.0.0.1（--lan 也对局域网开放，走 HTTPS），要用令牌登录（iphone-control viewer token），操作都经守护进程（不开控制台时不监听任何端口）", "Control page in a browser: act on the live screen, see the device's state, and hand tasks to a local Claude Code or Codex. Serves 127.0.0.1 by default (--lan opens it to the local network too, over HTTPS), behind a login token (iphone-control viewer token); every action goes through the daemon (without the viewer no port is opened)"))]
    Viewer(ViewerArgs),
    #[command(about = ictl_l10n::tr!("录制手机实时画面为标准 fMP4（HEVC，无需 ffmpeg；需 iOS 27 及以上原生流），按 Ctrl-C 或到达 --duration 时干净收尾保存", "Record the phone's live screen to a standard fMP4 (HEVC, no ffmpeg needed; requires iOS 27+ native stream), finishing cleanly on Ctrl-C or --duration"))]
    Record(RecordArgs),
    #[command(about = ictl_l10n::tr!("AI 任务：在任务里运行外部 agent（task run），查看、暂停、接管、停止、确认任务", "AI tasks: run an external agent in a task (task run); list, pause, take over, stop and confirm tasks"))]
    Task(TaskArgs),
    #[command(about = ictl_l10n::tr!("真机诊断（开发用，要用 `--features debug-cmds` 编译）。`wda`/`e2e`/`hid` 会和守护进程抢 XCTest、HID，先停掉守护进程", "Real-device diagnostics (for development, build with `--features debug-cmds`). `wda`/`e2e`/`hid` compete with the daemon for XCTest and HID, so stop the daemon first"))]
    #[cfg(feature = "debug-cmds")]
    #[command(hide = true)]
    Debug(debug::DebugArgs),
    #[command(about = ictl_l10n::tr!("按已配置的渠道发测试通知：每类事件各一条（标题带「[测试]」），或只发指定的一类", "Send test notifications over the configured channels: one per event type (title starts with “[test]”), or only the given one"))]
    NotifyTest(NotifyTestArgs),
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
    /// What the service's scheduled task runs: the daemon or the viewer, started again when it fails
    #[cfg(windows)]
    #[command(hide = true)]
    Run {
        what: String,
    },
}

#[derive(Subcommand)]
enum WifiAction {
    #[command(about = ictl_l10n::tr!("经 USB 为这台设备打开 Wi-Fi 控制", "Enable Wi-Fi control for this device over USB"))]
    On { udid: Option<String> },
    #[command(about = ictl_l10n::tr!("关闭 Wi-Fi 控制（离线设备可用 UDID 指定）", "Disable Wi-Fi control (use the UDID for an offline device)"))]
    Off { udid: Option<String> },
    #[command(about = ictl_l10n::tr!("查看打开了 Wi-Fi 控制的设备和当前连接", "List enabled devices and their current connection"))]
    List,
}

impl WifiAction {
    fn request(action: Option<Self>) -> Request {
        match action {
            Some(Self::On { udid }) => Request::Wifi { udid, on: true },
            Some(Self::Off { udid }) => Request::Wifi { udid, on: false },
            Some(Self::List) | None => Request::WifiList,
        }
    }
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
    #[cfg_attr(unix, command(about = ictl_l10n::tr!("装成登录后自动启动的服务并启动；会记下当前终端的 PATH（找 claude、codex 用），PATH 变了再装一次", "Set up the service that starts at login and start it; it keeps this shell's PATH (to find claude and codex), so install again if that changes")))]
    #[cfg_attr(windows, command(about = ictl_l10n::tr!("装成登录后自动启动的服务并启动；用你的用户 PATH 找 claude、codex", "Set up the service that starts at login and start it; it finds claude and codex on your user's PATH")))]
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

/// Heap-allocates a subcommand future inside its own non-inlined stack frame so debug builds
/// do not reserve stack space for every sibling subcommand's future in `main`/`run`/`debug::run`.
#[inline(never)]
pub(crate) fn boxed_future<'a, F, Fut>(
    make: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + 'a>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>> + 'a,
{
    Box::pin(make())
}

fn main() -> anyhow::Result<()> {
    // 静态补全必须在读含密钥的设置、创建线程和维护锁之前返回。
    if completions::requested(std::env::args_os().skip(1)) {
        let cli = Cli::parse();
        if let Some(Command::Completions(CompletionsArgs { shell })) = cli.command {
            return completions::write(shell, &mut std::io::stdout().lock());
        }
    }
    // 设置文件先读进环境（命令行上已设的优先），要在启动任何线程之前：语言、代理、通知等对所有命令都生效。
    // 命名实例再叠上它自己的登记（instances/<名字>.env）。只连本机的 MCP 服务（`mcp --local`，控制台给它的 agent 起的
    // `mcp --task-token-file`）不读连别处用的地址和实例名：读了会连到别处，或者和这个参数冲突、服务起不来
    let named = envfile::load_into_process(&invocation(std::env::args_os().skip(1)))?;
    // 依赖树里 rustls 的 ring 和 aws-lc-rs 都开着，不装默认 provider 的话第一个 HTTPS 请求就 panic；
    // rustls 0.23.48 起因不支持后量子算法废弃了 ring::default_provider，这里有意沿用 ring（见 Cargo.toml）
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    // Parse CLI and restore SIGPIPE before spawning any Tokio worker threads (also matches restore_sigpipe's SAFETY).
    if prints_and_exits(cli.command.as_ref()) {
        restore_sigpipe();
    }
    build_runtime(cli.command.as_ref())?.block_on(boxed_future(|| run(cli, named)))
}

/// Sizes the Tokio runtime to the subcommand instead of spawning one worker thread per CPU core on every invocation.
fn build_runtime(command: Option<&Command>) -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = match command {
        Some(Command::Daemon | Command::WdaBridge(_)) => {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(2);
            b
        }
        #[cfg(feature = "debug-cmds")]
        Some(Command::Debug(_)) => {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(2);
            b
        }
        Some(Command::Viewer(ViewerArgs { action: None, .. })) => {
            let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(workers);
            b
        }
        // MCP stdio/bridge and one-shot CLI commands run cleanly on a single runtime thread (+ on-demand blocking pool).
        _ => tokio::runtime::Builder::new_current_thread(),
    };
    builder.enable_all().build()
}

/// What decides which settings are read, off the raw arguments before clap (which caches the language, known only
/// once the settings are loaded): the root options `--instance`, `--socket`, `--data-dir` (either form), and `mcp
/// --local` or `--task-token-file` (or `=FILE`). Not taken for an argument of another command that happens to read the
/// same (a prompt of `task run`), and arguments that aren't UTF-8 are read too
fn invocation(args: impl IntoIterator<Item = std::ffi::OsString>) -> ictl_protocol::instance::Invocation {
    let mut inv = ictl_protocol::instance::Invocation::default();
    let mut args = args.into_iter();
    let mut command = None;
    while let Some(arg) = args.next() {
        let b = arg.as_encoded_bytes();
        let (name, value) = match b.iter().position(|c| *c == b'=') {
            Some(i) if b.starts_with(b"--") => {
                // SAFETY: `b` comes from `OsStr::as_encoded_bytes()` and `b[i] == b'='` is an ASCII byte boundary,
                // so the suffix `&b[i + 1..]` is guaranteed to be a valid encoded `OsStr` on every platform.
                let val = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&b[i + 1..]) }.to_os_string();
                (&b[..i], Some(val))
            }
            _ => (b, None),
        };
        let slot = match name {
            b"--instance" => 0,
            b"--socket" => 1,
            b"--data-dir" => 2,
            _ => {
                command = Some(arg);
                break;
            }
        };
        let Some(v) = value.or_else(|| args.next()) else { break };
        match slot {
            0 => inv.instance = Some(v.to_string_lossy().into_owned()),
            1 => inv.socket = Some(v.into()),
            _ => inv.data_dir = Some(v.into()),
        }
    }
    inv.supervisor = command.as_ref().is_some_and(|c| c == "service") && args.next().is_some_and(|a| a == "run");
    inv.service = inv.supervisor || command.as_ref().is_some_and(|c| c == "daemon" || c == "viewer");
    if command.is_none_or(|c| c != "mcp") {
        return inv;
    }
    while let Some(arg) = args.next() {
        if arg == "--local" || arg == "--task-token-file" || arg.as_encoded_bytes().starts_with(b"--task-token-file=") {
            inv.local = true;
            break;
        }
        if arg == "--" {
            break;
        }
        // an option's value isn't an option (`--ca --task-token-file` is a certificate of that name)
        if arg == "--url" || arg == "--ca" || arg == "--mode" {
            args.next();
        }
    }
    inv
}

/// Whether the subcommand acquires a shared maintenance lease at startup.
/// `Command::Instance` is intentionally excluded because `instance add/remove` must lock `registry.lock` BEFORE
/// `maintenance::shared()` (matching `ictl_update::fleet`'s `registry.lock -> maintenance::exclusive()` order).
fn takes_startup_maintenance_lock(command: Option<&Command>) -> bool {
    // a service's supervisor only starts the program, which takes its own
    #[cfg(windows)]
    if matches!(command, Some(Command::Service { action: ServiceAction::Run { .. } })) {
        return false;
    }
    !matches!(
        command,
        Some(
            Command::Daemon
                | Command::Update(_)
                | Command::McpConfig
                | Command::Mcp(_)
                | Command::Status(_)
                | Command::Diagnose(_)
                | Command::Task(TaskArgs { action: task::TaskAction::Replay(_) | task::TaskAction::Export(_), .. })
                | Command::Instance { .. }
                | Command::Completions(_)
        )
    )
}

/// Commands that ask once, print the result and end; see [`restore_sigpipe`]
fn prints_and_exits(command: Option<&Command>) -> bool {
    matches!(
        command,
        Some(
            Command::Status(_)
                | Command::Doctor(_)
                | Command::Devices
                | Command::Wifi { .. }
                | Command::McpConfig
                | Command::Select(_)
                | Command::ElementAt(_)
                | Command::InstallApp(_)
                | Command::UnlockReset(_)
                | Command::NotifyTest(_)
                | Command::Update(UpdateArgs { action: Some(UpdateAction::Check { .. }), .. })
                | Command::Viewer(ViewerArgs { action: Some(ViewerAction::Token { .. }), .. })
        )
    ) || matches!(command, Some(Command::Task(TaskArgs { action, .. })) if task::prints_and_exits(action))
}

/// Rust starts every program with SIGPIPE ignored, so once the reader of stdout has gone (`iphone-control status |
/// head -1`), the next write is an EPIPE error and `println!` panics on it (exit 101 and a panic message). Commands
/// that only print a result get the usual behaviour back: the reader going away ends the process quietly, like any
/// other command-line tool. Not for the long-running commands (daemon, mcp, viewer, wda-bridge), nor for those
/// that keep talking to the daemon across its restarts (update, service, setup): there a write to a socket or a
/// child's pipe whose other end closed would end the process instead of returning an error it handles
fn restore_sigpipe() {
    // SAFETY: setting a signal's disposition back to its default, before any other thread exists that writes
    // no SIGPIPE on Windows: a closed pipe is a write error there
    #[cfg(unix)]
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

/// `named`: the named instance this command is for ([`envfile::load_into_process`])
async fn run(mut cli: Cli, named: Option<String>) -> anyhow::Result<()> {
    let quiet = matches!(cli.command, Some(Command::Mcp(_)));
    // ICTL_LOG 留空（配置文件里常见的 `ICTL_LOG=`）当作没设；原来空值会生成一个什么都不放行的过滤器
    let filter = env_nonempty(ictl_protocol::env::LOG)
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
    // `instance add/remove` must acquire `registry.lock` before `maintenance::shared()` (same order as `fleet`
    // takes `registry.lock` -> `maintenance::exclusive()`), so `Command::Instance` handles maintenance locking itself.
    let _client = if takes_startup_maintenance_lock(cli.command.as_ref()) {
        Some(ictl_protocol::maintenance::shared()?)
    } else {
        None
    };
    let Some(command) = cli.command.take() else {
        refuse_for_named(named.as_deref(), "instance add")?;
        return boxed_future(|| guide::first_run(&cli)).await;
    };
    match command {
        Command::Completions(CompletionsArgs { shell }) => completions::write(shell, &mut std::io::stdout().lock()),
        // the program and the services of every instance: from the default instance only (its socket is the one
        // checked for tasks), not one named instance's
        Command::Update(_) if named.is_some() => anyhow::bail!(
            "{}",
            ictl_l10n::tr!(
                "升级在默认实例上运行，会一起处理所有实例：去掉 --instance（和 IPHONE_CONTROL_INSTANCE）再运行",
                "An update runs on the default instance and takes every instance through it: run it without --instance (and IPHONE_CONTROL_INSTANCE)"
            )
        ),
        Command::Update(UpdateArgs { action: None, yes }) => {
            boxed_future(|| async { update::upgrade(&cli.socket, update::check(false).await?, yes).await }).await
        }
        Command::Update(UpdateArgs { action: Some(action), .. }) => {
            boxed_future(|| update_command(action, &cli.socket)).await
        }
        Command::Daemon => {
            let mut cfg = ictl_daemon::Config::from_env(&cli.data_dir);
            cfg.socket = cli.socket;
            boxed_future(|| ictl_daemon::run(cfg)).await
        }
        Command::Mcp(McpArgs { url: Some(url), ca, mode, .. }) => {
            boxed_future(|| async move { mcp_bridge::run_with_mode(&url, ca.as_deref(), mode.into()).await }).await
        }
        Command::Mcp(McpArgs { url: None, task_token_file, mode, .. }) => {
            let token = task_token_file.as_deref().map(read_task_token).transpose()?;
            boxed_future(|| {
                ictl_mcp::serve_stdio_with_mode(
                    cli.socket,
                    Some(ictl_protocol::maintenance::shared),
                    token,
                    mode.into(),
                )
            })
            .await
        }
        Command::McpConfig => {
            println!("{}", mcp_config(&cli.socket, named.as_deref())?);
            Ok(())
        }
        Command::Status(StatusArgs { all: false }) => boxed_future(|| status(&cli.socket)).await,
        Command::Status(StatusArgs { all: true }) => {
            boxed_future(|| instance_cmd::run(&cli.socket, named.as_deref(), instance_cmd::InstanceAction::List)).await
        }
        Command::Instance { action } => boxed_future(|| instance_cmd::run(&cli.socket, named.as_deref(), action)).await,
        Command::Doctor(DoctorArgs { raw, json }) => boxed_future(|| doctor_cmd(&cli.socket, raw, json)).await,
        Command::Diagnose(DiagnoseArgs { output }) => {
            boxed_future(|| diagnose::run(&cli.socket, &cli.data_dir, named.as_deref(), output)).await
        }
        // a named instance's setup is its phone's: the guide's other parts (language, proxy, the background service,
        // MCP registration) are the default instance's, and its services are `instance add`'s
        Command::Setup(_) if named.is_some() => {
            boxed_future(|| async {
                let udid = setup::device_setup(&cli).await?;
                guide::offer_wifi(&cli, udid).await
            })
            .await
        }
        Command::Setup(SetupArgs { reconfigure }) => boxed_future(|| guide::setup(&cli, reconfigure)).await,
        Command::Pair(PairArgs { device, wait, timeout }) => {
            boxed_future(|| setup::pair_cmd(&cli, device.as_deref(), wait, timeout)).await
        }
        #[cfg(windows)]
        Command::Service { action: ServiceAction::Run { what } } => service::run_task(named.as_deref(), &what),
        Command::Service { action } => {
            refuse_for_named(named.as_deref(), "instance")?;
            boxed_future(|| service_cmd(&cli.socket, &cli.data_dir, action)).await
        }
        Command::Login(LoginArgs { reprovision_anisette: true, .. }) => {
            boxed_future(|| account::reprovision_anisette(&cli.data_dir)).await
        }
        Command::Login(LoginArgs { confirm_anisette_origin: true, .. }) => {
            boxed_future(|| account::confirm_anisette_origin(&cli.data_dir)).await
        }
        Command::Login(LoginArgs { email, .. }) => boxed_future(|| login(&cli.data_dir, email)).await,
        Command::Sign => boxed_future(|| print_text(&cli.socket, Request::Resign { force: true })).await,
        Command::Resign(ResignArgs { force }) => {
            boxed_future(|| print_text(&cli.socket, Request::Resign { force })).await
        }
        Command::Passcode { action } => boxed_future(|| passcode(&cli.data_dir, &cli.socket, action)).await,
        // the daemon looks the device up among those connected when it gets the request, not from a snapshot here
        Command::UnlockReset(UnlockResetArgs { device }) => {
            boxed_future(|| print_text(&cli.socket, Request::UnlockResetDevice { udid: device })).await
        }
        Command::Devices => boxed_future(|| print_text(&cli.socket, Request::ListDevices { links: true })).await,
        Command::Wifi { action } => boxed_future(|| print_text(&cli.socket, WifiAction::request(action))).await,
        Command::Select(SelectArgs { device }) => {
            boxed_future(|| print_text(&cli.socket, Request::SelectDevice { device, source: Some("cli".into()) })).await
        }
        Command::ElementAt(ElementAtArgs { x, y, json }) => {
            boxed_future(|| async move {
                validate_element_at_coords(x, y)?;
                let resp = client::ask(&cli.socket, Request::ElementAt { x, y }).await?;
                match resp {
                    ictl_protocol::Response::Text { text, data, .. } => {
                        if json {
                            if let Some(d) = data {
                                println!("{}", serde_json::to_string_pretty(&d)?);
                            } else {
                                println!("{}", serde_json::json!({ "type": "element", "element": null, "text": text }));
                            }
                        } else {
                            println!("{text}");
                        }
                        Ok(())
                    }
                    ictl_protocol::Response::Error { message, .. } => bail!("{message}"),
                    ictl_protocol::Response::Image { caption, .. } => {
                        println!("{caption}");
                        Ok(())
                    }
                }
            })
            .await
        }
        Command::InstallApp(InstallAppArgs { path }) => {
            let path = resolve_install_app_path(&path)?;
            boxed_future(|| print_text(&cli.socket, Request::InstallApp { path })).await
        }
        Command::Pull(PullArgs { remote_path, local_dest }) => {
            boxed_future(|| async move {
                interrupt::cleaning_up(afc::pull(&cli.socket, &cli.data_dir, &remote_path, local_dest.as_deref())).await
            })
            .await
        }
        Command::Push(PushArgs { local_src, remote_path }) => {
            boxed_future(|| async move {
                interrupt::cleaning_up(afc::push(&cli.socket, &cli.data_dir, &local_src, &remote_path)).await
            })
            .await
        }
        Command::WdaBridge(WdaBridgeArgs { port }) => {
            boxed_future(|| wda_bridge(&cli.socket, &cli.data_dir, port)).await
        }
        Command::Record(RecordArgs { out, duration }) => boxed_future(|| record::run(&cli.socket, out, duration)).await,
        Command::Viewer(ViewerArgs { port, lan, lan_hosts, tls, tls_cert, tls_key, mcp, action }) => {
            let tls = viewer::tls::Setting { mode: tls, cert: tls_cert, key: tls_key };
            match action {
                Some(ViewerAction::Token { action, new }) => {
                    let at = ViewerAt { port, lan, lan_hosts: &lan_hosts, tls: &tls, mcp, named: named.as_deref() };
                    // the tokens are every instance's
                    viewer_token(&ictl_daemon::Config::from_env(&cli.data_dir).root, &at, action, new)
                }
                None => {
                    boxed_future(|| async move {
                        let signed_in: viewer::SignedInCheck = std::sync::Arc::new(|dir| {
                            let account = client::account_dir(dir);
                            Box::pin(async move { account.selected_email().await.is_ok() })
                        });
                        viewer::run(&cli.socket, &cli.data_dir, port, lan, &lan_hosts, &tls, mcp, signed_in).await
                    })
                    .await
                }
            }
        }
        Command::Task(TaskArgs { url, ca, action }) => {
            boxed_future(|| task::run(&cli.socket, &cli.data_dir, url, ca, action)).await
        }
        #[cfg(feature = "debug-cmds")]
        Command::Debug(args) => {
            boxed_future(|| async move {
                debug::run(&cli.data_dir, env_nonempty(ictl_protocol::env::UDID).as_deref(), args).await
            })
            .await
        }
        Command::NotifyTest(NotifyTestArgs { event }) => {
            boxed_future(|| async move { notify_test(&cli.socket, &cli.data_dir, event.as_deref()).await }).await
        }
    }
}

/// Rejects `NaN`/`inf` CLI coordinates before JSON serialization turns them into `null`.
fn validate_element_at_coords(x: f64, y: f64) -> anyhow::Result<()> {
    if !x.is_finite() || !y.is_finite() {
        bail!("{}", ictl_l10n::tr!("x、y 要是有效的数", "x and y must be valid numbers"));
    }
    Ok(())
}

/// Resolves a CLI `.ipa`/`.app` path to an absolute UTF-8 string for [`Request::InstallApp`], because the daemon
/// usually runs in a different working directory than the invoking shell.
fn resolve_install_app_path(path: &Path) -> anyhow::Result<String> {
    if path.as_os_str().is_empty() {
        bail!("{}", ictl_l10n::tr!("包路径不能为空", "package path cannot be empty"));
    }
    let abs = std::path::absolute(path).with_context(|| {
        ictl_l10n::trf!("解析包路径失败（{}）", "failed to resolve package path ({})", path.display())
    })?;
    let text = abs.to_str().ok_or_else(|| {
        anyhow::anyhow!("{}", ictl_l10n::tr!("包路径包含非 UTF-8 字符", "package path contains invalid UTF-8"))
    })?;
    Ok(text.to_owned())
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
        // a package manager's installation (APT, Homebrew) has no receipt: only the instances' part is left to recover
        UpdateAction::Recover { .. } if !update::receipt_path().exists() => update::recover_fleet().await,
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

/// A named instance's services and first setup are `instance add`'s and `instance remove`'s
/// (docs/dev/multi-instance-plan.md 4.5): the `service` commands and the first-run guide are the default instance's
fn refuse_for_named(named: Option<&str>, instead: &str) -> anyhow::Result<()> {
    match named {
        Some(n) => anyhow::bail!(
            "{}",
            ictl_l10n::trf!(
                "这是默认实例的命令，实例 {} 不用：它的服务和设置用 iphone-control {} 管",
                "This is the default instance's command, not for the instance {}: its services and setup are iphone-control {}'s",
                n,
                instead
            )
        ),
        None => Ok(()),
    }
}

/// MCP 进程由客户端直接拉起本程序：显式带上 socket，免得 Claude Code 的环境里没有 XDG_RUNTIME_DIR 时算出别的位置；
/// 带 --local，设置文件或环境里连别处的地址、别的实例名都不会把它带走。命名实例的服务名是 iphone-<名字>。
/// 语言、开发者工具开关写进注册命令：MCP 客户端不带用户 shell 的环境（也不一定带 LANG）
fn mcp_config(socket: &Path, named: Option<&str>) -> anyhow::Result<String> {
    Ok(mcp_command(&service::stable_exe()?, socket, named))
}

fn mcp_command(exe: &Path, socket: &Path, named: Option<&str>) -> String {
    let lang = format!("-e {}={} ", ictl_l10n::ENV, ictl_l10n::lang().code());
    let dev = if ictl_mcp::dev_tools_enabled() { "-e IPHONE_CONTROL_DEV_TOOLS=1 " } else { "" };
    let server = named.map(|n| format!("iphone-{n}")).unwrap_or_else(|| "iphone".into());
    format!(
        "claude mcp add {server} -s user {lang}{dev}-- {} --socket {} mcp --local",
        shell_quote(&exe.to_string_lossy()),
        shell_quote(&socket.to_string_lossy())
    )
}

/// Formats a `Request::Doctor` daemon reply for text or `--json` output, applying redaction unless `raw == true`.
fn format_doctor_response(resp: protocol::Response, raw: bool, json: bool) -> anyhow::Result<String> {
    match resp {
        protocol::Response::Text { text, data, .. } => {
            if json {
                let mut report = match data {
                    Some(protocol::Data::Doctor(r)) => *r,
                    _ => protocol::DoctorReport::from_legacy_text(&text),
                };
                if !raw {
                    report.redact_with(ictl_ui::redact::redact_report);
                }
                return Ok(serde_json::to_string_pretty(&report)?);
            }
            if raw {
                return Ok(text);
            }
            let (mut redacted, changed) = ictl_ui::redact::redact_report(&text);
            if changed {
                redacted.push('\n');
                redacted.push_str(ictl_l10n::tr!(
                    "ℹ️ 已隐去设备 ID、网络地址等隐私信息（查看完整信息请加 --raw）",
                    "ℹ️ Redacted device IDs and network addresses (pass --raw for full output)"
                ));
            }
            Ok(redacted)
        }
        protocol::Response::Error { message, .. } => {
            let msg = if raw { message } else { ictl_ui::redact::redact_report(&message).0 };
            bail!("{msg}");
        }
        protocol::Response::Image { caption, .. } => {
            let out = if raw { caption } else { ictl_ui::redact::redact_report(&caption).0 };
            Ok(out)
        }
    }
}

async fn doctor_cmd(socket: &Path, raw: bool, json: bool) -> anyhow::Result<()> {
    match client::ask(socket, Request::Doctor).await {
        Ok(resp) => {
            let out = format_doctor_response(resp, raw, json)?;
            println!("{out}");
            Ok(())
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let msg = if raw { msg } else { ictl_ui::redact::redact_report(&msg).0 };
            bail!("{msg}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mcp_command;

    /// The viewer's settings come from the settings file as environment variables (also for the viewer service):
    /// `IPHONE_CONTROL_VIEWER_LAN=1` turns `--lan` on. A plain flag only took true/false, so the service didn't start
    /// `--url` anywhere in `task …`, or from IPHONE_CONTROL_URL (which `task run --url` gives its command), and for
    /// `mcp`
    /// Given a token file, the server works for that task or doesn't start: an empty one isn't "no task"
    #[test]
    fn an_empty_task_token_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let f = dir.join("t.token");
        for (content, ok) in [("", false), (" \n\t", false), ("abc\n", true)] {
            std::fs::write(&f, content).unwrap();
            assert_eq!(super::read_task_token(&f).ok().as_deref(), ok.then_some("abc"), "{content:?}");
        }
        assert!(super::read_task_token(&dir.join("missing")).is_err());
    }

    fn run_isolated_cli_env_case(test_name: &str, envs: &[(&str, &str)]) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--test-threads=1"])
            .env("ICTL_TEST_CLI_ENV_CASE", "1")
            .env_remove(ictl_protocol::env::URL)
            .env_remove(ictl_protocol::env::MODE)
            .env_remove(ictl_protocol::env::DATA_DIR)
            .env_remove(ictl_protocol::env::INSTANCE)
            .env_remove(ictl_protocol::env::INSTANCE_ID)
            .env_remove(ictl_protocol::env::VIEWER_LAN)
            .env_remove(ictl_protocol::env::VIEWER_PORT)
            .env_remove(ictl_protocol::env::VIEWER_LAN_HOSTS)
            .env_remove(ictl_protocol::env::VIEWER_TLS)
            .env_remove(ictl_protocol::env::VIEWER_TLS_CERT)
            .env_remove(ictl_protocol::env::VIEWER_TLS_KEY)
            .env_remove(ictl_protocol::env::VIEWER_MCP)
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME");
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{test_name} failed with envs={envs:?}:\nstdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("running 1 test") && stdout.contains("1 passed; 0 failed"),
            "{test_name} did not run exactly 1 passing test with envs={envs:?}:\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    #[test]
    fn the_remote_viewer_from_a_flag_or_the_environment() {
        use clap::Parser;
        let task = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Task(super::TaskArgs { url, .. })) => url,
            _ => panic!("not task"),
        };
        let mcp = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Mcp(super::McpArgs { url, .. })) => url,
            _ => panic!("not mcp"),
        };
        if std::env::var_os("ICTL_TEST_CLI_ENV_CASE").is_none() {
            run_isolated_cli_env_case("tests::the_remote_viewer_from_a_flag_or_the_environment", &[]);
            run_isolated_cli_env_case(
                "tests::the_remote_viewer_from_a_flag_or_the_environment",
                &[(ictl_protocol::env::URL, "https://b:2")],
            );
            return;
        }
        if std::env::var_os(ictl_protocol::env::URL).is_none() {
            assert_eq!(task(&["i", "task", "pause", "abc"]), None);
            assert_eq!(mcp(&["i", "mcp"]), None, "the local stdio server, as before");
            assert_eq!(task(&["i", "task", "--url", "https://a:1", "pause", "abc"]).as_deref(), Some("https://a:1"));
            assert_eq!(task(&["i", "task", "approve", "abc", "--url", "https://a:1"]).as_deref(), Some("https://a:1"));
            assert_eq!(mcp(&["i", "mcp", "--url", "https://a:1"]).as_deref(), Some("https://a:1"));
            // the token file is for the local server only: never silently dropped for a bridge
            let both = ["i", "mcp", "--url", "https://a:1", "--task-token-file", "/x/t.token"];
            assert!(super::Cli::try_parse_from(both).is_err());
            assert!(super::Cli::try_parse_from(["i", "mcp", "--task-token-file", "/x/t.token"]).is_ok());
        } else {
            assert!(
                super::Cli::try_parse_from(["i", "mcp", "--task-token-file", "/x/t.token"]).is_err(),
                "nor for one from the environment"
            );
            assert_eq!(task(&["i", "task", "finish", "done"]).as_deref(), Some("https://b:2"));
            assert_eq!(mcp(&["i", "mcp"]).as_deref(), Some("https://b:2"));
        }
    }

    #[test]
    fn viewer_settings_from_the_environment() {
        use clap::Parser;
        if std::env::var_os("ICTL_TEST_CLI_ENV_CASE").is_none() {
            let base =
                [(ictl_protocol::env::VIEWER_PORT, "8202"), (ictl_protocol::env::VIEWER_LAN_HOSTS, "nas.example,nas2")];
            for v in ["1", "yes", "on", "true", "0", "no", "off", "false"] {
                run_isolated_cli_env_case(
                    "tests::viewer_settings_from_the_environment",
                    &[base[0], base[1], (ictl_protocol::env::VIEWER_LAN, v)],
                );
            }
            run_isolated_cli_env_case("tests::viewer_settings_from_the_environment", &base);
            return;
        }
        let lan_env = std::env::var(ictl_protocol::env::VIEWER_LAN).ok();
        let want_lan = matches!(lan_env.as_deref(), Some("1" | "yes" | "on" | "true"));
        match super::Cli::try_parse_from(["iphone-control", "viewer"]).map(|c| c.command) {
            Ok(Some(super::Command::Viewer(super::ViewerArgs { port, lan, lan_hosts, action: None, .. }))) => {
                assert_eq!((port, lan, lan_hosts), (8202, want_lan, vec!["nas.example".to_owned(), "nas2".to_owned()]));
            }
            other => panic!("{lan_env:?}: {:?}", other.err()),
        }
    }

    #[test]
    fn blank_viewer_settings_are_unset_before_cli_parse() {
        use clap::Parser;
        use ictl_protocol::env;
        if std::env::var_os("ICTL_TEST_CLI_ENV_CASE").is_none() {
            let xdg = tempfile::tempdir().unwrap();
            let xdg_str = xdg.path().to_str().unwrap();
            run_isolated_cli_env_case(
                "tests::blank_viewer_settings_are_unset_before_cli_parse",
                &[
                    ("XDG_CONFIG_HOME", xdg_str),
                    (env::VIEWER_PORT, ""),
                    (env::VIEWER_LAN, "  "),
                    (env::VIEWER_LAN_HOSTS, ""),
                    (env::VIEWER_TLS, ""),
                    (env::VIEWER_TLS_CERT, ""),
                    (env::VIEWER_TLS_KEY, ""),
                    (env::VIEWER_MCP, ""),
                ],
            );
            run_isolated_cli_env_case(
                "tests::blank_viewer_settings_are_unset_before_cli_parse",
                &[
                    ("XDG_CONFIG_HOME", xdg_str),
                    (env::VIEWER_PORT, "8300"),
                    (env::VIEWER_LAN, "  "),
                    (env::VIEWER_LAN_HOSTS, ""),
                    (env::VIEWER_TLS, ""),
                    (env::VIEWER_TLS_CERT, ""),
                    (env::VIEWER_TLS_KEY, ""),
                    (env::VIEWER_MCP, ""),
                ],
            );
            return;
        }
        let want_port: u16 =
            std::env::var(env::VIEWER_PORT).ok().filter(|v| !v.trim().is_empty()).map_or(8200, |v| v.parse().unwrap());
        super::envfile::load_into_process(&super::invocation(["viewer"].into_iter().map(std::ffi::OsString::from)))
            .unwrap();
        match super::Cli::try_parse_from(["iphone-control", "viewer"]).map(|c| c.command) {
            Ok(Some(super::Command::Viewer(super::ViewerArgs { port, lan, mcp, tls_cert, .. }))) => {
                assert_eq!(port, want_port);
                assert!(!lan);
                assert!(mcp);
                assert!(tls_cert.is_none());
            }
            other => panic!("unexpected viewer parse result: {:?}", other.err()),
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
        for args in [
            &["status"][..],
            &["doctor"],
            &["doctor", "--json"],
            &["devices"],
            &["element-at", "100", "200"],
            &["element-at", "100", "200", "--json"],
            &["install-app", "app.ipa"],
            &["mcp-config"],
            &["update", "check", "--json"],
            &["viewer", "token"],
            &["viewer", "token", "--new"],
            &["viewer", "token", "list"],
            &["viewer", "token", "show", "owner"],
            &["viewer", "token", "add", "tv", "--read-only"],
            &["viewer", "token", "remove", "tv"],
        ] {
            assert!(prints(args), "{args:?}");
        }
        for args in [
            &["daemon"][..],
            &["mcp"],
            &["viewer"],
            &["viewer", "--lan"],
            &["wda-bridge"],
            &["update"],
            &["update", "apply"],
            &["service", "restart"],
            &["setup"],
            &["pair"],
            &["diagnose"],
            &[],
        ] {
            assert!(!prints(args), "{args:?}");
        }
        assert!(super::validate_element_at_coords(0.0, 200.5).is_ok());
        for (x, y) in [(f64::NAN, 10.0), (10.0, f64::INFINITY), (f64::NEG_INFINITY, 0.0)] {
            assert!(super::validate_element_at_coords(x, y).is_err(), "({x}, {y}) must fail");
        }
    }

    #[test]
    fn install_app_cli_parses_path_and_resolves_relative_paths() {
        use super::{Cli, Command, resolve_install_app_path, takes_startup_maintenance_lock};
        use clap::Parser;
        use std::time::Duration;

        let cli = Cli::try_parse_from(["iphone-control", "install-app", "./build/MyApp.ipa"]).unwrap();
        assert!(takes_startup_maintenance_lock(cli.command.as_ref()));
        let Some(Command::InstallApp(super::InstallAppArgs { path })) = cli.command else {
            panic!("expected install-app");
        };
        assert_eq!(path, Path::new("./build/MyApp.ipa"));

        assert!(Cli::try_parse_from(["iphone-control", "install-app"]).is_err());
        assert!(Cli::try_parse_from(["iphone-control", "install-app", "a.ipa", "b.ipa"]).is_err());

        assert!(resolve_install_app_path(Path::new("")).is_err());

        let resolved = resolve_install_app_path(&path).unwrap();
        let expected = std::path::absolute(std::env::current_dir().unwrap().join("build/MyApp.ipa")).unwrap();
        assert_eq!(Path::new(&resolved), expected.as_path());
        assert!(Path::new(&resolved).is_absolute());

        let abs_missing = std::env::temp_dir().join("ictl-nonexistent-signed-app.ipa");
        assert_eq!(Path::new(&resolve_install_app_path(&abs_missing).unwrap()), abs_missing.as_path());

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let bad = Path::new(OsStr::from_bytes(b"/tmp/bad-\xff.ipa"));
            assert!(resolve_install_app_path(bad).is_err());
        }

        let req = crate::Request::InstallApp { path: resolved };
        assert_eq!(req.client_timeout(Duration::from_secs(180)), Duration::from_secs(21 * 60));
    }

    #[test]
    fn wifi_cli_passes_the_target_to_the_daemon_even_when_offline() {
        use super::{Cli, Command, WifiAction};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(std::iter::once("iphone-control").chain(args.iter().copied())).unwrap();
            let Some(Command::Wifi { action }) = cli.command else { panic!("expected wifi") };
            WifiAction::request(action)
        };
        for args in [&["wifi"][..], &["wifi", "list"]] {
            assert!(matches!(parse(args), crate::Request::WifiList));
        }
        assert!(matches!(parse(&["wifi", "on"]), crate::Request::Wifi { on: true, udid: None }));
        assert!(
            matches!(parse(&["wifi","off","offline-id"]), crate::Request::Wifi { on: false, udid: Some(id) } if id == "offline-id")
        );
        assert!(Cli::try_parse_from(["iphone-control", "wifi", "off", "one", "two"]).is_err());
    }

    #[test]
    fn pair_cli_parses_device_wait_and_timeout_flags() {
        use super::{Cli, Command, PairArgs, takes_startup_maintenance_lock};
        use clap::Parser;

        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(std::iter::once("iphone-control").chain(args.iter().copied())).unwrap();
            assert!(takes_startup_maintenance_lock(cli.command.as_ref()));
            match cli.command {
                Some(Command::Pair(PairArgs { device, wait, timeout })) => (device, wait, timeout),
                _ => panic!("expected pair"),
            }
        };
        assert_eq!(parse(&["pair"]), (None, false, None));
        assert_eq!(parse(&["pair", "--wait"]), (None, true, None));
        assert_eq!(
            parse(&["pair", "--device", "00008130-TEST", "--wait", "--timeout", "60"]),
            (Some("00008130-TEST".into()), true, Some(60))
        );
        assert!(Cli::try_parse_from(["iphone-control", "pair", "--timeout", "60"]).is_err());
        assert!(Cli::try_parse_from(["iphone-control", "pair", "--wait", "--timeout", "0"]).is_err());
    }

    #[cfg(feature = "debug-cmds")]
    #[test]
    fn wifi_probe_requires_an_explicit_device_and_link_for_active_checks() {
        use super::Cli;
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["iphone-control", "debug", "wifi"].into_iter().chain(args.iter().copied())).is_ok()
        };
        assert!(parse(&["--watch-secs", "10"]));
        assert!(!parse(&["--link", "wifi"]));
        assert!(!parse(&["--udid", "phone", "--device-mtu"]));
        assert!(parse(&["--udid", "phone", "--link", "wifi", "--device-mtu", "--mount-ddi", "/tmp/restore"]));
        assert!(!parse(&["--udid", "phone", "--link", "wifi", "--tap", "10"]));
    }

    #[test]
    fn update_accepts_no_subcommand_and_preserves_read_only_check() {
        use super::{Cli, Command, UpdateAction, UpdateArgs};
        use clap::Parser;

        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        assert!(matches!(
            parse(&["iphone-control", "update"]),
            Some(Command::Update(UpdateArgs { action: None, yes: false }))
        ));
        assert!(matches!(
            parse(&["iphone-control", "update", "-y"]),
            Some(Command::Update(UpdateArgs { action: None, yes: true }))
        ));
        assert!(matches!(
            parse(&["iphone-control", "update", "check", "--json"]),
            Some(Command::Update(UpdateArgs { action: Some(UpdateAction::Check { json: true }), .. }))
        ));
        assert!(Cli::try_parse_from(["iphone-control", "update", "rollback"]).is_err(), "rollback was removed");
    }

    /// 注册命令始终带上当前语言（MCP 客户端不带用户 shell 的环境，也不一定带 LANG）
    #[test]
    fn mcp_config_carries_english() {
        let cmd = |l| with_lang(l, || mcp_command(Path::new("/b/iphone-control"), Path::new("/s"), None));
        assert_eq!(
            cmd(Lang::Zh),
            "claude mcp add iphone -s user -e IPHONE_CONTROL_LANG=zh -- /b/iphone-control --socket /s mcp --local"
        );
        assert_eq!(
            cmd(Lang::En),
            "claude mcp add iphone -s user -e IPHONE_CONTROL_LANG=en -- /b/iphone-control --socket /s mcp --local"
        );
        let named = with_lang(Lang::Zh, || mcp_command(Path::new("/b/i"), Path::new("/run/ipad.sock"), Some("ipad")));
        assert_eq!(
            named,
            "claude mcp add iphone-ipad -s user -e IPHONE_CONTROL_LANG=zh -- /b/i --socket /run/ipad.sock mcp --local"
        );
    }

    /// `mcp`'s own `--local` or token file, in either form, after any root options; not a prompt that reads the
    /// same, and an argument that isn't UTF-8 doesn't stop it
    #[cfg(unix)]
    #[test]
    fn local_mcp_is_found_only_for_mcp() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let found = |args: &[&str]| super::invocation(args.iter().map(OsString::from)).local;
        assert!(found(&["mcp", "--task-token-file", "/t"]));
        assert!(found(&["mcp", "--task-token-file=/t"]));
        assert!(found(&["mcp", "--local"]));
        assert!(found(&["--socket", "/s.sock", "--data-dir=/d", "mcp", "--task-token-file", "/t"]));
        assert!(found(&["--instance", "ipad", "--socket=/s", "mcp", "--local"]));
        assert!(!found(&["mcp"]));
        assert!(!found(&["task", "run", "--", "echo", "--task-token-file"]), "another command's argument");
        assert!(!found(&["--socket", "mcp", "status", "--local"]), "a root option's value isn't the command");
        assert!(!found(&["mcp", "--ca", "--task-token-file"]), "an option's value");
        let odd =
            vec![OsString::from("mcp"), OsString::from_vec(vec![0xff, 0xfe]), OsString::from("--task-token-file=/t")];
        assert!(super::invocation(odd).local);
    }

    /// `--socket=` and `--data-dir=` preserve non-UTF-8 Unix path bytes losslessly (no `from_utf8_lossy` U+FFFD).
    #[cfg(unix)]
    #[test]
    fn socket_and_data_dir_equals_preserve_non_utf8_bytes_losslessly() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw_sock = b"/tmp/ictl-\xff-dir/ctl.sock";
        let raw_data = b"/tmp/ictl-\xfe-data";
        let mut sock_arg = b"--socket=".to_vec();
        sock_arg.extend_from_slice(raw_sock);
        let mut data_arg = b"--data-dir=".to_vec();
        data_arg.extend_from_slice(raw_data);

        let inv = super::invocation(vec![
            OsString::from_vec(sock_arg),
            OsString::from_vec(data_arg),
            OsString::from("status"),
        ]);
        assert_eq!(inv.socket.as_deref().unwrap().as_os_str().as_bytes(), raw_sock);
        assert_eq!(inv.data_dir.as_deref().unwrap().as_os_str().as_bytes(), raw_data);
    }

    /// The root options that decide which settings are read, in either form; none after the command
    #[test]
    fn the_instance_and_socket_are_read_before_the_command() {
        use std::ffi::OsString;
        let inv = |args: &[&str]| super::invocation(args.iter().map(OsString::from));
        let i = inv(&["--instance", "ipad", "--socket=/s", "--data-dir", "/d", "status"]);
        assert_eq!(i.instance.as_deref(), Some("ipad"));
        assert_eq!(i.socket.as_deref(), Some(Path::new("/s")));
        assert_eq!(i.data_dir.as_deref(), Some(Path::new("/d")));
        assert_eq!(inv(&["--instance=phone", "devices"]).instance.as_deref(), Some("phone"));
        assert!(inv(&["daemon"]).service && inv(&["--data-dir", "/d", "viewer"]).service, "a service's role");
        assert!(!inv(&["status"]).service && !inv(&["mcp"]).service);
        let run = inv(&["--instance", "ipad", "service", "run", "daemon"]);
        assert!(run.service && run.supervisor && run.instance.as_deref() == Some("ipad"));
        assert!(!inv(&["service", "install"]).supervisor && !inv(&["service", "status"]).service);
        let after = inv(&["task", "run", "--instance", "x"]);
        assert!(after.instance.is_none() && after.socket.is_none());
        use clap::Parser;
        assert!(super::Cli::try_parse_from(["i", "--instance", "ipad", "status"]).is_ok(), "clap takes it too");
        assert!(super::Cli::try_parse_from(["i", "mcp", "--local", "--url", "https://a:1"]).is_err());
    }

    #[test]
    fn doctor_json_redacts_by_default_preserves_raw_and_handles_legacy_daemon() {
        let report = ictl_protocol::DoctorReport {
            schema_version: ictl_protocol::DoctorReport::SCHEMA_VERSION,
            version: "0.7.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            instance: None,
            device: Some(ictl_protocol::DoctorDevice {
                udid: "00008130-001A2B3C4D5E6F78".into(),
                product_type: "iPhone16,2".into(),
                ios_version: "27.3".into(),
                link: Some("usb".into()),
                state: "Ready".into(),
                native: true,
            }),
            sections: vec![ictl_protocol::DoctorSection {
                id: "connection".into(),
                title: "Device connection".into(),
                reference_only: false,
                checks: vec![ictl_protocol::DoctorCheck {
                    id: "device_connection".into(),
                    severity: ictl_protocol::DoctorSeverity::Ok,
                    message: "Connected 00008130-001A2B3C4D5E6F78 at 192.168.1.42".into(),
                    hints: Vec::new(),
                }],
            }],
            summary: ictl_protocol::DoctorSummary { ok: true, failures: 0, warnings: 0, reconnecting: false },
            redacted: false,
        };
        let resp = ictl_protocol::Response::Text {
            text: report.render_text(),
            outcome: None,
            data: Some(ictl_protocol::Data::Doctor(Box::new(report))),
            device: None,
        };

        // Default `--json`: redacted, clean pure JSON (no trailing info text line), `redacted: true`.
        let redacted_str = super::format_doctor_response(resp.clone(), false, true).unwrap();
        assert!(!redacted_str.contains("ℹ️"), "JSON output must never include trailing text note: {redacted_str}");
        let redacted_val: serde_json::Value = serde_json::from_str(&redacted_str).unwrap();
        assert_eq!(redacted_val["redacted"], true);
        assert_eq!(redacted_val["summary"]["ok"], true);
        assert_eq!(redacted_val["device"]["udid"], "0000…6F78");
        assert!(!redacted_str.contains("00008130-001A2B3C4D5E6F78") && !redacted_str.contains("192.168.1.42"));

        // `--json --raw`: keeps full UDID and IP, `redacted: false`.
        let raw_str = super::format_doctor_response(resp, true, true).unwrap();
        let raw_val: serde_json::Value = serde_json::from_str(&raw_str).unwrap();
        assert_eq!(raw_val["redacted"], false);
        assert_eq!(raw_val["device"]["udid"], "00008130-001A2B3C4D5E6F78");
        assert!(raw_str.contains("192.168.1.42"));

        // Legacy daemon (`data: None`): wrapped into a single `legacy` section and redacted by default.
        let legacy =
            ictl_protocol::Response::text("== Device connection\n✅ Connected 00008130-001A2B3C4D5E6F78\n\nAll good");
        let legacy_str = super::format_doctor_response(legacy, false, true).unwrap();
        let legacy_val: serde_json::Value = serde_json::from_str(&legacy_str).unwrap();
        assert_eq!(legacy_val["redacted"], true);
        assert_eq!(legacy_val["sections"][0]["id"], "legacy");
        assert_eq!(legacy_val["summary"]["ok"], true);
        assert!(!legacy_str.contains("00008130-001A2B3C4D5E6F78"));
    }

    #[test]
    fn instance_subcommands_do_not_preacquire_maintenance_lock() {
        use clap::Parser;
        for args in [
            &["i", "instance", "add", "ipad", "--device", "00008130-00000000000000AA"][..],
            &["i", "instance", "remove", "ipad"],
            &["i", "instance", "list"],
            &["i", "instance", "check", "ipad"],
            &["i", "daemon"],
            &["i", "mcp"],
            &["i", "status"],
            &["i", "diagnose"],
            &["i", "update"],
        ] {
            let cli = super::Cli::try_parse_from(args).unwrap();
            assert!(!super::takes_startup_maintenance_lock(cli.command.as_ref()), "{args:?}");
        }
        for args in [&["i", "doctor"][..], &["i", "devices"], &["i", "select", "auto"], &["i", "viewer"]] {
            let cli = super::Cli::try_parse_from(args).unwrap();
            assert!(super::takes_startup_maintenance_lock(cli.command.as_ref()), "{args:?}");
        }
    }

    #[test]
    fn runtime_builder_builds_for_each_subcommand_tier() {
        use clap::Parser;
        for args in [&["i", "status"][..], &["i", "mcp"], &["i", "daemon"], &["i", "viewer"], &["i", "wda-bridge"]] {
            let cli = super::Cli::try_parse_from(args).unwrap();
            let rt = super::build_runtime(cli.command.as_ref()).expect("runtime builds");
            let val = rt.block_on(async { 42 });
            assert_eq!(val, 42, "{args:?}");
        }
    }

    #[test]
    fn client_devices_dir_follows_explicit_data_dir_and_named_instance() {
        use clap::Parser;
        use std::path::PathBuf;

        if std::env::var_os("ICTL_TEST_CLI_ENV_CASE").is_none() {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().to_str().unwrap();
            const HOME: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

            // 1) Default instance: explicit --data-dir can vary freely within one process (no OnceLock)
            run_isolated_cli_env_case(
                "tests::client_devices_dir_follows_explicit_data_dir_and_named_instance",
                &[(HOME, home)],
            );
            // 2) Named instance without anchor: lease dir resolves to shared host root (<root>/devices)
            run_isolated_cli_env_case(
                "tests::client_devices_dir_follows_explicit_data_dir_and_named_instance",
                &[(HOME, home), (ictl_protocol::env::INSTANCE, "ipad")],
            );
            // 3) Named instance with host anchor: lease dir follows anchored root
            if !ictl_protocol::running_as_root() {
                run_isolated_cli_env_case(
                    "tests::client_devices_dir_follows_explicit_data_dir_and_named_instance",
                    &[(HOME, home), (ictl_protocol::env::INSTANCE, "ipad"), ("ICTL_TEST_WRITE_ANCHOR", "1")],
                );
            }
            return;
        }

        if std::env::var_os(ictl_protocol::env::INSTANCE).is_none() {
            let cli_a = super::Cli::try_parse_from(["iphone-control", "--data-dir", "/custom/a", "status"]).unwrap();
            let cli_b = super::Cli::try_parse_from(["iphone-control", "--data-dir", "/custom/b", "status"]).unwrap();
            assert_eq!(crate::client::devices_dir(&cli_a.data_dir), PathBuf::from("/custom/a/devices"));
            assert_eq!(crate::client::devices_dir(&cli_b.data_dir), PathBuf::from("/custom/b/devices"));
        } else if std::env::var_os("ICTL_TEST_WRITE_ANCHOR").is_none() {
            let cli =
                super::Cli::try_parse_from(["iphone-control", "--data-dir", "/shared/root/instances/ipad", "status"])
                    .unwrap();
            assert_eq!(crate::client::devices_dir(&cli.data_dir), PathBuf::from("/shared/root/devices"));
        } else {
            let anchor = ictl_protocol::instance::Anchor {
                root: PathBuf::from("/anchored/root"),
                registry: PathBuf::from("/anchored/config/instances"),
            };
            ictl_protocol::instance::write_anchor(&anchor).unwrap();
            let cli = super::Cli::try_parse_from(["iphone-control", "--data-dir", "/other/instances/ipad", "status"])
                .unwrap();
            assert_eq!(crate::client::devices_dir(&cli.data_dir), PathBuf::from("/anchored/root/devices"));
        }
    }

    #[test]
    fn record_and_task_run_record_cli_parsing_and_guards() {
        use clap::Parser;
        use std::path::Path;

        let cli =
            super::Cli::try_parse_from(["iphone-control", "record", "--out", "demo.mp4", "--duration", "5.5"]).unwrap();
        assert!(
            super::takes_startup_maintenance_lock(cli.command.as_ref()),
            "record must hold shared maintenance lock like viewer/task run"
        );
        assert!(
            !super::prints_and_exits(cli.command.as_ref()),
            "record is a long-running stream and must keep SIGPIPE ignored"
        );
        match cli.command {
            Some(super::Command::Record(super::RecordArgs { out, duration })) => {
                assert_eq!(out.as_deref(), Some(Path::new("demo.mp4")));
                assert_eq!(duration, Some(5.5));
            }
            _ => panic!("expected Command::Record"),
        }

        // Hidden `--output` alias matches `--out` / `-o`.
        let cli_alias = super::Cli::try_parse_from(["iphone-control", "record", "--output", "alias.mp4"]).unwrap();
        match cli_alias.command {
            Some(super::Command::Record(super::RecordArgs { out, duration })) => {
                assert_eq!(out.as_deref(), Some(Path::new("alias.mp4")));
                assert_eq!(duration, None);
            }
            _ => panic!("expected Command::Record with --output alias"),
        }

        let cli_task = super::Cli::try_parse_from([
            "iphone-control",
            "task",
            "run",
            "--record",
            "--record-out",
            "task.mp4",
            "--",
            "echo",
            "--record",
        ])
        .unwrap();
        match cli_task.command {
            Some(super::Command::Task(super::TaskArgs {
                action: super::task::TaskAction::Run(super::task::TaskRunArgs { record, record_out, command, .. }),
                ..
            })) => {
                assert!(record);
                assert_eq!(record_out.as_deref(), Some(Path::new("task.mp4")));
                assert_eq!(command, vec!["echo", "--record"]);
            }
            _ => panic!("expected TaskAction::Run"),
        }
    }

    #[test]
    fn control_mode_cli_parsing_and_env_precedence() {
        use clap::Parser;
        use ictl_protocol::ControlMode;

        if std::env::var_os("ICTL_TEST_CLI_ENV_CASE").is_none() {
            run_isolated_cli_env_case("tests::control_mode_cli_parsing_and_env_precedence", &[]);
            run_isolated_cli_env_case(
                "tests::control_mode_cli_parsing_and_env_precedence",
                &[(ictl_protocol::env::MODE, "dry_run")],
            );
            return;
        }

        let parse_mcp = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Mcp(super::McpArgs { mode, .. })) => ControlMode::from(mode),
            _ => panic!("expected mcp"),
        };
        let parse_task_run = |args: &[&str]| match super::Cli::try_parse_from(args).unwrap().command {
            Some(super::Command::Task(super::TaskArgs {
                action: super::task::TaskAction::Run(super::task::TaskRunArgs { mode, .. }),
                ..
            })) => ControlMode::from(mode),
            _ => panic!("expected task run"),
        };

        if std::env::var_os(ictl_protocol::env::MODE).is_none() {
            assert_eq!(parse_mcp(&["i", "mcp"]), ControlMode::Drive);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "dry_run"]), ControlMode::DryRun);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "dry-run"]), ControlMode::DryRun);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "guide"]), ControlMode::Guide);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "read_only"]), ControlMode::ReadOnly);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "read-only"]), ControlMode::ReadOnly);
            assert_eq!(parse_task_run(&["i", "task", "run", "--", "true"]), ControlMode::Drive);
            assert_eq!(parse_task_run(&["i", "task", "run", "--mode", "guide", "--", "true"]), ControlMode::Guide);
            match super::Cli::try_parse_from(["i", "task", "mode", "read_only", "t-1"]).unwrap().command {
                Some(super::Command::Task(super::TaskArgs {
                    action: super::task::TaskAction::Mode(super::task::TaskModeArgs { mode, id }),
                    ..
                })) => {
                    assert_eq!(ControlMode::from(mode), ControlMode::ReadOnly);
                    assert_eq!(id.as_deref(), Some("t-1"));
                }
                _ => panic!("expected task mode"),
            }
            match super::Cli::try_parse_from(["i", "task", "mode", "drive"]).unwrap().command {
                Some(super::Command::Task(super::TaskArgs {
                    action: super::task::TaskAction::Mode(super::task::TaskModeArgs { mode, id }),
                    ..
                })) => {
                    assert_eq!(ControlMode::from(mode), ControlMode::Drive);
                    assert_eq!(id, None);
                }
                _ => panic!("expected task mode without id"),
            }
        } else {
            // Env `IPHONE_CONTROL_MODE=dry_run` supplies the default, and explicit `--mode` overrides it.
            assert_eq!(parse_mcp(&["i", "mcp"]), ControlMode::DryRun);
            assert_eq!(parse_task_run(&["i", "task", "run", "--", "true"]), ControlMode::DryRun);
            assert_eq!(parse_mcp(&["i", "mcp", "--mode", "read_only"]), ControlMode::ReadOnly);
            assert_eq!(parse_task_run(&["i", "task", "run", "--mode", "guide", "--", "true"]), ControlMode::Guide);
        }
    }

    /// Guards against debug-build stack frame bloat in derived `clap` subcommands regressing Windows's 1 MiB
    /// default main-thread stack (even before `build.rs` reserves 8 MiB).
    #[test]
    fn cli_command_tree_builds_and_parses_within_small_stack() {
        use clap::{CommandFactory, Parser};

        std::thread::Builder::new()
            .name("cli-small-stack".into())
            .stack_size(768 * 1024)
            .spawn(|| {
                let mut cmd = super::Cli::command();
                cmd.build();
                for args in [
                    &["iphone-control", "update", "check", "--json"][..],
                    &["iphone-control", "viewer", "token"],
                    &["iphone-control", "mcp", "--mode", "dry_run"],
                    &["iphone-control", "task", "run", "--", "true"],
                    &["iphone-control", "pull", "/Downloads/a.txt"],
                    &["iphone-control", "push", "a.txt", "/Downloads/a.txt"],
                ] {
                    super::Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
                }
                #[cfg(feature = "debug-cmds")]
                super::Cli::try_parse_from(["iphone-control", "debug", "ax-hit", "10", "20"]).unwrap();
            })
            .expect("spawn small-stack thread")
            .join()
            .expect("CLI command tree must build and parse within 768 KiB stack");
    }
}
