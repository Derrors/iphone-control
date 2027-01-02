//! Operator-initiated upgrades for verified package-manager installations. The Debian package is installed only
//! after its publisher-signed manifest (`<deb>.manifest.json` and `.sig`, see `archive.rs`) and the downloaded
//! bytes match: APT runs the package's scripts as root. After the package manager has replaced the program, a
//! background service that was running is restarted so it runs the new version, and checked to answer with it.
use std::fs::File;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ictl_l10n::tr;
use tokio::process::Command;

use super::{Availability, InstallMethod, Report, archive, deb_asset, digest, install, publisher, release, tap};

/// Where the .deb puts its systemd user unit (`deploy/deb/iphone-control.service`)
const DEB_UNIT: &str = "/usr/lib/systemd/user/iphone-control.service";

/// Result of running a package manager upgrade + optional default-daemon restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackageOutcome {
    /// Whether the package manager actually replaced/upgraded the installed package.
    upgraded: bool,
    /// Whether the default background service is healthy on the target version (true when it wasn't running or
    /// restarted and answered with the new version; false if a running service failed to confirm restart).
    restarted: bool,
}

/// What a failed package run left installed: an error after the package manager was invoked may have
/// replaced the program without the updater knowing — `apt-get` unpacks the new files and then dies during
/// configuration — while an error before that leaves the program as it was
#[derive(Debug, PartialEq)]
enum OnDisk {
    /// The run didn't fail, or the installed version is still the one the updater runs
    AsBefore,
    /// This version is installed now
    Version(String),
    /// What is installed can't be told: taken as replaced
    Unknown,
}

/// Computes fleet commit/restart parameters from `apply_package`'s outcome.
fn resolve_package_fleet_plan<'a>(
    result: &Result<PackageOutcome>,
    latest: &'a str,
    current: &'a str,
    on_disk: &'a OnDisk,
) -> (&'a str, bool, bool) {
    match result {
        Ok(PackageOutcome { upgraded: true, restarted: true }) => (latest, true, true),
        // Leave `update-fleet.json` in `Phase::Package` when the default daemon did not confirm restart so a subsequent
        // `update recover` still restarts and verifies it (`fleet::recover_with` checks `Phase::Package`).
        Ok(PackageOutcome { upgraded: true, restarted: false }) => (latest, false, false),
        // A failed run that may have replaced the program: the record stays for `update recover`, which
        // restarts the default service once the package manager is healthy again
        Err(_) if on_disk != &OnDisk::AsBefore => {
            (if let OnDisk::Version(v) = on_disk { v.as_str() } else { current }, false, false)
        }
        Ok(PackageOutcome { upgraded: false, .. }) | Err(_) => (current, false, true),
    }
}

