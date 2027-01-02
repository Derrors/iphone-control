//! `instance add / list / remove / check`: named instances, one daemon per device (docs/dev/multi-instance-plan.md
//! 4.4, 5.1, 5.2).
//!
//! Everything that changes the registry or the services takes `registry.lock` (in the registry directory) first, then
//! the maintenance lock's shared lease: never during an update. The daemons never take `registry.lock`; while it is
//! held only `Request::Daemon` and `PinCurrent` are sent to them.
//!
//! `add` goes: confirm what the default instance controls (outside the locks) → the locks, and the same read again →
//! the checks (name, device, port, the data root, the anisette state's origin) → a reservation (`<n>.pending`, which
//! the default instance already keeps clear of) → the default instance pinned to the device it has, by compare-and-
//! set against what was confirmed → `<n>.env` written, the reservation gone → the services started and checked, or
//! stopped and the registration removed again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use ictl_protocol::instance::{self, Managed, Pending, Registered, Scan};
use ictl_protocol::{FileLock, Request, Response};

use crate::client::{ask, snapshot};

/// The first port tried for a new instance's control page (the default instance's is 8200)
const FIRST_PORT: u16 = 8201;
/// How long a new instance's daemon and viewer get to come up
const START_WAIT: Duration = Duration::from_secs(60);
/// How long `registry.lock` is waited for
const LOCK_WAIT: Duration = Duration::from_secs(10);

#[derive(clap::Subcommand)]
pub enum InstanceAction {
    #[command(about = ictl_l10n::tr!("添加一个命名实例：给它一台设备、一个控制台端口，装好它的服务并启动。默认实例会固定在它正在控制的那台", "Add a named instance: give it a device and a control page port, set up its services and start them. The default instance is pinned to the device it controls now"))]
    Add {
        name: String,
        #[arg(long, value_name = "UDID", required_unless_present = "resume")]
        device: Option<String>,
        #[arg(long, help = ictl_l10n::tr!("控制台端口；不给就从 8201 起找一个空的", "The control page's port; the first free one from 8201 if not given"))]
        port: Option<u16>,
        #[arg(long, help = ictl_l10n::tr!("设备现在没接在 USB 上也登记（服务起来后等它接上）", "Register even if the device isn't on USB now (the service waits for it)"))]
        force: bool,
        #[arg(short, long, help = ictl_l10n::tr!("不询问", "Don't ask"))]
        yes: bool,
        #[arg(long, help = ictl_l10n::tr!("继续一次中断的 instance add（只剩 <名字>.pending 时）", "Go on with an instance add that was interrupted (only <name>.pending is left)"))]
        resume: bool,
    },
    #[command(about = ictl_l10n::tr!("列出实例：进程能不能连上、有没有拿到设备、设备是否就绪", "List the instances: whether the process answers, holds its device, and the device is ready"))]
    List,
    #[command(about = ictl_l10n::tr!("停掉并移除一个命名实例的服务和登记（确认停下才删）；--purge 连它的数据目录一起删", "Stop and remove a named instance's services and registration (removed once confirmed stopped); --purge also deletes its data directory"))]
    Remove {
        name: String,
        #[arg(long)]
        purge: bool,
    },
    /// For the services: whether the registration can be started (exit 0), without changing anything
    #[command(hide = true)]
    Check { name: String },
}

pub async fn run(default_socket: &Path, named: Option<&str>, action: InstanceAction) -> anyhow::Result<()> {
    if let (Some(n), false) = (named, matches!(action, InstanceAction::Check { .. } | InstanceAction::List)) {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "instance 命令在默认实例上运行，不带 --instance（现在是 {n}）",
                "The instance commands run on the default instance, without --instance (it is {n} now)"
            )
        );
    }
    // run as a named instance (`--instance n status --all`), the socket given is that one's
    let default_socket = match named {
        Some(_) => ictl_protocol::default_socket(),
        None => default_socket.to_owned(),
    };
    let default_socket = default_socket.as_path();
    match action {
        InstanceAction::Add { name, device, port, force, yes, resume } => {
            add(default_socket, &name, device.as_deref(), port, force, yes, resume).await
        }
        InstanceAction::List => list(default_socket, named).await,
        InstanceAction::Remove { name, purge } => remove(&name, purge).await,
        InstanceAction::Check { name } => check(&name),
    }
}

/// `instance check <n>`: the registration is there, whole, in a format this program knows. Read only, also during
/// an update. Exit code 1 otherwise (systemd's `ExecCondition` then skips the unit)
fn check(name: &str) -> anyhow::Result<()> {
    let registry = instance::registry_dir()?;
    match instance::read(&registry, name) {
        Ok(Some(_)) if instance::valid_name(name) => Ok(()),
        Ok(_) => {
            eprintln!(
                "{}",
                ictl_l10n::trf!(
                    "实例 {name} 没有登记（或还在添加中）",
                    "The instance {name} isn't registered (or is still being added)"
                )
            );
            std::process::exit(1)
        }
        Err(e) => {
            eprintln!("{}: {e}", registry.join(format!("{name}.env")).display());
            std::process::exit(1)
        }
    }
}

