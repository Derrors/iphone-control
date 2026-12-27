//! Run checks outside the daemon so that stopping the daemon cannot kill its updater.
//! The launcher selects the *old* executable for crash recovery, even if the new one cannot start.
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

#[cfg(unix)]
use crate::shell_quote;
use crate::{self as update, envfile, service};

#[cfg(unix)]
const LABEL: &str = "io.github.iphone-control.updates";
#[cfg(unix)]
const TIMER: &str = "iphone-control-updates.timer";
#[cfg(unix)]
const UNIT: &str = "iphone-control-updates.service";

pub fn set_policy(socket: &Path, policy: update::Policy) -> Result<()> {
    let _locks = configuration_locks()?;
    update::set_policy(policy)?;
    if let Err(e) = configure_job(socket, policy) {
        // A partial timer install must not later run with unintended permission to replace files.
        update::set_policy(update::Policy::Manual)?;
        // and what was written of it goes (only ours: the same owner check as any change; a job already running is
        // left to finish), or a launcher and a unit half set up stay behind
        if let Err(cleanup) = configure_job(socket, update::Policy::Manual) {
            tracing::debug!("removing a partial update job: {cleanup:#}");
        }
        bail!(
            "{}",
            ictl_l10n::trf!(
                "更新策略已改为手动：配置不了自动更新任务：{e:#}",
                "Update policy is manual; could not configure the user job: {e:#}"
            )
        )
    }
    println!(
        "{}: {}",
        ictl_l10n::tr!("更新策略", "Update policy"),
        serde_json::to_value(policy)?.as_str().unwrap_or("manual")
    );
    Ok(())
}

fn lock_schedule_in(config: &Path) -> Result<ictl_fs::FileLock> {
    ictl_fs::ensure_private_dir(config)?;
    ictl_fs::FileLock::lock_exclusive(&config.join("update-schedule.lock"))
        .context(ictl_l10n::tr!("锁不住自动更新的设置", "could not lock the update schedule"))
}

// Keep concurrent policy writes and service-manager changes in the same order. The shared
// maintenance lease also prevents launchctl bootout from terminating an active replacement.
fn configuration_locks() -> Result<(ictl_fs::FileLock, ictl_fs::FileLock)> {
    let lock = lock_schedule_in(&envfile::config_dir())?;
    Ok((lock, ictl_protocol::maintenance::shared()?))
}

pub fn configure(socket: &Path) -> Result<()> {
    let _locks = configuration_locks()?;
    configure_job(socket, update::cached()?.policy)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().context(ictl_l10n::tr!("自动更新任务的路径不对", "invalid job path"))?)?;
    crate::write_atomic(path, bytes)
}

#[cfg(unix)]
fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program).args(args).output()?;
    ensure!(
        output.status.success(),
        "{program} {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn path_str(path: &Path) -> Result<&str> {
    let s = path.to_str().context(ictl_l10n::tr!("自动更新任务的路径不是 UTF-8", "non UTF-8 update job path"))?;
    ensure!(
        path.is_absolute() && !s.contains(['\r', '\n']),
        "{}",
        ictl_l10n::tr!("自动更新任务的路径要是绝对路径", "expected an absolute update job path")
    );
    Ok(s)
}

#[cfg(unix)]
fn launcher(exe: &Path, socket: &Path, config: &Path) -> Result<String> {
    let exe = shell_quote(path_str(exe)?);
    let sock = shell_quote(path_str(socket)?);
    let xdg = shell_quote(path_str(config.parent().context(ictl_l10n::tr!("找不到配置目录", "missing config home"))?)?);
    // launchd and the interactive shell often have different XDG environments. The timer
    // must see the same release cache as Viewer, including a custom cache location.
    let mut xdg_env = String::new();
    for name in ["XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"] {
        if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
            let value = shell_quote(path_str(Path::new(&value))?);
            xdg_env.push_str(&format!("export {name}={value}\n"));
        }
    }
    Ok(format!(
        "#!/bin/sh\n# iphone-control update job\nexe={exe}\nsocket={sock}\nexport XDG_CONFIG_HOME={xdg}\n{xdg_env}\
        state=\"${{exe%/*}}/.iphone-control-update\"\n\
        if [ -f \"$state/transaction.json\" ]; then exec \"$state/recovery\" --socket \"$socket\" update recover --scheduled; fi\n\
        exec \"$exe\" --socket \"$socket\" update run\n"
    ))
}