pub(super) async fn apply(socket: &Path, report: &Report) -> Result<()> {
    let exe = report.executable.as_deref().context(ictl_l10n::tr!("缺少安装路径", "missing installation path"))?;
    let latest =
        report.available_version.as_deref().context(ictl_l10n::tr!("缺少发布版本号", "missing release version"))?;
    ensure!(
        release::stable_tag(&format!("v{latest}")).is_some(),
        "{}",
        ictl_l10n::tr!("正式版的版本号不对", "invalid stable release version")
    );
    // with named instances, all of them go through the update (`fleet`): the viewers stopped (they hold the
    // maintenance lease while they run), the daemons once the exclusive lease is held, all started again afterwards
    // a record even without named instances: the default instance's services, to be started again by `update
    // recover` should this updater die after the package manager replaced the program. A state that can't be read
    // isn't taken for stopped
    let not_known = || {
        ictl_l10n::tr!(
            "查不了默认实例控制台的服务状态，没有升级",
            "The default instance's viewer service state can't be read; not updated"
        )
    };
    let default_viewer = match crate::service::viewer_find_checked() {
        Ok(Some(v)) => crate::service::state(&v).with_context(not_known)?,
        Ok(None) => false,
        Err(e) => bail!("{}（{e}）", not_known()),
    };
    let brew_prefix = (report.install_method == InstallMethod::Homebrew)
        .then(|| exe.ancestors().nth(4).and_then(Path::parent).map(Path::to_owned))
        .flatten();
    let mut fleet = Some(super::fleet::Fleet::begin_package(socket, latest, default_viewer).await?);
    // The default service of this installation, frozen before the package manager runs: `brew services`
    // knows only the job it wrote itself, so a launch agent or user unit `service install` wrote — pointing at
    // the Homebrew opt link — is the one to restart when the formula's job doesn't run
    let default_service = if report.install_method == InstallMethod::Homebrew
        && fleet.as_ref().is_some_and(|f| f.record.default_daemon)
    {
        match crate::service::find_checked().map_err(anyhow::Error::msg) {
            Ok(s) => s,
            Err(e) => {
                if let Some(f) = &fleet {
                    f.finish(true)?;
                }
                return Err(e);
            }
        }
    } else {
        None
    };
    // the default instance's viewer too: running, it would keep the exclusive lease from ever being had
    let paused = match super::transaction::pause_viewer(socket).await {
        Ok(p) => p,
        Err(e) => {
            if let Some(f) = &fleet {
                f.finish(true)?;
            }
            return Err(e);
        }
    };
    if let Some(f) = fleet.as_mut()
        && let Err(e) = f.stop_viewers().await
    {
        crate::service::resume_viewer(paused);
        let up = f.start_viewers().await;
        f.finish(up)?;
        return Err(e);
    }
    let members = fleet.as_ref().map(|f| f.members()).unwrap_or_default();
    if let Some(f) = fleet.as_mut() {
        f.package(brew_prefix)?;
    }
    let result = apply_package(socket, report, exe, latest, &members, default_service.as_ref()).await;
    crate::service::resume_viewer(paused);
    let Some(f) = fleet.as_mut() else {
        let outcome = result?;
        ensure!(
            !outcome.upgraded || outcome.restarted,
            "{}",
            ictl_l10n::tr!(
                "新版本已经装好，但默认后台服务未能确认重启成功：查看上方提示后手动重启",
                "The new version is installed, but the default background service couldn't be confirmed to restart: see the instructions above"
            )
        );
        return Ok(());
    };
    // A failed run may still have replaced the program — `apt-get` unpacks and then dies during
    // configuration — so what is installed now decides whether the record is kept for `update recover`
    let on_disk = match &result {
        Ok(_) => OnDisk::AsBefore,
        Err(_) => match install::detect(Some(exe)).version {
            Some(v) if v == env!("CARGO_PKG_VERSION") => OnDisk::AsBefore,
            Some(v) => OnDisk::Version(v),
            None => OnDisk::Unknown,
        },
    };
    // Only commit the fleet to `latest` and check named daemons against `latest` when the package manager actually
    // upgraded the package. If it reported no upgrade (or failed before replacing anything), bring named daemons
    // back on the current version.
    let (installed, mark_committed, default_restarted) =
        resolve_package_fleet_plan(&result, latest, env!("CARGO_PKG_VERSION"), &on_disk);
    let result = match (result, &on_disk) {
        (Err(e), OnDisk::AsBefore) => Err(e),
        (Err(e), _) => Err(e.context(ictl_l10n::tr!(
            "包管理器可能已经替换了程序：等它恢复正常后运行 iphone-control update recover",
            "The package manager may have replaced the program: once it is healthy again, run iphone-control update recover"
        ))),
        (ok, _) => ok,
    };
    if mark_committed {
        f.at(super::fleet::Phase::Committed)?;
    }
    if let Err(e) = f.start_daemons(installed).await {
        // what the package manager left isn't known: the record stays for `update recover`
        eprintln!("{e:#}");
        bail!(
            "{}",
            ictl_l10n::tr!(
                "命名实例的守护进程没有起来：查看后运行 iphone-control update recover",
                "The named instances' daemons didn't come up: look into it, then run iphone-control update recover"
            )
        );
    }
    let viewers_up = f.start_viewers().await;
    let clean = default_restarted && viewers_up;
    f.finish(clean)?;
    let _outcome = result?;
    ensure!(
        default_restarted,
        "{}",
        ictl_l10n::tr!(
            "新版本已经装好，但默认后台服务未能确认重启成功：查看上方提示后运行 iphone-control update recover",
            "The new version is installed, but the default background service couldn't be confirmed to restart: check the instructions above and run iphone-control update recover"
        )
    );
    ensure!(
        viewers_up,
        "{}",
        ictl_l10n::tr!(
            "程序已升级，但部分控制台未能恢复运行：查看上方输出后运行 iphone-control update recover",
            "The program was updated, but some viewers failed to start again: check the output above and run iphone-control update recover"
        )
    );
    Ok(())
}