/// `registry.lock`, waited for a while
fn lock_registry(dir: &Path) -> anyhow::Result<FileLock> {
    instance::lock_registry(dir, LOCK_WAIT).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::tr!(
                    "另一个 instance 命令或升级正在改登记，稍后再试",
                    "Another instance command or an update is changing the registry; try again shortly"
                )
            )
        } else {
            e.into()
        }
    })
}

/// What the default instance reports, for `add` to confirm and compare-and-set against
#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultState {
    /// The device it controls, or else has selected
    current: Option<String>,
    token: String,
    data_dir: PathBuf,
    /// The registry it reads
    registry: PathBuf,
}

async fn default_state(socket: &Path) -> anyhow::Result<DefaultState> {
    let s = snapshot(socket).await?;
    let id = s.instance.context(ictl_l10n::tr!(
        "默认实例的守护进程是旧版本，不支持命名实例：先升级并重启它",
        "The default instance's daemon is an older version without named instances: update and restart it first"
    ))?;
    ensure!(
        id.name == instance::DEFAULT,
        "{}",
        ictl_l10n::trf!(
            "{} 上的是实例 {}，不是默认实例",
            "{} is the instance {}, not the default one",
            socket.display(),
            id.name
        )
    );
    Ok(DefaultState {
        current: s.device.map(|d| d.udid).or(s.pinned),
        token: format!("{}:{}", id.boot_id, id.selection_generation),
        data_dir: id.data_dir,
        registry: id.registry,
    })
}

fn same_dir(a: &Path, b: &Path) -> bool {
    ictl_fs::same_path(a, b)
}

/// With named instances every process must find the same registry and data root (docs/dev/multi-instance-plan.md
/// 3.2, 10.5): the settings directory the services see (`~/.config`, no `XDG_CONFIG_HOME` there), the data directory
/// as worked out here, the host directory of the maintenance lock, and the one the default daemon really uses
fn check_root(reported: &Path) -> anyhow::Result<PathBuf> {
    let home = crate::envfile::home();
    let config = instance::config_dir();
    ensure!(
        same_dir(&config, &home.join(".config/iphone-control")),
        "{}",
        ictl_l10n::trf!(
            "设置目录是 {}（XDG_CONFIG_HOME）：有命名实例时要用 ~/.config/iphone-control，后台服务只认它",
            "The settings directory is {} (XDG_CONFIG_HOME): with named instances it must be ~/.config/iphone-control, the only one the services see",
            config.display()
        )
    );
    let mine = ictl_protocol::default_data_dir();
    let host = ictl_protocol::maintenance::host_dir()?;
    for (what, dir) in [
        (ictl_l10n::tr!("维护锁的目录", "the maintenance lock's directory"), &host),
        (
            ictl_l10n::tr!("默认守护进程在用的数据目录", "the data directory the default daemon uses"),
            &reported.to_owned(),
        ),
    ] {
        ensure!(
            same_dir(&mine, dir),
            "{}",
            ictl_l10n::trf!(
                "数据目录 {} 和{what} {} 不是同一个（XDG_DATA_HOME 或 ICTL_DATA_DIR 改过）：有命名实例时不支持别的数据目录",
                "The data directory {} isn't {what} {} (XDG_DATA_HOME or ICTL_DATA_DIR was changed): with named instances no other data directory is supported",
                mine.display(),
                dir.display()
            )
        );
    }
    Ok(mine)
}