#[cfg(unix)]
fn systemd_path(path: &Path) -> Result<String> {
    Ok(format!(
        "\"{}\"",
        path_str(path)?.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$")
    ))
}

/// The same launcher as a command file, run hourly by Task Scheduler (`task_win`)
#[cfg(windows)]
fn configure_job(socket: &Path, policy: update::Policy) -> Result<()> {
    use crate::task_win;
    const NAME: &str = "iphone-control-updates";
    const LAUNCHER: &str = "update-job.cmd";
    let launcher_file = envfile::config_dir().join(LAUNCHER);
    let exe = service::stable_exe()?;
    let owner = format!("set \"exe={}\"", command_value(&exe)?);
    let there = launcher_file.try_exists()?;
    // A second checkout or a stale PATH entry must not remove or hijack another installation's job.
    ensure!(
        !there || fs::read_to_string(&launcher_file)?.lines().nth(3) == Some(owner.as_str()),
        "{}",
        ictl_l10n::tr!("自动更新任务属于另一个程序", "the updater job belongs to a different executable")
    );
    if policy == update::Policy::Manual {
        if there || task_win::definition(NAME).try_exists()? {
            // a job already running is left to finish
            task_win::unregister(NAME)?;
            match fs::remove_file(&launcher_file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        return Ok(());
    }
    // Task Scheduler runs what is in it
    ictl_fs::ensure_private_dir(&envfile::config_dir())?;
    write_file(&launcher_file, launcher(&exe, socket, &task_win::log_file(NAME))?.as_bytes())?;
    let arguments = format!("--headless cmd.exe /d /c {LAUNCHER}");
    task_win::register(NAME, &arguments, task_win::When::Hourly)?;
    ensure!(task_win::run_now(NAME), "{}", ictl_l10n::tr!("启动不了自动更新任务", "can't start the update job"));
    Ok(())
}

/// A path for a command file's `set "NAME=…"`: `%` would be read there (a quote can't be in a path)
#[cfg(windows)]
fn command_value(path: &Path) -> Result<&str> {
    let s = path_str(path)?;
    ensure!(
        !s.contains(['%', '"']),
        "{}",
        ictl_l10n::trf!("路径里有特殊字符：{s}", "special characters in the path: {s}")
    );
    Ok(s)
}

#[cfg(windows)]
fn launcher(exe: &Path, socket: &Path, log: &Path) -> Result<String> {
    let mut env = String::new();
    for name in ["XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"] {
        if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
            env.push_str(&format!("set \"{name}={}\"\r\n", command_value(Path::new(&value))?));
        }
    }
    let state = exe.with_file_name(".iphone-control-update");
    // read as UTF-8 from the second line on
    Ok(format!(
        "@echo off\r\n%SystemRoot%\\System32\\chcp.com 65001 >nul\r\nrem iphone-control update job\r\nset \"exe={}\"\r\n\
         set \"socket={}\"\r\nset \"state={}\"\r\nset \"log={}\"\r\n{env}\
         if exist \"%state%\\transaction.json\" goto recover\r\n\
         \"%exe%\" --socket \"%socket%\" update run >>\"%log%\" 2>&1 & exit /b\r\n\
         :recover\r\n\"%state%\\recovery.exe\" --socket \"%socket%\" update recover --scheduled >>\"%log%\" 2>&1\r\n",
        command_value(exe)?,
        command_value(socket)?,
        command_value(&state)?,
        command_value(log)?,
    ))
}

#[cfg(unix)]
fn configure_job(socket: &Path, policy: update::Policy) -> Result<()> {
    let config = envfile::config_dir();
    let launcher_file = config.join("update-job.sh");
    let mac = cfg!(target_os = "macos");
    let jobs = if mac {
        envfile::home().join("Library/LaunchAgents")
    } else {
        config.parent().context(ictl_l10n::tr!("找不到配置目录", "missing config home"))?.join("systemd/user")
    };
    let job = jobs.join(if mac { format!("{LABEL}.plist") } else { UNIT.into() });
    let timer = jobs.join(TIMER);
    let owner = format!("exe={}", shell_quote(path_str(&service::stable_exe()?)?));
    let enabled = policy != update::Policy::Manual;
    // A second checkout or a stale PATH entry must not remove or hijack another installation's job.
    if launcher_file.try_exists()? {
        ensure!(
            fs::read_to_string(&launcher_file)?.lines().nth(2) == Some(owner.as_str()),
            "{}",
            ictl_l10n::tr!("自动更新任务属于另一个程序", "the updater job belongs to a different executable")
        );
    } else {
        ensure!(
            !job.try_exists()? && (mac || !timer.try_exists()?),
            "{}",
            ictl_l10n::tr!("已经有一个认不出来的自动更新任务", "an unrecognized update job already exists")
        );
        if !enabled {
            return Ok(());
        }
    }
    ensure!(
        !ictl_protocol::running_as_root(),
        "{}",
        ictl_l10n::tr!("只支持用户级的自动更新任务", "only user update jobs are supported")
    );
    if enabled {
        write_file(&launcher_file, launcher(&service::stable_exe()?, socket, &config)?.as_bytes())?;
    }
    // Unloading the job when turning it off is tried, not required: when the service manager can't be reached (no
    // user session: often why setting the job up just failed) the files written here still go, and the error is
    // reported after that
    let mut unload: Result<()> = Ok(());
    if mac {
        let domain = format!("gui/{}", ictl_fs::unixfs::geteuid());
        let id = format!("{domain}/{LABEL}");
        let loaded = Command::new("launchctl").args(["print", &id]).env("LC_ALL", "C").output()?;
        let loaded = if loaded.status.success() {
            let listing = std::str::from_utf8(&loaded.stdout)?;
            let path = listing.lines().find_map(|line| line.strip_prefix('\t')?.strip_prefix("path = "));
            ensure!(
                path.map(Path::new) == Some(&job),
                "{}",
                ictl_l10n::tr!("launchd 载入的是另一个自动更新 plist", "launchd loaded a different updater plist")
            );
            true
        } else {
            false
        };
        if enabled {
            let mut xml = Vec::new();
            plist::to_writer_xml(
                &mut xml,
                &serde_json::json!({
                    "Label": LABEL, "ProgramArguments": ["/bin/sh", path_str(&launcher_file)?],
                    "StartInterval": 3600, "RunAtLoad": true,
                }),
            )?;
            if loaded && job.try_exists()? && fs::read(&job)? == xml {
                return Ok(());
            }
            if loaded {
                run("launchctl", &["bootout", &id])?;
            }
            write_file(&job, &xml)?;
            run("launchctl", &["bootstrap", &domain, path_str(&job)?])?;
        } else if loaded {
            unload = run("launchctl", &["bootout", &id]);
        }
    } else if enabled {
        let unit = format!(
            "[Unit]\nDescription=Check iphone-control updates\n[Service]\nType=oneshot\nExecStart=/bin/sh {}\n",
            systemd_path(&launcher_file)?
        );
        write_file(&job, unit.as_bytes())?;
        write_file(&timer, b"[Unit]\nDescription=Check iphone-control updates when due\n[Timer]\nOnActiveSec=1min\nOnUnitActiveSec=1h\n[Install]\nWantedBy=timers.target\n")?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", TIMER])?;
    } else if timer.try_exists()? {
        // Do not stop an already-running replacement. Manual prevents the next one.
        unload = run("systemctl", &["--user", "disable", "--now", TIMER]);
    }
    if !enabled {
        let mut files = vec![job, launcher_file];
        if !mac {
            files.push(timer);
        }
        for f in files {
            if f.try_exists()? {
                fs::remove_file(f)?;
            }
        }
        if !mac {
            let reload = run("systemctl", &["--user", "daemon-reload"]);
            unload = unload.and(reload);
        }
    }
    unload
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing in a path becomes a line, a variable or the end of a string of the command file
    #[cfg(windows)]
    #[test]
    fn a_command_file_takes_plain_paths_only() {
        assert_eq!(command_value(Path::new(r"C:\Users\Jo & Sam")).unwrap(), r"C:\Users\Jo & Sam");
        for bad in ["C:\\a\r\ncalc", "C:\\a\ncalc", "C:\\%TEMP%", "C:\\a\"b", "relative"] {
            assert!(command_value(Path::new(bad)).is_err(), "{bad:?}");
        }
    }
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    #[test]
    fn configuration_worker() {
        let Some(test_home) = std::env::var_os("ICTL_TEST_SCHEDULE_HOME") else { return };
        let home = Path::new(&test_home);
        assert_eq!(envfile::home(), home);
        let socket = home.join("daemon.sock");
        let lease = ictl_protocol::maintenance::exclusive().unwrap();
        assert!(configure(&socket).is_err());
        assert!(set_policy(&socket, update::Policy::Manual).is_err());
        assert!(!envfile::config_dir().join("update-job.sh").exists());
        drop(lease);

        configure_job(&socket, update::Policy::Notify).unwrap();
        configure_job(&socket, update::Policy::Notify).unwrap();
        let calls = fs::read_to_string(home.join("manager.log")).unwrap();
        assert!(!calls.contains("bootout") && !calls.contains("disable"));
        if cfg!(target_os = "macos") {
            assert_eq!(calls.matches("bootstrap").count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn configuring_jobs_respects_maintenance_and_leaves_an_active_job_running() {
        if ictl_protocol::running_as_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let (name, script) = if cfg!(target_os = "macos") {
            (
                "launchctl",
                r#"#!/bin/sh
echo "$1" >> "$HOME/manager.log"
case "$1" in
print) [ -f "$HOME/loaded" ] || exit 1
       printf '\tpath = %s\n' "$HOME/Library/LaunchAgents/io.github.iphone-control.updates.plist" ;;
bootstrap) : > "$HOME/loaded";;
*) exit 1;;
esac
"#,
            )
        } else {
            ("systemctl", "#!/bin/sh\necho \"$*\" >> \"$HOME/manager.log\"\n")
        };
        let manager = home.join(name);
        fs::write(&manager, script).unwrap();
        fs::set_permissions(&manager, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "schedule::tests::configuration_worker"])
            .env("HOME", home)
            .env("ICTL_TEST_SCHEDULE_HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("PATH", home)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Run with a service manager that fails: setting the job up fails, and so does unloading it again in the
    /// rollback [`set_policy`] does, yet nothing written for the job is left (a development build can't set a policy
    /// other than manual, so the two steps are taken here)
    #[cfg(unix)]
    #[test]
    fn failed_configuration_worker() {
        let Some(test_home) = std::env::var_os("ICTL_TEST_SCHEDULE_FAILING_HOME") else { return };
        let home = Path::new(&test_home);
        assert_eq!(envfile::home(), home);
        let socket = home.join("daemon.sock");
        assert!(configure_job(&socket, update::Policy::Notify).is_err());
        assert!(configure_job(&socket, update::Policy::Manual).is_err(), "unloading failed too, and says so");
        let calls = fs::read_to_string(home.join("manager.log")).unwrap();
        let config = envfile::config_dir();
        let mut left = vec![config.join("update-job.sh")];
        if cfg!(target_os = "macos") {
            assert!(calls.contains("bootout"), "{calls}");
            left.push(home.join("Library/LaunchAgents").join(format!("{LABEL}.plist")));
        } else {
            assert!(calls.contains("disable"), "{calls}");
            let jobs = config.parent().unwrap().join("systemd/user");
            left.extend([jobs.join(UNIT), jobs.join(TIMER)]);
        }
        for f in left {
            assert!(!f.exists(), "{} left behind ({calls})", f.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_job_setup_leaves_nothing_behind() {
        if ictl_protocol::running_as_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        // the job is written and loaded, then the manager fails: starting it, and unloading it again
        let (name, script) = if cfg!(target_os = "macos") {
            (
                "launchctl",
                r#"#!/bin/sh
echo "$1" >> "$HOME/manager.log"
case "$1" in
print) [ -f "$HOME/loaded" ] || exit 1
       printf '\tpath = %s\n' "$HOME/Library/LaunchAgents/io.github.iphone-control.updates.plist" ;;
bootstrap) : > "$HOME/loaded"; exit 1;;
*) exit 1;;
esac
"#,
            )
        } else {
            (
                "systemctl",
                "#!/bin/sh\necho \"$*\" >> \"$HOME/manager.log\"\ncase \"$2\" in enable|disable) exit 1;; esac\n",
            )
        };
        let manager = home.join(name);
        fs::write(&manager, script).unwrap();
        fs::set_permissions(&manager, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "schedule::tests::failed_configuration_worker"])
            .env("HOME", home)
            .env("ICTL_TEST_SCHEDULE_FAILING_HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("PATH", home)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn launcher_can_recover_without_starting_a_broken_installed_binary() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("test's prefix");
        let state = dir.join(".iphone-control-update");
        fs::create_dir_all(&state).unwrap();
        let socket = dir.join("other socket");
        let exe = dir.join("iphone-control");
        let config = dir.join("xdg/iphone-control");
        let script = launcher(&exe, &socket, &config).unwrap();
        let set_program = |p: &Path| {
            fs::write(p, "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$XDG_CONFIG_HOME\"\n").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        };
        set_program(&exe);
        let invoke = || {
            let result = Command::new("/bin/sh").args(["-c", &script]).output().unwrap();
            assert!(result.status.success());
            String::from_utf8(result.stdout).unwrap()
        };
        assert_eq!(
            invoke(),
            format!("--socket\n{}\nupdate\nrun\n{}\n", socket.display(), config.parent().unwrap().display())
        );
        fs::write(state.join("transaction.json"), "{}").unwrap();
        fs::remove_file(exe).unwrap();
        set_program(&state.join("recovery"));
        assert!(invoke().contains("\nupdate\nrecover\n--scheduled\n"));
    }

    #[cfg(unix)]
    #[test]
    fn schedule_lock_dir_is_private_and_refuses_symlinks() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg/iphone-control");
        let _lock = lock_schedule_in(&cfg).unwrap();
        assert_eq!(fs::symlink_metadata(&cfg).unwrap().mode() & 0o777, 0o700);
        drop(_lock);

        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o775)).unwrap();
        let _lock = lock_schedule_in(&cfg).unwrap();
        assert_eq!(fs::symlink_metadata(&cfg).unwrap().mode() & 0o777, 0o700);

        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o775)).unwrap();
        let link = tmp.path().join("cfg-link");
        symlink(&target, &link).unwrap();
        assert!(lock_schedule_in(&link).is_err());
        assert_eq!(fs::symlink_metadata(&target).unwrap().mode() & 0o777, 0o775);
    }

    #[cfg(windows)]
    #[test]
    fn schedule_lock_dir_closes_permissive_parent_acl() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("icacls")
                .arg(tmp.path())
                .args(["/grant", "*S-1-1-0:(OI)(CI)M"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let cfg = tmp.path().join("cfg/iphone-control");
        let _lock = lock_schedule_in(&cfg).unwrap();
        let f =
            ictl_fs::unixfs::open_no_follow(std::fs::OpenOptions::new().read(true), ictl_fs::unixfs::O_DIRECTORY, &cfg)
                .unwrap();
        assert!(ictl_fs::win_acl::only_mine_to_write(&f).unwrap());
        drop(f);
        assert!(!ictl_fs::win_acl::make_private(&cfg).unwrap());
    }
}