/// The package manager's run, under the maintenance lock's exclusive lease, with the named daemons stopped once it
/// is held
async fn exclusive_package<T>(
    members: &[super::fleet::Member],
    run: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let exclusive = exclusive_within(Duration::from_secs(30)).await?;
    super::fleet::stop_daemons(members).await?;
    // leases refused until the package manager is seen done: by this updater just below, or by `update recover`
    // should this one die while the package manager goes on
    super::fleet::package_started()?;
    let r = run.await;
    super::fleet::package_done()?;
    drop(exclusive);
    r
}

/// The maintenance lock's exclusive lease, tried for a while: the package manager replaces the program only while
/// no client and no daemon works with a phone (docs/dev/multi-instance-plan.md 5.3)
async fn exclusive_within(wait: Duration) -> Result<ictl_fs::FileLock> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match ictl_protocol::maintenance::exclusive() {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => {
                return Err(anyhow::Error::new(e).context(ictl_l10n::tr!(
                    "正忙，没有升级：手机正被使用（控制台、MCP 或守护进程自己的工作），稍后再试",
                    "Busy, not updated: the phone is in use (the control page, MCP or the daemon's own work); try again shortly"
                )));
            }
        }
    }
}

async fn apply_package(
    socket: &Path,
    report: &Report,
    exe: &Path,
    latest: &str,
    members: &[super::fleet::Member],
    default: Option<&crate::service::Service>,
) -> Result<PackageOutcome> {
    match (report.install_method, report.availability) {
        (InstallMethod::Homebrew, Availability::BrewCheck) => {
            let cellar = exe
                .ancestors()
                .nth(4)
                .context(ictl_l10n::tr!("找不到 Homebrew 的 Cellar", "missing Homebrew Cellar"))?;
            let tap = tap().context(ictl_l10n::tr!("缺少 Homebrew tap", "missing Homebrew tap"))?;
            let brew = install::brew_program(cellar)
                .context(ictl_l10n::tr!("找不到 Homebrew 程序", "cannot locate the Homebrew executable"))?;
            let upgraded = exclusive_package(members, homebrew(&brew, cellar, tap, latest)).await?;
            let restarted = if upgraded { restart_homebrew(socket, latest, &brew, default).await } else { true };
            Ok(PackageOutcome { upgraded, restarted })
        }
        (InstallMethod::Debian, Availability::Available) => {
            let repo = publisher().context(ictl_l10n::tr!("缺少发布者", "missing release publisher"))?;
            let target =
                super::target().context(ictl_l10n::tr!("不支持的 Debian 架构", "unsupported Debian architecture"))?;
            let upgraded = exclusive_package(members, debian(repo, target, latest, exe)).await?;
            let restarted = if upgraded {
                let running = deb_service_running().await;
                restart(
                    socket,
                    latest,
                    running,
                    &["systemctl".as_ref(), "--user".as_ref(), "restart".as_ref(), "iphone-control".as_ref()],
                    "systemctl --user restart iphone-control",
                )
                .await
            } else {
                true
            };
            Ok(PackageOutcome { upgraded, restarted })
        }
        _ => bail!("{}", report.guidance),
    }
}

/// The .deb's systemd user service is running (only that unit: not a service the user wrote elsewhere)
async fn deb_service_running() -> bool {
    let Ok(out) = Command::new("systemctl")
        .args(["--user", "show", "iphone-control", "-p", "ActiveState", "-p", "FragmentPath"])
        .env("LC_ALL", "C")
        .stderr(Stdio::null())
        .output()
        .await
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    out.status.success()
        && text.lines().any(|l| l == "ActiveState=active")
        && text.lines().any(|l| l == format!("FragmentPath={DEB_UNIT}"))
}

/// `brew services` runs the formula's service. Older Homebrew without `services info --json` counts as not running
async fn brew_service_running(brew: &Path) -> bool {
    let Ok(out) = Command::new(brew)
        .args(["services", "info", "iphone-control", "--json"])
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .stderr(Stdio::null())
        .output()
        .await
    else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .ok()
        .and_then(|v| v.get(0)?.get("running")?.as_bool())
        .unwrap_or(false)
}