/// The anisette state is used by every instance once there are several: one of unknown origin first confirmed or
/// provisioned again (docs/dev/multi-instance-plan.md 4.2, 10.4)
fn check_anisette(root: &Path) -> anyhow::Result<()> {
    use ictl_sign::account::OriginCheck;
    match ictl_daemon::Config::from_env(root).account().anisette_origin() {
        Ok(OriginCheck::Fresh | OriginCheck::Known) => Ok(()),
        Ok(OriginCheck::Unknown) => bail!(
            "{}",
            ictl_l10n::tr!(
                "账号的 anisette 状态是旧版本生成的，不知道来自哪个地址：先运行 iphone-control login --reprovision-anisette（确知就是现在配置的地址生成的，也可以 --confirm-anisette-origin）",
                "The account's anisette state was made by an older version, from an address not recorded: run iphone-control login --reprovision-anisette first (or --confirm-anisette-origin if you know it came from the address configured now)"
            )
        ),
        Ok(OriginCheck::Mismatch { recorded, configured }) => bail!(
            "{}",
            ictl_l10n::trf!(
                "账号的 anisette 状态来自 {recorded}，现在配置的是 {configured}：先改回去，或者 login --reprovision-anisette",
                "The account's anisette state came from {recorded}, the address configured now is {configured}: change it back, or run login --reprovision-anisette"
            )
        ),
        Err(e) => Err(e.into()),
    }
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Default control page port of the default instance
const DEFAULT_PORT: u16 = 8200;

/// The default instance's control page port. When running on the default instance (`named == None`), a process
/// environment override (`IPHONE_CONTROL_VIEWER_PORT`) is honored first; when running under `--instance <name>`,
/// the process environment holds that named instance's port so we fall back to the shared settings file instead.
fn default_port(named: Option<&str>) -> u16 {
    let env_val = std::env::var(ictl_protocol::env::VIEWER_PORT).ok();
    let shared = std::fs::read_to_string(crate::envfile::path()).unwrap_or_default();
    default_port_for(named, env_val.as_deref(), &shared)
}

fn default_port_for(named: Option<&str>, env_val: Option<&str>, shared: &str) -> u16 {
    if named.is_none()
        && let Some(port) = env_val.and_then(|v| v.parse::<u16>().ok())
    {
        return port;
    }
    default_port_in(shared)
}

/// [`default_port`] from the shared settings file's text (what the default instance's services load)
fn default_port_in(shared: &str) -> u16 {
    ictl_protocol::envfmt::last_values(ictl_protocol::envfmt::parse(shared))
        .into_iter()
        .rev()
        .find(|(k, _)| k == ictl_protocol::env::VIEWER_PORT)
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// The new instance's control page port: the one asked for (or resumed), or the first free one from [`FIRST_PORT`].
/// Port 0 never works: a managed instance is looked up on its registered port, an ephemeral one never is
fn pick_port(requested: Option<u16>, taken: &[u16]) -> anyhow::Result<u16> {
    match requested {
        Some(p) => {
            ensure!(
                p != 0,
                "{}",
                ictl_l10n::tr!(
                    "端口 0 是独立控制台自己的临时端口：命名实例用固定端口（1 到 65535），用 --port 指定",
                    "Port 0 is a standalone viewer's temporary port; a named instance takes a fixed port (1 to 65535) — give one with --port"
                )
            );
            ensure!(
                !taken.contains(&p),
                "{}",
                ictl_l10n::trf!("端口 {p} 已经有实例在用", "The port {p} is another instance's")
            );
            ensure!(port_free(p), "{}", ictl_l10n::trf!("端口 {p} 被占着", "The port {p} is in use"));
            Ok(p)
        }
        None => Ok((FIRST_PORT..FIRST_PORT + 100)
            .find(|p| !taken.contains(p) && port_free(*p))
            .context(ictl_l10n::tr!("找不到空的端口：用 --port 指定", "No free port found: give one with --port"))?),
    }
}

/// `--resume` under the lock: the reservation must be the one read before the confirmation prompt: a concurrent
/// `instance remove` unlinks it (without touching the default daemon), and another interrupted add may have left a
/// different one with the same name
fn resume_still_reserved(scan: &Scan, pending_before: &Pending) -> bool {
    scan.pending.iter().any(|p| p == pending_before)
}

/// The device a new instance takes: `--device` (trimmed), or the one its reservation holds. An empty UDID, or one the
/// settings format can't hold, is refused here: before anything is reserved or the default instance pinned, and also
/// with `--force` and for a resumed reservation. A registration with such a UDID can't be read back, which would
/// leave `instance list`, `scan` and even `instance remove` failing on it
fn target_udid(name: &str, device: Option<&str>, pending: Option<&Pending>) -> anyhow::Result<String> {
    let udid = match (device.map(str::trim), pending) {
        (Some(d), Some(p)) if !d.eq_ignore_ascii_case(p.udid.trim()) => {
            bail!(
                "{}",
                ictl_l10n::trf!("{name}.pending 预约的是 {}，不是 {d}", "{name}.pending reserved {}, not {d}", p.udid)
            )
        }
        (Some(d), _) => d.to_owned(),
        (None, Some(p)) => p.udid.trim().to_owned(),
        (None, None) => bail!("--device"),
    };
    ensure!(
        !udid.is_empty(),
        "{}",
        ictl_l10n::tr!(
            "设备的 UDID 是空的：用 --device 给出设备 ID（iphone-control devices 列出）",
            "The device's UDID is empty: give the device ID with --device (iphone-control devices lists them)"
        )
    );
    ensure!(
        ictl_protocol::envfmt::quote(&udid).is_some(),
        "{}",
        ictl_l10n::trf!(
            "设备 ID {udid:?} 里有设置文件存不下的字符（单引号、反斜杠或换行）",
            "The device ID {udid:?} has characters the settings format can't hold (a single quote, a backslash or a newline)"
        )
    );
    Ok(udid)
}

/// Validates the locked `instance add` inputs against `scan` and renders the registration text BEFORE anything is
/// reserved (`.pending`) or pinned (`PinCurrent`).
#[allow(clippy::too_many_arguments)]
fn plan_add(
    root: &Path,
    name: &str,
    udid: &str,
    requested_port: Option<u16>,
    pending_before: Option<&Pending>,
    scan: &Scan,
    default_viewer_port: u16,
) -> anyhow::Result<(Registered, String, u16)> {
    if scan.registered.iter().any(|r| r.name == name) {
        bail!("{}", ictl_l10n::trf!("已经有实例 {name}", "There is an instance {name} already"));
    }
    let others_pending: Vec<&Pending> = scan.pending.iter().filter(|p| p.name != name).collect();
    if let Some(before) = pending_before {
        ensure!(
            resume_still_reserved(scan, before),
            "{}",
            ictl_l10n::trf!(
                "{name} 的预约在确认期间被清掉或换掉了（比如另一个终端的 instance remove）：没有继续，重新运行",
                "{name}'s reservation was cleared or replaced while it was confirmed (say, an instance remove in another terminal): not continued. Run it again"
            )
        );
    } else if scan.pending.iter().any(|p| p.name == name) {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "{name} 有一次没做完的添加：instance add --resume {name} 继续，或 instance remove {name} 清掉",
                "{name} has an add that didn't finish: continue it with instance add --resume {name}, or clear it with instance remove {name}"
            )
        );
    }
    if let Some(by) = scan.reserved_by(udid).filter(|n| *n != name) {
        bail!("{}", ictl_l10n::trf!("{udid} 已经给了实例 {by}", "{udid} belongs to the instance {by} already"));
    }
    let taken: Vec<u16> = scan
        .registered
        .iter()
        .map(|r| r.managed.port)
        .chain(others_pending.iter().map(|p| p.port))
        .chain([default_viewer_port])
        .collect();
    let port = pick_port(requested_port.or(pending_before.map(|p| p.port)), &taken)?;
    let (data_dir, inst_socket) = instance::paths_for(root, name);
    let reg = Registered {
        name: name.into(),
        managed: Managed {
            socket: inst_socket,
            data_dir,
            udid: udid.to_owned(),
            port,
            id: uuid::Uuid::new_v4().simple().to_string(),
        },
        settings: Vec::new(),
    };
    let text = instance::render(&reg).context("a path this format can't hold")?;
    Ok((reg, text, port))
}

