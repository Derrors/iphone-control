//! The background services on Windows: a Task Scheduler task per service, started at logon.
//!
//! Task Scheduler neither starts a program again that failed nor ends what a task started (`schtasks /End` leaves the
//! daemon running), and has no log. So the task runs `iphone-control service run <daemon|viewer>` ([`supervise`]) in a
//! hidden console: it starts the program, again 10 s after a failure, ends it with Ctrl-C, and writes its output to
//! `<name>.log`. Its state is in files of [`dir`]: `<name>.lock` is held while it runs, `<name>.pid` has its PID and
//! the program's, `<name>.stop` asks it to stop. `<name>.xml` is the task as it was registered.
//!
//! `schtasks` is only judged by its exit code: what it prints is in the system's language.

use std::fs::File;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

const POLL: Duration = Duration::from_millis(100);
/// As systemd's `RestartSec` and launchd's `ThrottleInterval` in the other systems' services
const RESTART: Duration = Duration::from_secs(10);
/// As their `TimeoutStopSec` and `ExitTimeOut`
const STOP: Duration = Duration::from_secs(30);
/// The log is moved to `<name>.log.old` when the program starts and it is larger than this
const MAX_LOG: u64 = 10 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn dir() -> PathBuf {
    crate::envfile::config_dir().join("service")
}

fn file(name: &str, ext: &str) -> PathBuf {
    dir().join(format!("{name}.{ext}"))
}

/// The task as it was registered: the service is set up when this is there
pub fn definition(name: &str) -> PathBuf {
    file(name, "xml")
}

pub fn log_file(name: &str) -> PathBuf {
    file(name, "log")
}

/// Task names are the machine's: each user's has the user in it
fn task_name(name: &str) -> String {
    format!("{name} ({})", std::env::var("USERNAME").unwrap_or_default())
}

fn schtasks(args: &[&str]) -> bool {
    Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The `<Arguments>` of a service's task, as its definition has them
pub fn service_arguments(exe: &str, instance: Option<&str>, what: &str) -> String {
    let instance = instance.map(|i| format!("--instance {i} ")).unwrap_or_default();
    escape(&format!("--headless \"{exe}\" {instance}service run {what}"))
}

pub enum When {
    Logon,
    /// In the configuration directory: the updates' command file is run by name, as neither conhost nor cmd keeps
    /// every path whole in quotes
    Hourly,
}

/// Registers the task (replacing one of the same name) and keeps its definition in [`definition`]. No administrator
/// rights: it runs as this user, while logged on
pub fn register(name: &str, arguments: &str, when: When) -> Result<()> {
    let user = escape(&format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap_or_default(),
        std::env::var("USERNAME").context("no USERNAME")?
    ));
    let (trigger, cwd) = match when {
        When::Logon => (format!("<LogonTrigger><UserId>{user}</UserId></LogonTrigger>"), String::new()),
        When::Hourly => (
            "<TimeTrigger><Repetition><Interval>PT1H</Interval></Repetition>\
                         <StartBoundary>2026-01-01T00:00:00</StartBoundary></TimeTrigger>"
                .into(),
            format!("<WorkingDirectory>{}</WorkingDirectory>", escape(&crate::envfile::config_dir().to_string_lossy())),
        ),
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Written by iphone-control. Settings: .config\iphone-control\env in the user's folder</Description></RegistrationInfo>
  <Triggers>{trigger}</Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author"><Exec><Command>conhost.exe</Command><Arguments>{arguments}</Arguments>{cwd}</Exec></Actions>
</Task>
"#
    );
    ictl_fs::ensure_private_dir(&dir())?;
    // schtasks takes UTF-16 with a byte order mark
    let bytes: Vec<u8> = std::iter::once(0xfeff).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    let path = definition(name);
    ictl_fs::write_atomic_path(&path, &bytes, 0o600)?;
    if !schtasks(&["/Create", "/F", "/TN", &task_name(name), "/XML", &path.to_string_lossy()]) {
        let _ = std::fs::remove_file(&path);
        bail!("{}", ictl_l10n::trf!("任务计划程序没有接受任务 {name}", "Task Scheduler didn't take the task {name}"));
    }
    Ok(())
}