/// Restarts the background service if it was `running` and waits until the daemon answers with `version`.
/// Returns `true` when the service was not running or confirmed healthy on `version`, `false` otherwise.
async fn restart(socket: &Path, version: &str, running: bool, cmd: &[&std::ffi::OsStr], by_hand: &str) -> bool {
    let ok = restart_daemon(socket, version, running, cmd, by_hand).await;
    // the control page's own service runs the old program until it starts again
    crate::service::restart_viewer_if_running();
    ok
}

async fn restart_daemon(socket: &Path, version: &str, running: bool, cmd: &[&std::ffi::OsStr], by_hand: &str) -> bool {
    if !running {
        println!(
            "{}",
            ictl_l10n::tr!(
                "后台服务没有在运行，不用重启。Viewer 和 MCP 客户端下次启动时用新版本。",
                "The background service isn't running, so nothing to restart. Viewer and MCP clients use the new version when they next start."
            )
        );
        return true;
    }
    println!("{}", ictl_l10n::tr!("正在重启后台服务…", "Restarting the background service…"));
    let restarted = match Command::new(cmd[0]).args(&cmd[1..]).status().await {
        Ok(s) if s.success() => wait_for_daemon(socket, version, Duration::from_secs(60)).await,
        _ => false,
    };
    restart_reported(restarted, version, by_hand);
    restarted
}

/// Says whether the restart worked, and what to run by hand when it can't be confirmed
fn restart_reported(restarted: bool, version: &str, by_hand: &str) {
    if restarted {
        println!(
            "{}",
            ictl_l10n::trf!(
                "后台服务已在运行 {version}。重新打开 Viewer、重连 MCP 客户端后它们也会用新版本。",
                "The background service now runs {version}. Reopen Viewer and reconnect MCP clients to use it there too."
            )
        );
    } else {
        println!(
            "{}",
            ictl_l10n::trf!(
                "新版本已经装好，但后台服务没能确认重启成功。请运行：{by_hand}",
                "The new version is installed, but the background service couldn't be confirmed to restart. Run: {by_hand}"
            )
        );
    }
}

/// What a Homebrew upgrade must restart: the formula's own `brew services` job, or the default service
/// this installation's CLI wrote — pointing at the Homebrew opt link, invisible to `brew services info` — when
/// that one was running. Nothing: neither runs
#[derive(Debug, PartialEq)]
enum HomebrewRestart {
    Formula,
    Own,
    Nothing,
}

fn homebrew_restart(brew_running: bool, default: Option<&crate::service::Service>) -> HomebrewRestart {
    if brew_running {
        HomebrewRestart::Formula
    } else {
        default.map_or(HomebrewRestart::Nothing, |_| HomebrewRestart::Own)
    }
}

/// Restarts the default daemon after a Homebrew upgrade, through the manager that runs it: `brew services
/// restart` reaches only the job it wrote itself, so the service `service install` wrote is restarted through its
/// own manager, and only a daemon answering with `latest` counts
async fn restart_homebrew(socket: &Path, latest: &str, brew: &Path, default: Option<&crate::service::Service>) -> bool {
    match homebrew_restart(brew_service_running(brew).await, default) {
        HomebrewRestart::Own => restart_own(socket, latest, default.expect("checked")).await,
        HomebrewRestart::Formula => {
            restart(
                socket,
                latest,
                true,
                &[brew.as_os_str(), "services".as_ref(), "restart".as_ref(), "iphone-control".as_ref()],
                "brew services restart iphone-control",
            )
            .await
        }
        HomebrewRestart::Nothing => restart(socket, latest, false, &[], "").await,
    }
}

/// The default service `service install` wrote, restarted through its own manager now that the Homebrew link it
/// starts through points at the new version; only a daemon answering with `version` counts
async fn restart_own(socket: &Path, version: &str, s: &crate::service::Service) -> bool {
    println!("{}", ictl_l10n::tr!("正在重启后台服务…", "Restarting the background service…"));
    let restarted =
        crate::service::restart(s).is_ok() && wait_for_daemon(socket, version, Duration::from_secs(60)).await;
    restart_reported(restarted, version, "iphone-control service restart");
    // the control page's own service runs the old program until it starts again
    crate::service::restart_viewer_if_running();
    restarted
}