fn build_list_rows(
    default_socket: &Path,
    default_viewer_port: u16,
    scan: &Scan,
) -> Vec<(String, PathBuf, Option<String>, u16)> {
    let mut rows = vec![(instance::DEFAULT.to_owned(), default_socket.to_owned(), None, default_viewer_port)];
    rows.extend(
        scan.registered
            .iter()
            .map(|r| (r.name.clone(), r.managed.socket.clone(), Some(r.managed.udid.clone()), r.managed.port)),
    );
    rows
}

#[allow(clippy::too_many_arguments)]
async fn add(
    socket: &Path,
    name: &str,
    device: Option<&str>,
    port: Option<u16>,
    force: bool,
    yes: bool,
    resume: bool,
) -> anyhow::Result<()> {
    ensure!(
        instance::valid_name(name),
        "{}",
        ictl_l10n::trf!(
            "实例名 {name:?} 不对：小写字母、数字和 -，以字母或数字开头，最长 32 个字符，不能是 default",
            "The instance name {name:?} isn't valid: lower-case letters, digits and -, starting with a letter or digit, 32 at most, not default"
        )
    );
    let registry = instance::registry_dir()?;
    let pending_before = if resume { Some(read_pending(&registry, name)?) } else { None };
    let udid = target_udid(name, device, pending_before.as_ref())?;
    // 1. outside the locks: what the default instance does now, confirmed
    let seen = default_state(socket).await?;
    let current = match &seen.current {
        Some(c) if c.eq_ignore_ascii_case(&udid) => bail!(
            "{}",
            ictl_l10n::trf!(
                "默认实例正在控制 {udid}：先用 iphone-control select 让它控制另一台，再把这台给新实例",
                "The default instance controls {udid}: have it control another device first (iphone-control select), then give this one to the new instance"
            )
        ),
        Some(c) => c.clone(),
        None => bail!(
            "{}",
            ictl_l10n::tr!(
                "默认实例现在没在控制设备，也没选定：先用 iphone-control select 给它选一台（有命名实例时它只控制选定的）",
                "The default instance controls no device and has none selected: select one for it first (iphone-control select; beside named instances it controls only the one selected)"
            )
        ),
    };
    println!(
        "{}",
        ictl_l10n::trf!(
            "默认实例会固定控制 {current}；新实例 {name} 控制 {udid}。",
            "The default instance stays on {current} for good; the new instance {name} controls {udid}."
        )
    );
    if !yes {
        ensure!(
            std::io::IsTerminal::is_terminal(&std::io::stdin()),
            "{}",
            ictl_l10n::tr!(
                "没有终端可以确认：确认无误就加 --yes",
                "No terminal to confirm on: add --yes if this is right"
            )
        );
        print!("{}", ictl_l10n::tr!("继续？[y/N] ", "Go on? [y/N] "));
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        ensure!(matches!(line.trim(), "y" | "Y" | "yes"), "{}", ictl_l10n::tr!("没有添加", "Not added"));
    }
    // 2. the locks, and the same again
    let _registry_lock = lock_registry(&registry)?;
    let _maintenance = ictl_protocol::maintenance::shared()
        .context(ictl_l10n::tr!("正在升级，稍后再添加", "An update is under way; add it later"))?;
    let now = default_state(socket).await?;
    ensure!(
        now == seen,
        "{}",
        ictl_l10n::tr!(
            "确认之后默认实例的设备变了，没有添加；重新运行",
            "The default instance's device changed after it was confirmed; not added. Run it again"
        )
    );
    // 3. the checks
    let root = check_root(&now.data_dir)?;
    // the default daemon must read the registry written here: one started with another XDG_CONFIG_HOME would miss
    // the instance, and choose its device as before
    ensure!(
        same_dir(&now.registry, &registry),
        "{}",
        ictl_l10n::trf!(
            "默认守护进程读的实例登记是 {}，这里写的是 {}（设置目录不同）：用同样的设置重启它再添加",
            "The default daemon reads the instance registry {}, this writes {} (another settings directory): restart it with the same settings, then add",
            now.registry.display(),
            registry.display()
        )
    );
    check_anisette(&root)?;
    crate::service::check_instance_manager()?;
    let scan = instance::scan(&registry)?;
    let (reg, text, port) = plan_add(&root, name, &udid, port, pending_before.as_ref(), &scan, default_port(None))?;
    if !force {
        let connected = ictl_device::list_devices().await.unwrap_or_default();
        ensure!(
            connected.iter().any(|d| d.udid.eq_ignore_ascii_case(&udid)),
            "{}",
            ictl_l10n::trf!(
                "{udid} 没接在 USB 上（iphone-control devices 列出接着的）；设备现在不在也要登记就加 --force",
                "{udid} isn't on USB (iphone-control devices lists what is); to register it while it isn't, add --force"
            )
        );
    }
    // 4. the reservation (from here on the default instance keeps clear of the device), and the anchor the first time
    let pending = Pending { name: name.into(), udid: udid.clone(), port, started: unix_now() };
    write_file(&registry, &format!("{name}.pending"), &serde_json::to_vec_pretty(&pending)?)?;
    if instance::anchor()?.is_none() {
        instance::write_anchor(&instance::Anchor { registry: registry.clone(), root: root.clone() })?;
    }
    // 5. the default instance pinned to what it has, if nothing changed since it was confirmed
    let token =
        match ask(socket, Request::PinCurrent { udid: current.clone(), expect_token: now.token.clone() }).await? {
            Response::Text { text, .. } => text,
            Response::Error { message, .. } => {
                let _ = std::fs::remove_file(registry.join(format!("{name}.pending")));
                bail!("{message}");
            }
            Response::Image { .. } => bail!("unexpected"),
        };
    // 6. the registration
    let after = default_state(socket).await?;
    if after.token != token {
        let _ = std::fs::remove_file(registry.join(format!("{name}.pending")));
        bail!(
            "{}",
            ictl_l10n::tr!(
                "默认实例的选择又变了，没有添加",
                "The default instance's selection changed again; not added"
            )
        );
    }
    write_file(&registry, &format!("{name}.env"), text.as_bytes())?;
    std::fs::remove_file(registry.join(format!("{name}.pending")))?;
    println!(
        "{}",
        ictl_l10n::trf!(
            "已登记 {name}，默认实例已固定在 {current}",
            "Registered {name}; the default instance is pinned to {current}"
        )
    );
    // 7. the services, started and checked; 8. stopped and the registration removed again when they don't come up
    let started = match crate::service::instance_install(name) {
        Ok(_) => wait_started(&reg, force).await,
        Err(e) => Err(e),
    };
    if let Err(e) = started {
        eprintln!("{e:#}");
        if let Err(stop_err) = crate::service::instance_stop_checked(name) {
            eprintln!("{stop_err:#}");
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "{name} 没起来，服务也没能停下，登记留着：查看后用 instance remove {name}",
                    "{name} didn't come up and its services couldn't be stopped, so the registration stays: look into it, then instance remove {name}"
                )
            );
        }
        let left = instance::scan(&registry).map(|s| s.registered.len() > 1).unwrap_or(true);
        let _ = crate::service::instance_remove_files(name, left);
        let _ = std::fs::remove_file(registry.join(format!("{name}.env")));
        bail!(
            "{}",
            ictl_l10n::trf!(
                "{name} 没起来，已撤回登记；默认实例仍固定在 {current}",
                "{name} didn't come up and its registration was taken back; the default instance stays pinned to {current}"
            )
        );
    }
    println!(
        "{}",
        ictl_l10n::trf!(
            "实例 {name} 已启动：控制台 http://127.0.0.1:{port}/（令牌和默认实例一样），MCP：iphone-control --instance {name} mcp-config",
            "The instance {name} is running: control page http://127.0.0.1:{port}/ (the same tokens as the default one), MCP: iphone-control --instance {name} mcp-config"
        )
    );
    Ok(())
}