pub fn read_definition(name: &str) -> io::Result<String> {
    let bytes = ictl_fs::read_no_follow(&definition(name))?;
    let units: Vec<u16> = bytes.as_chunks().0.iter().map(|&b| u16::from_le_bytes(b)).collect();
    String::from_utf16(&units).map_err(io::Error::other)
}

/// Removes the task and its definition; the log stays
pub fn unregister(name: &str) -> Result<()> {
    let task = task_name(name);
    ensure!(
        schtasks(&["/Delete", "/F", "/TN", &task]) || !schtasks(&["/Query", "/TN", &task]),
        "{}",
        ictl_l10n::trf!("删不掉任务 {name}", "Can't delete the task {name}")
    );
    for ext in ["xml", "lock", "pid", "stop"] {
        match std::fs::remove_file(file(name, ext)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Whether the service runs: its supervisor holds the lock. `None`: can't be told
pub fn state(name: &str) -> Option<bool> {
    let lock = match File::options().read(true).write(true).open(file(name, "lock")) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    match ictl_fs::FileLock::try_lock_shared_file(lock) {
        Ok(_) => Some(false),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Some(true),
        Err(_) => None,
    }
}

pub fn running(name: &str) -> bool {
    state(name) == Some(true)
}

/// The supervisor's PID and the program's
fn pids(name: &str) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(file(name, "pid")).ok().filter(|_| running(name))?;
    let (supervisor, program) = text.trim().split_once(' ')?;
    Some((supervisor.parse().ok()?, program.parse().ok()?))
}

/// The program's PID; `None` between two starts of one that failed
pub fn main_pid(name: &str) -> Option<u32> {
    pids(name).map(|(_, program)| program).filter(|&p| ictl_fs::procgroup::any_left(p))
}

/// Runs the task now (a running one is left alone) and waits until its supervisor is up
pub fn start(name: &str) -> bool {
    let end = Instant::now() + Duration::from_secs(15);
    while !running(name) {
        // asked again: right after a stop the last run's console may still be there, and then it isn't started
        if Instant::now() > end || !run_now(name) {
            return false;
        }
        let asked = Instant::now();
        while !running(name) && asked.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(POLL);
        }
    }
    true
}

/// Runs the task now, with nothing to wait for
pub fn run_now(name: &str) -> bool {
    schtasks(&["/Run", "/TN", &task_name(name)])
}

/// Asks the supervisor to stop and waits for it; one that doesn't is ended with what it started
pub fn stop(name: &str) -> bool {
    if !running(name) {
        return true;
    }
    if std::fs::write(file(name, "stop"), b"").is_err() {
        return false;
    }
    let mut end = Instant::now() + STOP + Duration::from_secs(5);
    let mut killed = false;
    while running(name) {
        if Instant::now() > end {
            let Some((supervisor, _)) = pids(name).filter(|_| !killed) else { return false };
            ictl_fs::procgroup::stop(supervisor);
            killed = true;
            end = Instant::now() + Duration::from_secs(5);
        }
        std::thread::sleep(POLL);
    }
    true
}

/// `iphone-control service run …`: runs `args` of this program as the service `name` until it ends well or is asked
/// to stop
pub fn supervise(name: &str, args: &[&str], needs_apple: bool) -> Result<()> {
    ictl_fs::ensure_private_dir(&dir())?;
    let lock = file(name, "lock");
    // a few tries: `state` holds it for a moment when it looks
    let held = (0..20).find_map(|_| {
        let r = ictl_fs::FileLock::try_lock_exclusive(&lock).ok();
        if r.is_none() {
            std::thread::sleep(POLL);
        }
        r
    });
    let _held = held.with_context(|| ictl_l10n::trf!("{name} 已经在运行", "{name} is already running"))?;
    let (stop_file, pid_file) = (file(name, "stop"), file(name, "pid"));
    let _ = std::fs::remove_file(&stop_file);
    ignore_ctrl_c()?;
    let exe = std::env::current_exe()?;
    if needs_apple {
        start_apple_devices();
    }
    loop {
        let mut log = open_log(&log_file(name))?;
        let mut child = Command::new(&exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .spawn()?;
        ictl_fs::write_atomic_path(&pid_file, format!("{} {}", std::process::id(), child.id()).as_bytes(), 0o600)?;
        let mut asked: Option<Instant> = None;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            match asked {
                None if stop_file.exists() => {
                    ctrl_c();
                    asked = Some(Instant::now());
                }
                Some(at) if at.elapsed() > STOP => {
                    ictl_fs::procgroup::stop(child.id());
                    break child.wait()?;
                }
                _ => {}
            }
            std::thread::sleep(POLL);
        };
        let _ = std::fs::remove_file(&pid_file);
        if asked.is_some() || status.success() {
            return Ok(());
        }
        let _ = writeln!(log, "{name}: {status}; starting again in {} s", RESTART.as_secs());
        let failed = Instant::now();
        while failed.elapsed() < RESTART {
            if stop_file.exists() {
                return Ok(());
            }
            std::thread::sleep(POLL);
        }
    }
}

fn open_log(path: &Path) -> io::Result<File> {
    if path.metadata().is_ok_and(|m| m.len() > MAX_LOG) {
        // one that can't be moved is just written on
        let _ = std::fs::rename(path, path.with_extension("log.old"));
    }
    File::options().append(true).create(true).open(path)
}

/// Ctrl-C reaches every process of the console, the supervisor too. A handler rather than the "ignore" setting, which
/// the program would inherit
fn ignore_ctrl_c() -> io::Result<()> {
    unsafe extern "system" fn handled(_: u32) -> i32 {
        1
    }
    // SAFETY: the handler is a static function that touches nothing
    let ok = unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handled), 1) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn ctrl_c() {
    use windows_sys::Win32::System::Console::{CTRL_C_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: no pointers; 0 is every process of this console, which is only the supervisor and what it started
    unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) };
}