async fn wait_for_daemon(socket: &Path, version: &str, within: Duration) -> bool {
    let end = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < end {
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(2), ictl_protocol::daemon_snapshot(socket)).await
            && s.version.as_deref() == Some(version)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

async fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().await.with_context(|| {
        ictl_l10n::trf!("启动 {} 失败", "starting {}", cmd.as_std().get_program().to_string_lossy())
    })?;
    ensure!(status.success(), "{}: {status}", cmd.as_std().get_program().to_string_lossy());
    Ok(())
}

async fn output(cmd: &mut Command) -> Result<String> {
    let result = cmd.stderr(Stdio::inherit()).output().await.with_context(|| {
        ictl_l10n::trf!("启动 {} 失败", "starting {}", cmd.as_std().get_program().to_string_lossy())
    })?;
    ensure!(result.status.success(), "{}: {}", cmd.as_std().get_program().to_string_lossy(), result.status);
    Ok(String::from_utf8(result.stdout)?)
}

/// True when it upgraded (false: Homebrew already had `latest`)
async fn homebrew(brew: &Path, cellar: &Path, tap: &str, latest: &str) -> Result<bool> {
    let formula = format!("{tap}/iphone-control");
    let active = cellar
        .parent()
        .context(ictl_l10n::tr!("Homebrew 的安装前缀不对", "invalid Homebrew prefix"))?
        .join("opt/iphone-control/bin/iphone-control");
    let installed = || {
        active.canonicalize().ok().and_then(|exe| install::brew_keg(&exe, cellar, tap)).context(ictl_l10n::tr!(
            "Homebrew 当前启用的版本和这个安装、tap 对不上",
            "Homebrew's active keg does not match this installation and tap"
        ))
    };
    let before = semver::Version::parse(&installed()?)?;
    if before >= semver::Version::parse(latest)? {
        println!("{}", ictl_l10n::trf!("Homebrew 当前版本为 {before}。", "Homebrew already has {before}."));
        return Ok(false);
    }
    run(Command::new(brew).arg("update")).await?;
    // Use exactly the metadata refreshed above for the check and upgrade.
    let cmd = || {
        let mut c = Command::new(brew);
        c.env("HOMEBREW_NO_AUTO_UPDATE", "1");
        c
    };
    let info = output(cmd().args(["info", "--formula", "--json=v2", &formula])).await?;
    let info: serde_json::Value = serde_json::from_str(&info)?;
    let f = &info["formulae"][0];
    ensure!(
        f["full_name"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(&formula)),
        "{}",
        ictl_l10n::tr!("Homebrew formula 的身份变了", "Homebrew formula identity changed")
    );
    ensure!(f["pinned"] == false, "{}", tr!("Homebrew 已固定此版本。", "This formula is pinned in Homebrew."));
    ensure!(
        f["versions"]["stable"] == latest,
        "{}",
        ictl_l10n::trf!(
            "Homebrew tap 尚未提供目标版本 {latest}。",
            "The Homebrew tap does not offer version {latest} yet."
        )
    );
    run(cmd().args(["upgrade", "--formula", &formula])).await?;
    ensure!(
        installed()? == latest,
        "{}",
        ictl_l10n::trf!("Homebrew 没有启用 {latest}", "Homebrew did not activate {latest}")
    );
    println!("{}", ictl_l10n::trf!("Homebrew 已升级至 {latest}。", "Homebrew upgraded to {latest}."));
    Ok(true)
}

fn check_deb_metadata<'a>(fields: &'a str, version: &str, arch: &str) -> Result<&'a str> {
    let mut lines = fields.lines();
    let (name, package_version, architecture) = (lines.next(), lines.next(), lines.next());
    let package_version =
        package_version.context(ictl_l10n::tr!("缺少 Debian 包的版本号", "missing Debian package version"))?;
    // cargo-deb adds its Debian revision to the upstream package version.
    ensure!(
        name == Some("iphone-control")
            && architecture == Some(arch)
            && lines.next().is_none()
            && (package_version == version || package_version.strip_suffix("-1") == Some(version)),
        "{}",
        ictl_l10n::trf!(
            "Debian 包的信息和 iphone-control {version} {arch} 对不上",
            "Debian package metadata does not match iphone-control {version} {arch}"
        )
    );
    Ok(package_version)
}