fn read_pending(registry: &Path, name: &str) -> anyhow::Result<Pending> {
    let p = registry.join(format!("{name}.pending"));
    let b = std::fs::read(&p).with_context(|| {
        ictl_l10n::trf!("{} 不在：没有要继续的添加", "{} isn't there: nothing to continue", p.display())
    })?;
    Ok(serde_json::from_slice(&b)?)
}

fn write_file(dir: &Path, name: &str, data: &[u8]) -> anyhow::Result<()> {
    instance::write_file(dir, name, data).with_context(|| dir.join(name).display().to_string())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The new instance is up: its daemon answers as that instance, of this version, with its device (held, or with
/// `force` maybe not connected yet), and its control page answers on its port, reaching that daemon
async fn wait_started(reg: &Registered, force: bool) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + START_WAIT;
    let m = &reg.managed;
    let mut why = String::new();
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let s = match tokio::time::timeout(Duration::from_secs(2), snapshot(&m.socket)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                why = e.to_string();
                continue;
            }
            Err(_) => continue,
        };
        let ok_id = s.instance.as_ref().is_some_and(|i| i.name == reg.name && i.id == m.id);
        let ok_version = s.version.as_deref() == Some(env!("CARGO_PKG_VERSION"));
        let held = s.device.as_ref().is_some_and(|d| d.udid.eq_ignore_ascii_case(&m.udid));
        let waiting = force && s.state == ictl_daemon::machine::DeviceState::Absent;
        if !(ok_id && ok_version && (held || waiting)) {
            why = ictl_l10n::trf!("守护进程状态：{}", "the daemon's state: {}", s.state_describe());
            continue;
        }
        // whose viewer answers on the port, asked without a token: what listens there isn't known yet
        match crate::update::viewer_identity(m.port).await {
            Some((name, id)) if name == reg.name && id == m.id => return Ok(()),
            Some((name, _)) => {
                why = ictl_l10n::trf!("端口 {} 上的控制台是 {name} 的", "the control page on {} is {name}'s", m.port)
            }
            None => why = ictl_l10n::trf!("端口 {} 上没有控制台应答", "no control page answers on {}", m.port),
        }
    }
    bail!("{}", ictl_l10n::trf!("{} 秒内没起来：{why}", "not up within {} s: {why}", START_WAIT.as_secs()))
}