/// The Apple Devices app from the Store serves the phone's connection only while it is open: opened when nothing does
/// (not when iTunes' service, or another address, is used)
fn start_apple_devices() {
    let addr = (Ipv4Addr::LOCALHOST, 27015).into();
    if std::env::var_os("USBMUXD_SOCKET_ADDRESS").is_some()
        || TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
    {
        return;
    }
    let app = r"shell:AppsFolder\AppleInc.AppleDevices_nzyj5cx40ttqa!App";
    let _ = Command::new("explorer.exe").arg(app).stdin(Stdio::null()).status();
}

/// The program `pid` runs
pub fn process_path(pid: u32) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let mut buf = [0u16; 4096];
    let mut len = buf.len() as u32;
    // SAFETY: the handle is owned from here on; `len` is the buffer's length in characters
    let ok = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let h = OwnedHandle::from_raw_handle(h);
        QueryFullProcessImageNameW(h.as_raw_handle(), 0, buf.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&buf[..len as usize]).into())
}

/// This user's iphone-control processes with their command lines, which only WMI has. Another user's are there
/// without one, and left out
pub fn clients() -> Result<Vec<(u32, String)>> {
    let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; $ErrorActionPreference='Stop'; \
                  Get-CimInstance Win32_Process -Filter \"Name='iphone-control.exe'\" | Where-Object CommandLine | \
                  ForEach-Object { \"$($_.ProcessId) $($_.CommandLine)\" }";
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()?;
    ensure!(out.status.success(), "{}", ictl_l10n::tr!("列不出正在运行的客户端", "cannot enumerate running clients"));
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().split_once(' '))
        .filter_map(|(pid, args)| Some((pid.parse().ok()?, args.to_owned())))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_with_spaces_and_signs_stays_one_argument() {
        assert_eq!(
            service_arguments(r"C:\Users\Jo & Sam\iphone-control.exe", Some("two"), "viewer"),
            r"--headless &quot;C:\Users\Jo &amp; Sam\iphone-control.exe&quot; --instance two service run viewer"
        );
    }

    #[test]
    fn knows_a_process_s_program() {
        let id = |p: &Path| ictl_fs::unixfs::file_id(p).unwrap();
        let mine = process_path(std::process::id()).unwrap();
        assert_eq!(id(&mine), id(&std::env::current_exe().unwrap()));
        assert!(process_path(0).is_err());
    }
}