async fn inspect_deb(path: &Path, latest: &str, arch: &str) -> Result<String> {
    let fields = output(
        Command::new("/usr/bin/dpkg-deb")
            .args(["--showformat=${Package}\\n${Version}\\n${Architecture}\\n", "--show"])
            .arg(path),
    )
    .await?;
    Ok(check_deb_metadata(&fields, latest, arch)?.to_owned())
}

async fn check_apt_candidate(apt_cache: &mut Command, path: &Path, deb_version: &str) -> Result<()> {
    // A direct .deb argument selects that version explicitly; also honor local
    // APT priorities as if the verified file were a package source.
    let policy =
        output(apt_cache.env("LC_ALL", "C").arg("--with-source").arg(path).args(["policy", "iphone-control"])).await?;
    let candidate = policy.lines().find_map(|line| line.trim().strip_prefix("Candidate: "));
    ensure!(
        candidate == Some(deb_version),
        "{}",
        ictl_l10n::trf!("APT 本机策略未选择 {deb_version}。", "Local APT policy did not select {deb_version}.")
    );
    Ok(())
}

/// True when it upgraded (false: APT already had `latest`)
async fn debian(repo: &str, target: &str, latest: &str, exe: &Path) -> Result<bool> {
    let asset =
        deb_asset(latest, target).context(ictl_l10n::tr!("不支持的 Debian 架构", "unsupported Debian architecture"))?;
    let arch = asset
        .rsplit_once('_')
        .and_then(|(_, s)| s.strip_suffix(".deb"))
        .context(ictl_l10n::tr!("Debian 包的文件名不对", "invalid Debian asset name"))?;
    let client = archive::client()?;
    let signed = archive::signed_manifest(&client, repo, target, latest, &asset).await?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?.join(&asset);
    let url = format!("https://github.com/{repo}/releases/download/v{latest}/{asset}");
    archive::download(&client, &url, signed.size, File::create_new(&path)?).await?;
    ensure!(
        path.metadata()?.len() == signed.size && digest(&path)? == signed.sha256,
        "{}",
        ictl_l10n::tr!("Debian 包和它的签名清单对不上", "Debian package does not match its signed manifest")
    );
    let deb_version = inspect_deb(&path, latest, arch).await?;
    let current = install::detect(Some(exe));
    ensure!(
        current.method == InstallMethod::Debian,
        "{}",
        ictl_l10n::tr!("Debian 包的归属变了", "Debian package ownership changed")
    );
    let current = semver::Version::parse(
        &current.version.context(ictl_l10n::tr!("读不到已安装的 Debian 包版本", "missing installed Debian version"))?,
    )?;
    if current >= semver::Version::parse(latest)? {
        println!("{}", ictl_l10n::trf!("APT 当前版本为 {current}。", "APT already has {current}."));
        return Ok(false);
    }
    let held = output(Command::new("/usr/bin/apt-mark").args(["showhold", "iphone-control"])).await?;
    ensure!(held.trim().is_empty(), "{}", tr!("APT 已锁定 iphone-control。", "iphone-control is on hold in APT."));

    check_apt_candidate(&mut Command::new("/usr/bin/apt-cache"), &path, &deb_version).await?;
    // Make APT reject late downgrades, removals or hold changes while it owns
    // its locks, even if the package state changed during the sudo prompt.
    run(Command::new("/usr/bin/sudo")
        .args([
            "/usr/bin/apt-get",
            "install",
            "--only-upgrade",
            "--assume-yes",
            "--no-remove",
            "-o",
            "APT::Get::allow-downgrades=false",
            "-o",
            "APT::Get::allow-change-held-packages=false",
            "-o",
            "APT::Ignore-Hold=false",
            "-o",
            "APT::Get::force-yes=false",
        ])
        .arg(&path))
    .await?;
    let installed = install::detect(Some(exe));
    ensure!(
        installed.method == InstallMethod::Debian && installed.version.as_deref() == Some(latest),
        "{}",
        ictl_l10n::trf!("APT 没有装上 {latest}", "APT did not install {latest}")
    );
    println!("{}", ictl_l10n::trf!("APT 已升级至 {latest}。", "APT upgraded to {latest}."));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn brew_upgrades_the_exact_active_formula_only_after_the_tap_is_ready() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().canonicalize().unwrap();
        let cellar = prefix.join("Cellar");
        let rack = cellar.join("iphone-control");
        let tap = "example/tools";
        for version in ["1.2.2", "1.2.3"] {
            let keg = rack.join(version);
            std::fs::create_dir_all(keg.join("bin")).unwrap();
            std::fs::write(keg.join("bin/iphone-control"), b"").unwrap();
            std::fs::write(keg.join("INSTALL_RECEIPT.json"), br#"{"source":{"tap":"example/tools"}}"#).unwrap();
        }
        std::fs::create_dir(prefix.join("opt")).unwrap();
        let active = prefix.join("opt/iphone-control");
        symlink(rack.join("1.2.2"), &active).unwrap();
        let brew = prefix.join("brew");
        std::fs::write(
            &brew,
            r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$*" in
    update) ;;
    "info --formula --json=v2 example/tools/iphone-control") cat info ;;
    "upgrade --formula example/tools/iphone-control")
        touch attempted
        test -f allow || exit 17
        rm opt/iphone-control
        ln -s "$PWD/Cellar/iphone-control/1.2.3" opt/iphone-control ;;
    *) exit 12 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o755)).unwrap();
        let set_info = |formula, version, pinned| {
            let info =
                serde_json::json!({"formulae":[{"full_name":formula, "versions":{"stable":version}, "pinned":pinned}]});
            std::fs::write(prefix.join("info"), info.to_string()).unwrap();
        };
        for (name, version, pinned) in [
            ("other/tools/iphone-control", "1.2.3", false),
            ("example/tools/iphone-control", "1.2.2", false),
            ("example/tools/iphone-control", "1.2.3", true),
        ] {
            set_info(name, version, pinned);
            assert!(homebrew(&brew, &cellar, tap, "1.2.3").await.is_err());
            assert!(!prefix.join("attempted").exists());
        }
        set_info("example/tools/iphone-control", "1.2.3", false);
        let err = homebrew(&brew, &cellar, tap, "1.2.3").await.unwrap_err();
        assert!(err.to_string().contains("17"));
        std::fs::write(prefix.join("allow"), b"").unwrap();
        assert!(homebrew(&brew, &cellar, tap, "1.2.3").await.unwrap(), "upgraded");
        assert_eq!(active.canonicalize().unwrap(), rack.join("1.2.3"));
        assert!(!homebrew(&brew, &cellar, tap, "1.2.3").await.unwrap(), "already there: nothing to restart");
    }

    #[test]
    fn package_fleet_plan_only_commits_and_targets_latest_when_upgraded() {
        assert_eq!(
            resolve_package_fleet_plan(
                &Ok(PackageOutcome { upgraded: true, restarted: true }),
                "0.4.0",
                "0.3.8",
                &OnDisk::AsBefore
            ),
            ("0.4.0", true, true)
        );
        assert_eq!(
            resolve_package_fleet_plan(
                &Ok(PackageOutcome { upgraded: true, restarted: false }),
                "0.4.0",
                "0.3.8",
                &OnDisk::AsBefore
            ),
            ("0.4.0", false, false)
        );
        // Package manager reported nothing upgraded: do NOT mark fleet Committed or require daemons on `latest`.
        assert_eq!(
            resolve_package_fleet_plan(
                &Ok(PackageOutcome { upgraded: false, restarted: true }),
                "0.4.0",
                "0.3.8",
                &OnDisk::AsBefore
            ),
            ("0.3.8", false, true)
        );
        // A failure that left the program as it was: the same, the record can go.
        assert_eq!(
            resolve_package_fleet_plan(&Err(anyhow::anyhow!("apt failed")), "0.4.0", "0.3.8", &OnDisk::AsBefore),
            ("0.3.8", false, true)
        );
        // A failed run that had already replaced the program: the record stays in `Phase::Package` for
        // `update recover`, and the daemons are checked against what is on disk now
        assert_eq!(
            resolve_package_fleet_plan(
                &Err(anyhow::anyhow!("dpkg interrupted")),
                "0.4.0",
                "0.3.8",
                &OnDisk::Version("0.4.0".into())
            ),
            ("0.4.0", false, false)
        );
        assert_eq!(
            resolve_package_fleet_plan(&Err(anyhow::anyhow!("dpkg interrupted")), "0.4.0", "0.3.8", &OnDisk::Unknown),
            ("0.3.8", false, false)
        );
    }

    /// `brew services info` knows only the job `brew services` wrote, so the daemon `service install`
    /// started (a launch agent pointing at the opt link) is still restarted when the formula's job is idle
    #[test]
    fn homebrew_restarts_the_cli_s_own_service_when_the_formula_job_is_idle() {
        let own = crate::service::Service::Launchd {
            label: "io.github.derrors.iphone-control".into(),
            plist: std::path::PathBuf::from("/Users/u/Library/LaunchAgents/io.github.derrors.iphone-control.plist"),
            ours: true,
        };
        assert_eq!(homebrew_restart(false, Some(&own)), HomebrewRestart::Own, "the CLI's service runs it");
        assert_eq!(homebrew_restart(true, Some(&own)), HomebrewRestart::Formula, "the formula's job runs it");
        assert_eq!(homebrew_restart(true, None), HomebrewRestart::Formula);
        assert_eq!(homebrew_restart(false, None), HomebrewRestart::Nothing, "nothing runs");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inspect_a_real_deb_archive_before_install() {
        let dpkg = Path::new("/usr/bin/dpkg-deb");
        // Non-Debian Linux hosts need no Debian tools.
        if !dpkg.exists() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("pkg");
        let data = root.join("DEBIAN");
        std::fs::create_dir_all(&data).unwrap();
        let arch = output(Command::new("/usr/bin/dpkg").arg("--print-architecture")).await.unwrap();
        let arch = arch.trim();
        let fields = format!(
            "Package: iphone-control\nVersion: 1.2.3-1\nArchitecture: {arch}\nMaintainer: Test <test@example.org>\nDescription: Local update test\n"
        );
        std::fs::write(data.join("control"), fields).unwrap();
        let path = temp.path().join(format!("iphone-control_1.2.3_{arch}.deb"));
        run(Command::new(dpkg).arg("--build").arg(&root).arg(&path)).await.unwrap();
        assert_eq!(inspect_deb(&path, "1.2.3", arch).await.unwrap(), "1.2.3-1");
        assert!(inspect_deb(&path, "1.3.0", arch).await.is_err());
        assert!(inspect_deb(&path, "1.2.3", "wrong-arch").await.is_err());

        // Use APT's actual policy engine with an empty package inventory. A
        // negative version pin must win even though we supply a valid local file.
        let empty = temp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let prefs = temp.path().join("preferences");
        std::fs::write(&prefs, b"").unwrap();
        let policy = || {
            let mut cmd = Command::new("/usr/bin/apt-cache");
            for option in [
                "Dir::State::status=/dev/null".to_owned(),
                "Dir::Etc::sourcelist=/dev/null".to_owned(),
                format!("Dir::Etc::sourceparts={}", empty.display()),
                format!("Dir::Etc::preferences={}", prefs.display()),
                format!("Dir::Etc::preferencesparts={}", empty.display()),
            ] {
                cmd.arg("-o").arg(option);
            }
            cmd
        };
        check_apt_candidate(&mut policy(), &path, "1.2.3-1").await.unwrap();
        std::fs::write(&prefs, "Package: iphone-control\nPin: version 1.2.3-1\nPin-Priority: -1\n").unwrap();
        assert!(check_apt_candidate(&mut policy(), &path, "1.2.3-1").await.is_err());
    }

    #[test]
    fn deb_metadata_must_match_the_release_and_host() {
        let fields = "iphone-control\n1.2.3-1\narm64\n";
        check_deb_metadata(fields, "1.2.3", "arm64").unwrap();
        for bad in [
            fields.replace("iphone-control", "other"),
            fields.replace("1.2.3", "1.2.2"),
            fields.replace("arm64", "amd64"),
        ] {
            assert!(check_deb_metadata(&bad, "1.2.3", "arm64").is_err());
        }
    }
}