/// `instance list`
async fn list(default_socket: &Path, named: Option<&str>) -> anyhow::Result<()> {
    let registry = instance::registry_dir()?;
    let scan = instance::scan(&registry)?;
    let rows = build_list_rows(default_socket, default_port(named), &scan);
    for (name, socket, udid, port) in rows {
        let line = match tokio::time::timeout(Duration::from_secs(2), snapshot(&socket)).await {
            Ok(Ok(s)) => {
                let device =
                    s.device.as_ref().map(ictl_daemon::core::device_label).or(udid).unwrap_or_else(|| "-".into());
                format!("{name:<10} {device:<40} {:<24} :{port}", s.state_describe())
            }
            _ => format!(
                "{name:<10} {:<40} {:<24} :{port}",
                udid.unwrap_or_else(|| "-".into()),
                ictl_l10n::tr!("连不上（没在运行）", "not answering (not running)")
            ),
        };
        println!("{line}");
    }
    for p in &scan.pending {
        println!(
            "{}",
            ictl_l10n::trf!(
                "{:<10} {:<40} 添加没做完：instance add --resume {} 继续，或 instance remove {} 清掉",
                "{:<10} {:<40} add not finished: instance add --resume {} to continue, or instance remove {} to clear it",
                p.name,
                p.udid,
                p.name,
                p.name
            )
        );
    }
    Ok(())
}

/// `instance remove <n>`: stopped first, and only once confirmed stopped are its services and registration removed
/// (with `purge`, its data directory too). What it left on its devices goes as it does at `service stop`
async fn remove(name: &str, purge: bool) -> anyhow::Result<()> {
    ensure!(
        instance::valid_name(name),
        "{}",
        ictl_l10n::trf!("实例名 {name:?} 不对", "The instance name {name:?} isn't valid")
    );
    let registry = instance::registry_dir()?;
    let _registry_lock = lock_registry(&registry)?;
    let _maintenance = ictl_protocol::maintenance::shared()
        .context(ictl_l10n::tr!("正在升级，稍后再移除", "An update is under way; remove it later"))?;
    let reg = instance::read(&registry, name)?;
    let pending = registry.join(format!("{name}.pending"));
    let Some(reg) = reg else {
        ensure!(pending.exists(), "{}", ictl_l10n::trf!("没有实例 {name}", "There is no instance {name}"));
        std::fs::remove_file(&pending)?;
        println!("{}", ictl_l10n::trf!("已清掉 {name} 没做完的添加", "Cleared {name}'s unfinished add"));
        return Ok(());
    };
    crate::service::instance_stop_checked(name)?;
    // stopped for sure: its daemon's lifecycle lock held here (a daemon started by hand, or stuck answering
    // nothing, still holds it), and kept until the registration and its directory are gone
    let root_dir = ictl_daemon::Config::from_env(&ictl_protocol::default_data_dir()).root;
    let _stopped = held_lifecycle(&root_dir, name, &reg.managed.socket).await?.with_context(|| {
        ictl_l10n::trf!(
            "{name} 的守护进程还在运行（不是服务启动的，或者卡住了），登记留着",
            "{name}'s daemon still runs (not started by its service, or stuck), so its registration stays"
        )
    })?;
    // what --purge deletes: the instance's own directory as worked out from the data root and its name, never a
    // path the registration names elsewhere
    let purge_dir = if purge { Some(purge_target(&root_dir, name, &reg.managed.data_dir)?) } else { None };
    // its background WDAs, as `service stop` ends them: by its id, on the devices whose lease can be taken
    let mut cfg = ictl_daemon::Config::from_env(&reg.managed.data_dir);
    (cfg.instance, cfg.instance_id, cfg.root) = (Some(name.into()), reg.managed.id.clone(), root_dir.clone());
    for (udid, s) in ictl_daemon::detached::end_recorded(&cfg).await {
        println!("  WDA {udid}: {s:?}");
    }
    let left = instance::scan(&registry).map(|s| s.registered.len() > 1).unwrap_or(true);
    crate::service::instance_remove_files(name, left)?;
    std::fs::remove_file(registry.join(format!("{name}.env")))?;
    let _ = std::fs::remove_file(&pending);
    if let Some(dir) = purge_dir {
        std::fs::remove_dir_all(&dir)
            .or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
    }
    println!("{}", ictl_l10n::trf!("已移除实例 {name}", "Removed the instance {name}"));
    Ok(())
}

/// The instance's lifecycle locks, tried for a few seconds (a stopped service's process may take a moment to end):
/// its own in the data root (kept while it is removed: a daemon starting meanwhile waits for it, then finds no
/// registration), and the one beside its socket (a daemon of before without the first). `None`: a daemon still holds
/// one
async fn held_lifecycle(root: &Path, name: &str, socket: &Path) -> anyhow::Result<Option<(FileLock, FileLock)>> {
    for _ in 0..50 {
        if let Some(own) = instance::try_lock(root, name)?
            && let Some(beside) = ictl_daemon::try_lifecycle_lock(socket)?
        {
            return Ok(Some((own, beside)));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(None)
}

/// The directory `instance remove --purge` may delete: `<root>/instances/<name>`, and only when the registration
/// names that one, with no link on the way (a registration pointing elsewhere, at the data root say, deletes nothing)
fn purge_target(root: &Path, name: &str, registered: &Path) -> anyhow::Result<PathBuf> {
    ensure!(instance::valid_name(name), "invalid instance name");
    let parent = root.join("instances");
    let want = parent.join(name);
    let refuse = || {
        anyhow::anyhow!(
            "{}",
            ictl_l10n::trf!(
                "登记的数据目录 {} 不是 {}：不删（--purge 只删实例自己的目录）",
                "The registered data directory {} isn't {}: not deleted (--purge deletes the instance's own directory only)",
                registered.display(),
                want.display()
            )
        )
    };
    ensure!(registered == want, refuse());
    for p in [root, parent.as_path(), want.as_path()] {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => return Err(refuse()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && p == want => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(want)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// --purge deletes `<root>/instances/<name>` only: not a registration naming another directory (the data root, a
    /// sibling, a path with `..`), nor one reached through a link
    #[cfg(unix)]
    #[test]
    fn purge_deletes_the_instance_s_own_directory_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        std::fs::create_dir_all(root.join("instances/ipad")).unwrap();
        let own = root.join("instances/ipad");
        assert_eq!(purge_target(&root, "ipad", &own).unwrap(), own);
        for bad in
            [root.clone(), root.join("instances"), root.join("instances/phone"), root.join("instances/ipad/../phone")]
        {
            assert!(purge_target(&root, "ipad", &bad).is_err(), "{}", bad.display());
        }
        std::fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        std::fs::remove_dir(&own).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), &own).unwrap();
        assert!(purge_target(&root, "ipad", &own).is_err(), "a link");
        std::fs::remove_file(&own).unwrap();
        assert_eq!(purge_target(&root, "ipad", &own).unwrap(), own, "gone already: nothing to delete, no error");
    }

    /// A daemon's lifecycle lock held: remove can't take it (so the instance isn't removed under it); let go: it can
    #[tokio::test]
    async fn a_running_daemon_keeps_its_lifecycle_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("ctl.sock");
        let held = ictl_fs::FileLock::lock_exclusive(&socket.with_extension("lock")).unwrap();
        assert!(ictl_daemon::try_lifecycle_lock(&socket).unwrap().is_none());
        drop(held);
        let free = ictl_daemon::try_lifecycle_lock(&socket).unwrap();
        assert!(free.is_some(), "lifecycle lock should be free immediately after drop");
        drop(free);
        assert!(held_lifecycle(tmp.path(), "tablet", &socket).await.unwrap().is_some());
        let never = tmp.path().join("other/ctl.sock");
        assert!(ictl_daemon::try_lifecycle_lock(&never).unwrap().is_some(), "never started: free");
    }
    /// A resume under the lock needs the exact reservation read before the confirmation prompt; a concurrent
    /// `instance remove` (gone) or a new interrupted add (replaced) must abort `plan_add` before anything is written
    #[test]
    fn a_resume_needs_the_exact_reservation_it_read_before_the_prompt() {
        let root = Path::new("/tmp/ictl-root");
        let original =
            Pending { name: "tablet".into(), udid: "00008130-00000000000000AA".into(), port: 8201, started: 123 };
        assert!(resume_still_reserved(&Scan { pending: vec![original.clone()], ..Default::default() }, &original));
        assert!(
            plan_add(root, "tablet", &original.udid, None, Some(&original), &Scan::default(), DEFAULT_PORT).is_err(),
            "instance remove deleted the reservation"
        );
        let replaced = Pending { started: 124, ..original.clone() };
        assert!(
            plan_add(
                root,
                "tablet",
                &original.udid,
                None,
                Some(&original),
                &Scan { pending: vec![replaced], ..Default::default() },
                DEFAULT_PORT,
            )
            .is_err(),
            "reservation was replaced"
        );
    }

    /// A managed instance's viewer port is a fixed one: 0 (the standalone viewer's ephemeral port) and
    /// ports another instance or the default instance has are refused by `plan_add`
    #[test]
    fn a_managed_instance_never_takes_port_zero_or_a_taken_one() {
        let root = Path::new("/tmp/ictl-root");
        let udid = "00008130-00000000000000AA";
        assert!(
            plan_add(root, "tablet", udid, Some(0), None, &Scan::default(), DEFAULT_PORT).is_err(),
            "port 0 refused"
        );
        assert!(
            plan_add(root, "tablet", udid, Some(9000), None, &Scan::default(), 9000).is_err(),
            "default instance port refused"
        );
        assert!(pick_port(Some(8201), &[8201]).is_err(), "another instance has it");
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let held_port = held.local_addr().unwrap().port();
        assert!(
            plan_add(root, "tablet", udid, Some(held_port), None, &Scan::default(), DEFAULT_PORT).is_err(),
            "occupied"
        );
        drop(held);
    }

    /// An empty or unrepresentable UDID (or unrepresentable root path) is refused before anything is reserved or pinned
    #[test]
    fn an_empty_or_unrepresentable_udid_is_refused_before_pinning() {
        assert!(target_udid("spare", Some(" "), None).is_err(), "empty after trimming");
        assert!(target_udid("spare", Some(""), None).is_err(), "empty");
        assert!(
            target_udid(
                "spare",
                None,
                Some(&Pending { name: "spare".into(), udid: "  ".into(), port: 8201, started: 1 })
            )
            .is_err(),
            "an empty one in the reservation"
        );
        for bad in ["a'b", "line\nbreak"] {
            assert!(target_udid("spare", Some(bad), None).is_err(), "{bad:?} can't be stored in the registration");
            assert!(
                plan_add(Path::new("/tmp/ictl-root"), "spare", bad, Some(8299), None, &Scan::default(), DEFAULT_PORT)
                    .is_err(),
                "plan_add must refuse unrenderable udid {bad:?}"
            );
        }
        assert!(
            plan_add(
                Path::new("/tmp/bad'root"),
                "spare",
                "00008130-AA",
                Some(8299),
                None,
                &Scan::default(),
                DEFAULT_PORT,
            )
            .is_err(),
            "unrenderable root path must fail in plan_add before reserving or pinning"
        );
        assert_eq!(target_udid("spare", Some(" 00008130-AA "), None).unwrap(), "00008130-AA");
        let reserved = Pending { name: "spare".into(), udid: "00008130-AA".into(), port: 8201, started: 1 };
        assert_eq!(target_udid("spare", None, Some(&reserved)).unwrap(), "00008130-AA");
        assert_eq!(target_udid("spare", Some("00008130-aa"), Some(&reserved)).unwrap(), "00008130-aa");
        assert!(target_udid("spare", Some("00008130-BB"), Some(&reserved)).is_err(), "another device");
        assert!(target_udid("spare", None, None).is_err(), "--device is required");
        if cfg!(unix) {
            assert!(target_udid("spare", Some("odd\\id"), None).is_err(), "a backslash can't be stored on unix");
        }
    }

    /// The default row keeps the default instance's own control page port: honors a process env override when run as
    /// the default instance, and ignores the named instance's port in process env under `--instance ipad`
    #[test]
    fn the_default_row_keeps_the_default_viewer_port_under_a_named_instance() {
        assert_eq!(default_port_in(""), DEFAULT_PORT, "nothing set: 8200");
        assert_eq!(default_port_in("IPHONE_CONTROL_VIEWER_PORT=8200\n"), 8200);
        assert_eq!(default_port_in("IPHONE_CONTROL_VIEWER_PORT=8205\nIPHONE_CONTROL_VIEWER_PORT=8206\n"), 8206);
        assert_eq!(default_port_in("IPHONE_CONTROL_VIEWER_PORT=\n"), DEFAULT_PORT, "empty or junk: 8200");
        assert_eq!(default_port_in("IPHONE_CONTROL_VIEWER_PORT=port\n"), DEFAULT_PORT);

        // Under `--instance ipad`, process env carries ipad's port (8203); default row must use shared settings.
        assert_eq!(default_port_for(Some("ipad"), Some("8203"), "IPHONE_CONTROL_VIEWER_PORT=8205\n"), 8205);
        assert_eq!(default_port_for(Some("ipad"), Some("8203"), ""), DEFAULT_PORT);

        // On the default instance (`named == None`), a process env override IS honored over shared settings.
        assert_eq!(default_port_for(None, Some("9000"), ""), 9000);
        assert_eq!(default_port_for(None, Some("9000"), "IPHONE_CONTROL_VIEWER_PORT=8205\n"), 9000);
        assert_eq!(default_port_for(None, Some(""), "IPHONE_CONTROL_VIEWER_PORT=8205\n"), 8205);
        assert_eq!(default_port_for(None, None, "IPHONE_CONTROL_VIEWER_PORT=8205\n"), 8205);

        let rows = build_list_rows(Path::new("/run/default.sock"), 9000, &Scan::default());
        assert_eq!(rows[0].0, instance::DEFAULT);
        assert_eq!(rows[0].3, 9000);

        // End-to-end check of `default_port(named)` with real `XDG_CONFIG_HOME` and process env in an isolated child.
        if std::env::var_os("ICTL_TEST_DEFAULT_PORT_CHILD").is_some() {
            assert_eq!(default_port(Some("ipad")), 8205, "named instance ignores process env port");
            assert_eq!(default_port(None), 9001, "default instance honors process env port");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("iphone-control");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("env"), "IPHONE_CONTROL_VIEWER_PORT=8205\n").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "instance_cmd::tests::the_default_row_keeps_the_default_viewer_port_under_a_named_instance",
            ])
            .env("ICTL_TEST_DEFAULT_PORT_CHILD", "1")
            .env("XDG_CONFIG_HOME", tmp.path())
            .env(ictl_protocol::env::VIEWER_PORT, "9001")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
