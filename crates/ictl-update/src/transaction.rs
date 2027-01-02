//! A replacement is recoverable using only the journal, the installed file and the pre-swap
//! executable. Commit metadata after two healthy snapshots; an unconfirmed swap restores the
//! original file. Each rename is synced before the next step.
use ictl_fs::unixfs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Receipt, archive, digest, read_receipt, receipt_path, validate_receipt, write_json_atomic as write_json};
use crate::service::{self, Service};

/// The last installation's result. Records written by 0.2.2 may also carry `migration_source` (and the status
/// `rolled_back` or `manual_migration`); serde ignores the field
#[derive(Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub status: String,
    pub target_version: String,
    pub detail: String,
    pub suppressed_version: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Replaced,
    Confirmed,
}

#[derive(Serialize, Deserialize)]
struct Transaction {
    old: Receipt,
    new: Receipt,
    was_running: bool,
    /// Whether the default instance's control-page service was stopped for this swap and must be restarted after
    /// recovery (without writing `update-intent` for single-instance updates).
    #[serde(default)]
    viewer_was_running: bool,
    phase: Phase,
}

/// What 0.2.2 kept after an upgrade for `update rollback`, which no longer exists: removed on the next upgrade
const LEGACY_PREVIOUS: [&str; 2] = ["previous", "previous.json"];

/// The old program, kept to put back and to run `update recover` when the new one can't
const RECOVERY: &str = if cfg!(windows) { "recovery.exe" } else { "recovery" };

fn state_dir(exe: &Path) -> Result<PathBuf> {
    Ok(exe
        .parent()
        .context(ictl_l10n::tr!("安装路径不对", "invalid installation path"))?
        .join(".iphone-control-update"))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match ictl_fs::unixfs::open_no_follow(File::options().read(true), ictl_fs::unixfs::O_NONBLOCK, path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= 64 * 1024,
        "{}",
        ictl_l10n::tr!("更新器的状态文件不对", "invalid updater state file")
    );
    Ok(Some(serde_json::from_reader(file)?))
}

pub fn outcome(exe: &Path) -> Result<Option<Outcome>> {
    read_json(&state_dir(exe)?.join("outcome.json"))
}

struct Store {
    binary: PathBuf,
    dir: PathBuf,
    receipt: PathBuf,
    _lock: ictl_fs::FileLock,
}

impl Store {
    fn open(binary: &Path, receipt: PathBuf) -> Result<Self> {
        let parent = binary.parent().context(ictl_l10n::tr!("安装路径不对", "invalid installation path"))?;
        let uid = ictl_fs::unixfs::geteuid();
        ensure!(
            // on Windows the directory only: an update that was killed may have left the program moved aside ([`put_back`])
            uid != 0
                && (cfg!(windows) || binary.canonicalize()? == binary)
                && crate::canonical(parent)? == parent
                && super::install::user_owned_dir(parent)?,
            "{}",
            ictl_l10n::tr!("安装目录不安全（所有者或权限不对）", "unsafe installation directory")
        );
        let lock = ictl_fs::unixfs::open_no_follow(
            File::options().read(true).write(true).create(true).truncate(false).mode(0o600),
            ictl_fs::unixfs::O_NONBLOCK,
            &parent.join(".iphone-control-update.lock"),
        )?;
        let meta = lock.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0 && super::install::user_owned(&lock)?,
            "{}",
            ictl_l10n::tr!("更新器的锁文件不安全", "unsafe updater lock")
        );
        let lock = ictl_fs::FileLock::try_lock_exclusive_file(lock)
            .map_err(|(_, e)| e)
            .context(ictl_l10n::tr!("另一个安装正在进行", "another installation transaction is running"))?;
        let dir = state_dir(binary)?;
        match ictl_fs::create_new_private_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0 && super::install::user_owned_dir(&dir)?,
            "{}",
            ictl_l10n::tr!("更新器的目录不安全", "unsafe updater directory")
        );
        // Verified untampered (nobody else could write to it); tighten any legacy read ACL on Windows.
        ictl_fs::ensure_private_dir(&dir)?;
        let store = Self { binary: binary.into(), receipt, dir, _lock: lock };
        #[cfg(windows)]
        {
            store.put_back()?;
            remove_set_aside(&store.dir);
            ensure!(
                crate::canonical(binary)? == binary,
                "{}",
                ictl_l10n::tr!("安装目录不安全（所有者或权限不对）", "unsafe installation directory")
            );
        }
        Ok(store)
    }

    /// An update killed between the two renames of [`Self::replace`] left no program under its name: the old one is
    /// put back there, and the recovery goes on from it
    #[cfg(windows)]
    fn put_back(&self) -> Result<()> {
        if self.binary.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            && let Some(tx) = read_json::<Transaction>(&self.journal())?
        {
            let backup = self.dir.join(RECOVERY);
            ensure!(
                digest(&backup)? == tx.old.sha256,
                "{}",
                ictl_l10n::tr!("用来恢复的程序摘要对不上", "recovery executable digest mismatch")
            );
            self.link(&backup, &self.binary)?;
        }
        Ok(())
    }

    fn journal(&self) -> PathBuf {
        self.dir.join("transaction.json")
    }

    fn record(&self, status: &str, version: &str, detail: impl ToString, suppressed: Option<String>) -> Result<()> {
        write_json(
            &self.dir.join("outcome.json"),
            &Outcome {
                status: status.into(),
                target_version: version.into(),
                detail: detail.to_string(),
                suppressed_version: suppressed,
            },
        )
    }

    fn stage(&self) -> Result<PathBuf> {
        let stage = self.dir.join("stage");
        if stage.exists() {
            fs::remove_dir_all(&stage)?;
        }
        ictl_fs::create_new_private_dir(&stage)?;
        Ok(stage)
    }

    // Keep the source (including the independent recovery entry) callable even after rename.
    fn link(&self, source: &Path, dest: &Path) -> Result<()> {
        let tmp = self.dir.join("swap-link");
        if tmp.exists() {
            fs::remove_file(&tmp)?;
        }
        fs::hard_link(source, &tmp)?;
        self.replace(&tmp, dest)?;
        ictl_fs::sync_dir(dest.parent().context(ictl_l10n::tr!("目标目录不存在", "missing destination directory"))?)?;
        ictl_fs::sync_dir(&self.dir)?;
        Ok(())
    }

    fn replace(&self, tmp: &Path, dest: &Path) -> io::Result<()> {
        let r = fs::rename(tmp, dest);
        // Windows doesn't let go of the last name of a program that runs (an idle MCP client's), but it can be moved
        #[cfg(windows)]
        if r.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied) {
            let aside = self.dir.join(format!("{ASIDE}{}", uuid::Uuid::new_v4()));
            fs::rename(dest, &aside)?;
            return fs::rename(tmp, dest).inspect_err(|_| {
                let _ = fs::rename(&aside, dest);
            });
        }
        r
    }

    fn finish(&self, tx: &Transaction) -> Result<()> {
        write_json(&self.receipt, &tx.new)?;
        for name in LEGACY_PREVIOUS {
            match fs::remove_file(self.dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        self.record("installed", &tx.new.version, "installation confirmed", None)?;
        self.clear()
    }

    fn clear(&self) -> Result<()> {
        fs::remove_file(self.journal())?;
        ictl_fs::sync_dir(&self.dir)?;
        Ok(())
    }
}

/// Programs replaced while they ran ([`Store::replace`])
#[cfg(windows)]
const ASIDE: &str = "replaced-";

/// Removes those that don't run any more; the others stay for the next time
#[cfg(windows)]
fn remove_set_aside(dir: &Path) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(ASIDE) {
            let _ = fs::remove_file(e.path());
        }
    }
}

trait Services {
    fn mark_pending(&self, _journal: &Path) -> Result<()> {
        Ok(())
    }
    fn exclusive(&self) -> Result<ictl_fs::FileLock>;
    async fn idle(&self, current: &Receipt) -> Result<bool>;
    async fn stop(&self) -> Result<()>;
    async fn start_healthy(&self, version: &str) -> Result<()>;
    /// The named instances' daemons (`fleet`), stopped with the program's own before it is put back
    async fn stop_members(&self) -> Result<()> {
        Ok(())
    }
    /// Those that were running started again on `version`, each checked to answer with it: the program is
    /// committed only once they are
    async fn start_members(&self, _version: &str) -> Result<()> {
        Ok(())
    }
}

struct Host<'a> {
    service: Service,
    socket: &'a Path,
    binary: &'a Path,
    /// The named instances going through the update with the default one (`fleet`)
    members: Vec<super::fleet::Member>,
}

#[cfg(target_os = "macos")]
pub(super) fn process_path(pid: u32) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    ensure!(n > 0, "{}", ictl_l10n::tr!("认不出守护进程是哪个程序", "cannot identify daemon process"));
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n as usize])))
}

#[cfg(windows)]
pub(super) fn process_path(pid: u32) -> Result<PathBuf> {
    Ok(crate::task_win::process_path(pid)?)
}

/// The same file under either name
pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    let id = |p: &Path| p.canonicalize().and_then(|p| ictl_fs::unixfs::file_id(&p));
    id(a).is_ok_and(|a| id(b).is_ok_and(|b| a == b))
}

#[cfg(not(any(target_os = "macos", windows)))]
pub(super) fn process_path(pid: u32) -> Result<PathBuf> {
    Ok(fs::read_link(format!("/proc/{pid}/exe"))?)
}

/// Windows client check: exempts the default daemon, this updater, participating named-instance daemons, idle MCP
/// servers, and ONLY `service run` supervisors whose PID matches a participating managed service's `<name>.pid`
/// supervisor record AND whose executable is the same file as the target installation binary.
#[cfg(any(windows, test))]
fn check_windows_clients(
    clients: &[(u32, String)],
    self_pid: u32,
    daemon: Option<u32>,
    allowed: &[u32],
    supervisors: &[u32],
    owns_pid: impl Fn(u32) -> bool,
) -> Result<()> {
    for (pid, args) in clients {
        let known = daemon == Some(*pid) || *pid == self_pid || allowed.contains(pid);
        let managed_supervisor =
            supervisors.contains(pid) && command_words(args).take(2).eq(["service", "run"]) && owns_pid(*pid);
        if !known && !windows_idles_without_lease(args) && !managed_supervisor {
            return Err(busy(*pid));
        }
    }
    Ok(())
}

/// The supervisor PIDs (`<name>.pid`) of the default daemon and the named instances' daemons participating in this
/// update.
#[cfg(windows)]
fn managed_supervisors(service: &Service, members: &[super::fleet::Member]) -> Vec<u32> {
    std::iter::once(service::supervisor_pid(service))
        .chain(members.iter().map(|m| service::supervisor_pid(&service::instance_services(&m.name).0)))
        .flatten()
        .collect()
}

/// As below; a participating service's supervisor (`task_win`) is let past too only when its PID matches the service's
/// recorded supervisor PID and its executable is the same file as `binary`.
#[cfg(windows)]
fn check_clients(
    binary: &Path,
    service: &Service,
    daemon: Option<u32>,
    members: &[super::fleet::Member],
) -> Result<()> {
    let clients = crate::task_win::clients()?;
    let allowed = member_pids(members);
    let supervisors = managed_supervisors(service, members);
    check_windows_clients(&clients, std::process::id(), daemon, &allowed, &supervisors, |pid| {
        process_path(pid).is_ok_and(|path| same_file(&path, binary))
    })
}

fn busy(pid: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        ictl_l10n::trf!(
            "正忙：另一个 iphone-control 进程（{pid}）在运行",
            "busy: another iphone-control process ({pid}) is running"
        )
    )
}

/// `members`: the named instances' daemons going through the update (`fleet`), by the PIDs their service manager
/// reports; any other iphone-control process is still refused
#[cfg(unix)]
fn check_clients(
    _binary: &Path,
    _service: &Service,
    daemon: Option<u32>,
    members: &[super::fleet::Member],
) -> Result<()> {
    // Older binaries don't take a shared lease. Refuse an existing client (also an installation
    // using a different socket) before restarting the service.
    let allowed = member_pids(members);
    let output = std::process::Command::new("ps").args(["-A", "-o", "uid=,pid=,comm="]).env("LC_ALL", "C").output()?;
    ensure!(
        output.status.success(),
        "{}",
        ictl_l10n::tr!("列不出正在运行的客户端", "cannot enumerate running clients")
    );
    busy_client(std::str::from_utf8(&output.stdout)?, ictl_fs::unixfs::geteuid(), daemon, &allowed, process_args)
}

/// Outcome of reading a Unix process's OS argument boundaries.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum ProcessArgs {
    /// Exact `argv[0..]` read from the kernel.
    Args(Vec<OsString>),
    /// The process already exited between enumeration and inspection (`ESRCH` / `/proc/<pid>` gone).
    Exited,
    /// The process may still be running, but its arguments could not be read (permission, buffer limit, malformed).
    Unavailable,
}

#[cfg(unix)]
fn process_exited(pid: u32) -> bool {
    libc::c_int::try_from(pid).is_ok_and(|p| {
        (unsafe { libc::kill(p, 0) }) < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

/// The `ps -A -o uid=,pid=,comm=` lines of `uid` that are an iphone-control process this update can't go past
#[cfg(unix)]
fn busy_client(
    ps: &str,
    uid: u32,
    daemon: Option<u32>,
    allowed: &[u32],
    args_of: impl Fn(u32) -> ProcessArgs,
) -> Result<()> {
    for line in ps.lines() {
        let mut parts = line.split_whitespace();
        if parts.next().and_then(|s| s.parse::<u32>().ok()) != Some(uid) {
            continue;
        }
        let pid = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .context(ictl_l10n::tr!("进程列表读不懂", "invalid process list"))?;
        if daemon == Some(pid) || pid == std::process::id() || allowed.contains(&pid) {
            continue;
        }
        let command = parts.collect::<Vec<_>>().join(" ");
        if !Path::new(&command).file_name().is_some_and(|s| s == "iphone-control") {
            continue;
        }
        // an MCP server of this version holds the lease only during a tool call, which the exclusive lease already
        // waited for; idle, it just reconnects to the new daemon on the next call. A process that exited since `ps`
        // ran is no longer busy; one that is still alive whose args can't be read stays conservatively busy.
        match args_of(pid) {
            ProcessArgs::Exited => continue,
            ProcessArgs::Args(a) if idles_without_lease(&a) => continue,
            ProcessArgs::Args(_) | ProcessArgs::Unavailable => return Err(busy(pid)),
        }
    }
    Ok(())
}

/// Splits Linux `/proc/<pid>/cmdline` bytes on NUL terminators while keeping interior empty arguments intact.
#[cfg(any(target_os = "linux", all(unix, test)))]
fn parse_proc_cmdline(bytes: &[u8]) -> Option<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt;

    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if trimmed.is_empty() {
        return None;
    }
    let args = trimmed.split(|&b| b == 0).map(|arg| OsString::from_vec(arg.to_vec())).collect::<Vec<_>>();
    if args.first().is_none_or(|a| a.is_empty()) {
        return None;
    }
    Some(args)
}

/// Parses a macOS `CTL_KERN` / `KERN_PROCARGS2` buffer into `argv[0..argc]`:
/// `argc (native i32) || exec_path\0 || 0+ alignment NULs || argv[0]\0 ... argv[argc-1]\0 || envp...`.
#[cfg(any(target_os = "macos", all(unix, test)))]
fn parse_kern_procargs2(bytes: &[u8]) -> Option<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt;

    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let argc = usize::try_from(argc).ok()?;
    let mut pos = 4usize;
    let exec_end = bytes.get(pos..)?.iter().position(|&b| b == 0)?;
    pos += exec_end + 1;
    while bytes.get(pos) == Some(&0) {
        pos += 1;
    }
    let mut args = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        let rest = bytes.get(pos..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        args.push(OsString::from_vec(rest[..len].to_vec()));
        pos += len + 1;
    }
    if args.first().is_none_or(|a| a.is_empty()) {
        return None;
    }
    Some(args)
}

/// The argument boundaries of `pid`'s command line; distinguishes an exited process from an unreadable live one.
#[cfg(target_os = "linux")]
fn process_args(pid: u32) -> ProcessArgs {
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) => match parse_proc_cmdline(&bytes) {
            Some(args) => ProcessArgs::Args(args),
            None if process_exited(pid) => ProcessArgs::Exited,
            None => ProcessArgs::Unavailable,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => ProcessArgs::Exited,
        Err(_) if process_exited(pid) => ProcessArgs::Exited,
        Err(_) => ProcessArgs::Unavailable,
    }
}

/// The argument boundaries of `pid`'s command line via macOS `KERN_PROCARGS2`, distinguishing exited vs unreadable.
#[cfg(target_os = "macos")]
fn process_args(pid: u32) -> ProcessArgs {
    let Ok(raw_pid) = libc::c_int::try_from(pid) else {
        return ProcessArgs::Unavailable;
    };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, raw_pid];
    let mut size: libc::size_t = 0;
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0
        || size < 4
    {
        return if process_exited(pid) { ProcessArgs::Exited } else { ProcessArgs::Unavailable };
    }
    let mut buf = vec![0u8; size];
    for _ in 0..2 {
        let mut len = buf.len();
        let rc =
            unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        if rc == 0 {
            buf.truncate(len);
            return match parse_kern_procargs2(&buf) {
                Some(args) => ProcessArgs::Args(args),
                None if process_exited(pid) => ProcessArgs::Exited,
                None => ProcessArgs::Unavailable,
            };
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            return if process_exited(pid) { ProcessArgs::Exited } else { ProcessArgs::Unavailable };
        }
        let Some(new_len) = buf.len().checked_mul(2) else {
            return ProcessArgs::Unavailable;
        };
        if new_len > 4 * 1024 * 1024 {
            return ProcessArgs::Unavailable;
        }
        buf.resize(new_len, 0);
    }
    ProcessArgs::Unavailable
}

/// There is no portable Unix interface for these argument boundaries; conservatively keep live clients as busy.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn process_args(pid: u32) -> ProcessArgs {
    if process_exited(pid) { ProcessArgs::Exited } else { ProcessArgs::Unavailable }
}

/// Whether `args` targets the named instance `name` via `--instance <name>` or `--instance=<name>` before the subcommand.
#[cfg(unix)]
fn args_target_instance(args: &[OsString], name: &str) -> bool {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else { return false };
        if s == "--instance" {
            return iter.next().and_then(|v| v.to_str()) == Some(name);
        }
        if let Some(v) = s.strip_prefix("--instance=") {
            return v == name;
        }
        if ["--data-dir", "--socket"].contains(&s) {
            if iter.next().is_none() {
                return false;
            }
        } else if ["--data-dir=", "--socket="].iter().any(|p| s.starts_with(p)) {
            continue;
        } else {
            return false;
        }
    }
    false
}

/// Checks whether any `iphone-control` process of the current user is running for named instance `name`.
/// Returns `Some(true)` if one is found, `Some(false)` if none is running, or `None` if enumeration/inspection failed.
#[cfg(unix)]
pub(crate) fn instance_process_running(name: &str) -> Option<bool> {
    let output =
        std::process::Command::new("ps").args(["-A", "-o", "uid=,pid=,comm="]).env("LC_ALL", "C").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let ps = std::str::from_utf8(&output.stdout).ok()?;
    instance_process_in_ps(ps, ictl_fs::unixfs::geteuid(), std::process::id(), name, process_args)
}

#[cfg(unix)]
fn instance_process_in_ps(
    ps: &str,
    uid: u32,
    self_pid: u32,
    name: &str,
    args_of: impl Fn(u32) -> ProcessArgs,
) -> Option<bool> {
    for line in ps.lines() {
        let mut parts = line.split_whitespace();
        if parts.next().and_then(|s| s.parse::<u32>().ok()) != Some(uid) {
            continue;
        }
        let pid = parts.next().and_then(|s| s.parse::<u32>().ok())?;
        if pid == self_pid {
            continue;
        }
        let command = parts.collect::<Vec<_>>().join(" ");
        if !Path::new(&command).file_name().is_some_and(|s| s == "iphone-control") {
            continue;
        }
        match args_of(pid) {
            ProcessArgs::Exited => continue,
            ProcessArgs::Unavailable => return None,
            ProcessArgs::Args(args) if args_target_instance(&args, name) => return Some(true),
            ProcessArgs::Args(_) => {}
        }
    }
    Some(false)
}

/// `iphone-control [--data-dir D] [--socket S] [--instance N] mcp …`, using OS argument boundaries so paths with
/// spaces remain one argument
#[cfg(unix)]
fn idles_without_lease(args: &[OsString]) -> bool {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { return false };
        if ["--data-dir", "--socket", "--instance"].contains(&arg) {
            if args.next().is_none() {
                return false;
            }
        } else if ["--data-dir=", "--socket=", "--instance="].iter().any(|prefix| arg.starts_with(prefix)) {
            continue;
        } else {
            return arg == "mcp";
        }
    }
    false
}

/// Words after the executable and global options; Windows supplies a quoted command-line string
#[cfg(any(windows, test))]
fn command_words(args: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut words = args
        .split(move |c: char| {
            quoted ^= c == '"';
            c.is_whitespace() && !quoted
        })
        .filter(|w| !w.is_empty())
        .skip(1)
        .peekable();
    let global = |w: &&str| ["--data-dir", "--socket", "--instance"].contains(&w.split('=').next().unwrap_or(w));
    while let Some(w) = words.next_if(global) {
        if !w.contains('=') {
            words.next();
        }
    }
    words
}

#[cfg(any(windows, test))]
fn windows_idles_without_lease(args: &str) -> bool {
    command_words(args).next() == Some("mcp")
}

#[cfg(all(windows, test))]
fn idles_without_lease(args: &str) -> bool {
    windows_idles_without_lease(args)
}

impl Host<'_> {
    fn owns_pid(&self, pid: u32) -> bool {
        process_path(pid).is_ok_and(|path| same_file(&path, self.binary))
    }

    async fn socket_owner(&self) -> Result<Option<u32>> {
        match ictl_protocol::ipc::Stream::connect(self.socket).await {
            #[cfg(windows)]
            // `connect` refused a pipe of another user's
            Ok(s) => Ok(Some(
                s.peer_pid().context(ictl_l10n::tr!("不知道控制接口是哪个进程在服务", "unknown daemon socket PID"))?,
            )),
            #[cfg(unix)]
            Ok(s) => {
                let cred = s.peer_cred()?;
                ensure!(
                    cred.uid() == ictl_fs::unixfs::geteuid(),
                    "{}",
                    ictl_l10n::tr!("控制接口的所有者不对", "unexpected daemon socket owner")
                );
                Ok(Some(
                    cred.pid()
                        .context(ictl_l10n::tr!("不知道控制接口是哪个进程在服务", "unknown daemon socket PID"))?
                        .try_into()?,
                ))
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn healthy(&self, pid: u32, version: &str) -> bool {
        if !self.owns_pid(pid) {
            return false;
        }
        matches!(tokio::time::timeout(Duration::from_secs(2), ictl_protocol::daemon_snapshot(self.socket)).await, Ok(Ok(s)) if s.maintenance == Some(true) && s.pid == Some(pid) && s.version.as_deref() == Some(version))
    }
}

impl Services for Host<'_> {
    fn mark_pending(&self, journal: &Path) -> Result<()> {
        Ok(ictl_protocol::maintenance::mark_pending(journal)?)
    }
    fn exclusive(&self) -> Result<ictl_fs::FileLock> {
        ictl_protocol::maintenance::exclusive().context(ictl_l10n::tr!(
            "正忙，一分钟后再试（自动更新下个小时会再试）",
            "busy; retry in a minute (the automatic job tries again next hour)"
        ))
    }

    async fn idle(&self, current: &Receipt) -> Result<bool> {
        service::managed(self.binary, &current.service)?;
        let pid = service::managed_pid(&self.service, false)?;
        check_clients(self.binary, &self.service, pid, &self.members)?;
        if let Some(pid) = pid {
            ensure!(
                self.socket_owner().await? == Some(pid) && self.healthy(pid, &current.version).await,
                "{}",
                ictl_l10n::tr!("正忙：后台服务和控制接口对不上", "busy: service and socket identity do not match")
            );
        } else {
            ensure!(
                self.socket_owner().await?.is_none(),
                "{}",
                ictl_l10n::tr!("正忙：有一个在前台运行的守护进程", "busy: a foreground daemon is running")
            );
        }
        Ok(pid.is_some())
    }

    async fn stop(&self) -> Result<()> {
        let pid = service::managed_pid(&self.service, true)?;
        ensure!(
            pid.is_none_or(|p| self.owns_pid(p)),
            "{}",
            ictl_l10n::tr!("后台服务的进程是另一个程序", "service PID belongs to another executable")
        );
        if let Some(peer) = self.socket_owner().await? {
            ensure!(
                Some(peer) == pid,
                "{}",
                ictl_l10n::tr!("正忙：控制接口由另一个进程服务", "busy: socket is served by a different process")
            );
        }
        service::stop(&self.service)?;
        let end = tokio::time::Instant::now() + Duration::from_secs(45);
        loop {
            #[cfg(unix)]
            let gone = pid.is_none_or(|p| unsafe { libc::kill(p as i32, 0) } < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH));
            #[cfg(windows)]
            let gone = pid.is_none_or(|p| !ictl_fs::procgroup::any_left(p));
            if gone
                && service::managed_pid(&self.service, false).is_ok_and(|p| p.is_none())
                && self.socket_owner().await?.is_none()
            {
                return Ok(());
            }
            ensure!(
                tokio::time::Instant::now() < end,
                "{}",
                ictl_l10n::tr!("等守护进程退出超时", "timed out waiting for daemon exit")
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn start_healthy(&self, version: &str) -> Result<()> {
        service::start_managed(&self.service)?;
        let mut first = None;
        let poll = async {
            loop {
                let mut seen = None;
                if let Ok(Some(pid)) = service::managed_pid(&self.service, false)
                    && self.healthy(pid, version).await
                {
                    if first == Some(pid) {
                        return;
                    }
                    seen = Some(pid);
                }
                first = seen;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), poll)
            .await
            .context(ictl_l10n::tr!("守护进程健康检查超时", "daemon health check timed out"))?;
        Ok(())
    }

    async fn stop_members(&self) -> Result<()> {
        super::fleet::stop_daemons(&self.members).await
    }

    async fn start_members(&self, version: &str) -> Result<()> {
        super::fleet::start_daemons(&self.members, version).await
    }
}

/// The PIDs of the named instances' daemons going through the update, as their service manager reports them
fn member_pids(members: &[super::fleet::Member]) -> Vec<u32> {
    members.iter().filter_map(|m| service::main_pid(&service::instance_services(&m.name).0)).collect()
}

async fn restore(store: &Store, host: &impl Services, tx: &Transaction, why: &str) -> Result<()> {
    let current = digest(&store.binary)?;
    ensure!(
        current == tx.old.sha256 || current == tx.new.sha256,
        "{}",
        ictl_l10n::tr!("不知道已安装程序的摘要，恢复已停止", "installed digest unknown; recovery stopped")
    );
    let backup = store.dir.join(RECOVERY);
    ensure!(
        digest(&backup)? == tx.old.sha256,
        "{}",
        ictl_l10n::tr!("用来恢复的程序摘要对不上", "recovery executable digest mismatch")
    );
    host.stop().await?;
    host.stop_members().await?;
    if current != tx.old.sha256 {
        store.link(&backup, &store.binary)?;
    }
    if tx.was_running {
        host.start_healthy(&tx.old.version).await?;
    }
    host.start_members(&tx.old.version).await?;
    write_json(&store.receipt, &tx.old)?;
    store.record("restored", &tx.new.version, why, Some(tx.new.version.clone()))?;
    store.clear()
}

async fn replace(
    store: &Store,
    host: &impl Services,
    old: Receipt,
    new: Receipt,
    candidate: &Path,
    auto: bool,
    viewer_was_running: bool,
) -> Result<()> {
    let activity = async {
        let lease = host.exclusive()?;
        let running = host.idle(&old).await?;
        ensure!(running || !auto, "{}", ictl_l10n::tr!("正忙：后台服务已停止", "busy: managed service is stopped"));
        Ok::<_, anyhow::Error>((lease, running))
    }
    .await;
    let (_lease, running) = match activity {
        Ok(activity) => activity,
        Err(e) => {
            let suppressed = outcome(&store.binary)?.and_then(|o| o.suppressed_version);
            store.record("busy", &new.version, format!("{e:#}"), suppressed)?;
            return Err(e);
        }
    };
    if auto {
        ensure!(
            matches!(super::cached()?.policy, super::Policy::AutoPatch),
            "{}",
            ictl_l10n::tr!("自动安装已关闭", "automatic installation was disabled")
        );
    }
    validate_receipt(&old, &store.binary)?;
    ensure!(
        digest(candidate)? == new.sha256,
        "{}",
        ictl_l10n::tr!("准备安装的程序被改动过", "staged executable changed")
    );
    eprintln!(
        "{} → {} ({}; {})",
        old.version,
        new.version,
        old.service,
        if running { "idle, restarting daemon" } else { "stopped, verifying then restoring stopped state" }
    );
    host.mark_pending(&store.journal())?;
    store.link(&store.binary, &store.dir.join(RECOVERY))?;
    let mut tx = Transaction { old, new, was_running: running, viewer_was_running, phase: Phase::Prepared };
    write_json(&store.journal(), &tx)?;

    let swap = async {
        if running {
            host.stop().await?;
        }
        // the named daemons, now that the exclusive lease is held (their viewers were stopped before it)
        host.stop_members().await?;
        store.link(candidate, &store.binary)?;
        tx.phase = Phase::Replaced;
        write_json(&store.journal(), &tx)?;
        host.start_healthy(&tx.new.version).await?;
        if !running {
            host.stop().await?;
        }
        // the named instances' daemons too: one that doesn't come up with it puts the old program back for all
        host.start_members(&tx.new.version).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = swap {
        restore_or_report(store, host, &tx, &format!("{e:#}")).await?;
        bail!(
            "{}",
            ictl_l10n::trf!("升级失败，已恢复到 {}：{e:#}", "update failed; restored {}: {e:#}", tx.old.version)
        );
    }
    tx.phase = Phase::Confirmed;
    write_json(&store.journal(), &tx)?;
    store.finish(&tx)
}

async fn restore_or_report(store: &Store, host: &impl Services, tx: &Transaction, why: &str) -> Result<()> {
    if let Err(e) = restore(store, host, tx, why).await {
        let detail = format!(
            "{why}; recovery failed: {e:#}. Last working version {} at {}. Run update recover after resolving the error.",
            tx.old.version,
            store.dir.join(RECOVERY).display()
        );
        store.record("recovery_failed", &tx.new.version, &detail, Some(tx.new.version.clone()))?;
        bail!(detail);
    }
    Ok(())
}

pub(super) fn eligible(old: &str, new: &str, automatic: bool) -> Result<()> {
    let old = Version::parse(old)?;
    let new = Version::parse(new)?;
    ensure!(
        old.pre.is_empty() && new.pre.is_empty() && new.cmp_precedence(&old).is_gt(),
        "{}",
        ictl_l10n::tr!("没有更新的正式版", "no newer stable release")
    );
    ensure!(
        !automatic || (old.major == new.major && old.minor == new.minor && old.patch < new.patch),
        "{}",
        ictl_l10n::tr!("只有补丁版本能自动安装", "only patch releases can be installed automatically")
    );
    Ok(())
}

fn suppressed_background_version(background: bool, suppressed: Option<&str>, version: &str) -> bool {
    background && suppressed == Some(version)
}

fn managed(receipt: &Receipt) -> Result<(Store, Service)> {
    validate_receipt(receipt, &std::env::current_exe()?)?;
    ensure!(
        receipt.version == env!("CARGO_PKG_VERSION"),
        "{}",
        ictl_l10n::tr!("正在运行的更新器和已安装的版本不同", "running updater version differs from installed version")
    );
    let store = Store::open(&receipt.binary_path, receipt_path())?;
    let reread = read_receipt()?;
    ensure!(
        same_install(receipt, &reread)
            && reread.sha256 == receipt.sha256
            && reread.version == receipt.version
            && reread.pinned == receipt.pinned,
        "{}",
        ictl_l10n::tr!("安装在这期间变了，请重试", "installation changed; retry")
    );
    validate_receipt(receipt, &store.binary)?;
    ensure!(
        !store.journal().try_exists()?,
        "{}",
        ictl_l10n::tr!(
            "上次升级中断了，运行 iphone-control update recover",
            "interrupted update; run iphone-control update recover"
        )
    );
    let svc = service::managed(&store.binary, &receipt.service)?;
    #[cfg(windows)]
    service::check_task(&svc, &store.binary)?;
    Ok((store, svc))
}

pub async fn apply(socket: &Path, background: bool, report: super::Report) -> Result<()> {
    let receipt = read_receipt()?;
    let (store, service) = managed(&receipt)?;
    ensure!(
        !receipt.pinned,
        "{}",
        ictl_l10n::tr!("这个安装固定了版本，先在本机解除固定", "this installation is pinned; unpin it locally first")
    );
    ensure!(
        report.error_code.is_none(),
        "{}",
        ictl_l10n::trf!("检查新版本失败：{:?}", "release check failed: {:?}", report.error_code)
    );
    ensure!(matches!(report.availability, super::Availability::Available), "{}", report.guidance);
    let version =
        report.available_version.context(ictl_l10n::tr!("没有可用的正式版", "no stable release is available"))?;
    eligible(&receipt.version, &version, background)?;
    let suppressed = if background { outcome(&store.binary)?.and_then(|o| o.suppressed_version) } else { None };
    if suppressed_background_version(background, suppressed.as_deref(), &version) {
        return Ok(());
    }
    // with named instances, all of them go through the update (`fleet`): the intent first, every instance's tasks
    // checked, their services stopped, their daemons part of the transaction, the viewers started again as they were
    let default_viewer = crate::service::viewer_find().is_some_and(|s| crate::service::running(&s));
    let mut fleet = super::fleet::Fleet::begin(socket, &version, default_viewer).await?;
    let members = fleet.as_ref().map(|f| f.members()).unwrap_or_default();
    let host = Host { service, socket, binary: &store.binary, members };
    // the control page's service is an always-running client: it would keep the update busy forever, so it stops
    // for the update and starts again afterwards (not while it runs an AI task: that would end the task)
    let paused = match pause_viewer(socket).await {
        Ok(p) => p,
        Err(e) => {
            if let Some(f) = &fleet {
                f.finish(true)?;
            }
            return Err(e);
        }
    };
    let stopped = match fleet.as_mut() {
        Some(f) => f.stop_viewers().await,
        None => Ok(()),
    };
    let old_version = receipt.version.clone();
    let target_version = version.clone();
    let viewer_was_running = paused.is_some();
    let result = async {
        stopped?;
        if background {
            ensure!(
                matches!(report.policy, super::Policy::AutoPatch),
                "{}",
                ictl_l10n::tr!("自动安装已关闭", "automatic installation is disabled")
            );
            // An always-open client may stay busy for days. The lease here is deliberately
            // short-lived; replacement reacquires it and rechecks identity after download.
            if let Err(e) = host.exclusive() {
                store.record("busy", &version, format!("{e:#}"), suppressed)?;
                return Err(e);
            }
        }
        let stage = store.stage()?;
        let work = async {
            let candidate = match archive::stage(&stage, &receipt, &version, background).await {
                Ok(candidate) => candidate,
                Err(e) => {
                    let suppressed = if e.downcast_ref::<reqwest::Error>().is_some() {
                        outcome(&store.binary)?.and_then(|o| o.suppressed_version)
                    } else {
                        Some(version.clone())
                    };
                    store.record(failure_status(&e), &version, format!("{e:#}"), suppressed)?;
                    return Err(e);
                }
            };
            let next = Receipt { version, sha256: digest(&candidate)?, ..receipt.clone() };
            replace(&store, &host, receipt, next, &candidate, background, viewer_was_running).await
        }
        .await;
        let _ = fs::remove_dir_all(&stage);
        work
    }
    .await;
    // an interrupted transaction (the journal still there, its recovery failed) is `update recover`'s, the instances'
    // record with it
    let settled = !store.journal().try_exists().unwrap_or(true);
    if let Some(f) = fleet.as_mut().filter(|_| settled) {
        if result.is_ok() {
            f.at(super::fleet::Phase::Committed)?;
        } else if let Err(e) = f.start_daemons(&old_version).await {
            // stopped for an update that didn't get as far as the program (a download that failed): started again
            // on the program of before; the transaction put back and started them already when it got that far
            eprintln!("{e:#}");
        }
    }
    let mut viewers_up = true;
    if let Some(f) = fleet.as_ref().filter(|_| settled) {
        crate::service::resume_viewer(paused);
        viewers_up = f.start_viewers().await;
        f.finish(viewers_up)?;
    } else if settled {
        let was_paused = paused.is_some();
        if !crate::service::resume_viewer_checked(paused) {
            let installed_version = if result.is_ok() { &target_version } else { &old_version };
            if let Err(e) = super::fleet::record_pending_default_viewer(socket, installed_version) {
                eprintln!("{e:#}");
            }
            viewers_up = false;
        } else if (was_paused || matches!(service::viewer_find_checked(), Ok(None)))
            && let Err(e) = super::fleet::clear_pending_default_viewer()
        {
            eprintln!("{e:#}");
        }
    } else {
        crate::service::resume_viewer(paused);
    }
    result?;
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

/// [`service::pause_viewer`], unless an AI task is running
pub(super) async fn pause_viewer(socket: &Path) -> Result<Option<Service>> {
    if crate::service::viewer_find().is_some_and(|s| crate::service::running(&s)) {
        // a running viewer may run a task: not known (the list can't be read) counts as one
        let list = ictl_protocol::task_list(socket).await.map_err(|e| {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::trf!(
                    "正忙：查不了任务（{e}），没有升级",
                    "busy: the tasks can't be listed ({e}); not updated"
                )
            )
        })?;
        ensure!(
            !list.iter().any(|t| t.active()),
            "{}",
            ictl_l10n::tr!("正忙：有 AI 任务在进行", "busy: an AI task is running")
        );
    }
    service::pause_viewer()
}

/// The outcome recorded when staging a release fails. A release that only isn't marked for unattended
/// installation is no failure: the automatic job leaves it to `iphone-control update` (and doesn't download it
/// again)
fn failure_status(e: &anyhow::Error) -> &'static str {
    if e.is::<archive::NeedsOperator>() { "needs_operator" } else { "failed" }
}

pub fn unpin() -> Result<()> {
    let mut receipt = read_receipt()?;
    let (store, _) = managed(&receipt)?;
    receipt.pinned = false;
    write_json(&store.receipt, &receipt)
}

fn same_install(a: &Receipt, b: &Receipt) -> bool {
    a.schema == b.schema
        && a.binary_path == b.binary_path
        && a.publisher == b.publisher
        && a.target == b.target
        && a.service == b.service
}

async fn resume(store: &Store, host: &impl Services, tx: &Transaction) -> Result<()> {
    let _maintenance = host.exclusive()?;
    host.mark_pending(&store.journal())?;
    let current = digest(&store.binary)?;
    if matches!(tx.phase, Phase::Confirmed) {
        ensure!(
            current == tx.new.sha256,
            "{}",
            ictl_l10n::tr!(
                "已确认的程序被改动过，保留这次升级的记录",
                "confirmed executable changed; preserving transaction"
            )
        );
        store.finish(tx)
    } else {
        restore_or_report(store, host, tx, "interrupted installation").await
    }
}

/// Resumes the default viewer after a single-instance transaction recovery settles.
/// Returns `true` when resumed cleanly or when the viewer service was explicitly uninstalled (`Ok(None)`),
/// and `false` if restarting failed or inspecting the viewer service returned an error.
fn recover_single_instance_viewer_with<T>(
    paused: Option<T>,
    viewer_was_running: bool,
    find_viewer: impl FnOnce() -> std::result::Result<Option<T>, String>,
    resume: impl FnOnce(Option<T>) -> bool,
) -> bool {
    if paused.is_some() {
        resume(paused)
    } else if viewer_was_running {
        match find_viewer() {
            Ok(Some(s)) => resume(Some(s)),
            // Viewer service was explicitly uninstalled while recovery was pending: nothing left to restore.
            Ok(None) => true,
            Err(e) => {
                eprintln!(
                    "{}",
                    ictl_l10n::trf!(
                        "默认实例的控制台原来在运行，现在查不了它的服务（{e}）：没有恢复",
                        "The default instance's viewer was running, and its service can't be checked now ({e}): not started again"
                    )
                );
                false
            }
        }
    } else {
        true
    }
}

pub async fn recover(socket: &Path, scheduled: bool) -> Result<()> {
    let receipt = read_receipt()?;
    let store = Store::open(&receipt.binary_path, receipt_path())?;
    let Some(tx) = read_json::<Transaction>(&store.journal())? else {
        // the program's own transaction is settled: what the instances' record says is left (`fleet`)
        drop(store);
        return super::fleet::recover(&receipt.version).await;
    };
    // the named daemons an interrupted update recorded: stopped and started again with the program
    let members = super::fleet::recorded_members();
    if scheduled
        && outcome(&store.binary)?.is_some_and(|o| o.status == "recovery_failed" && o.target_version == tx.new.version)
    {
        bail!(
            "{}",
            ictl_l10n::tr!(
                "自动恢复已暂停：先处理记下的错误，再运行 iphone-control update recover",
                "automatic recovery paused; resolve the recorded error and run update recover"
            )
        );
    }
    ensure!(
        same_install(&receipt, &tx.old)
            && same_install(&receipt, &tx.new)
            && (receipt.sha256 == tx.old.sha256 || receipt.sha256 == tx.new.sha256),
        "{}",
        ictl_l10n::tr!("升级记录和安装记录对不上", "journal and receipt do not match")
    );
    let caller = crate::canonical(&std::env::current_exe()?)?;
    let backup = store.dir.join(RECOVERY);
    ensure!(
        caller == store.binary || (caller == backup && digest(&backup)? == tx.old.sha256),
        "{}",
        ictl_l10n::tr!("恢复的入口不对", "invalid recovery entry point")
    );
    let service = service::managed(&store.binary, &receipt.service)?;
    // no task to ask about: the update had stopped the viewer, and nothing starts while its journal is there. Neither
    // does the daemon that would have to answer
    let paused = service::pause_viewer()?;
    let result = async {
        // Stop any running named-instance viewers recorded for this update before `check_clients` / `exclusive()`:
        // each named viewer holds the shared maintenance lease and would otherwise make `update recover` fail as busy.
        super::fleet::stop_viewers_for(&members).await?;
        // the named daemons the update recorded may run (some started on the new program before it was killed):
        // they are let past, and stopped by the recovery with the program
        check_clients(&store.binary, &service, service::managed_pid(&service, true)?, &members)?;
        let host = Host { service, socket, binary: &store.binary, members };
        resume(&store, &host, &tx).await
    }
    .await;
    if result.is_err() {
        crate::service::resume_viewer(paused);
        return result;
    }
    drop(store);
    let installed = read_receipt()?.version;
    if !super::fleet::has_record() {
        // Clear any stray intent/package marker while there is still no fleet record.
        super::fleet::recover(&installed).await?;
        // Single-instance recovery has no fleet record: restart the default viewer if it was paused for the swap
        // (either just now or before a crash, recorded in `tx.viewer_was_running`). If the viewer was explicitly
        // uninstalled (`Ok(None)`), treat it as nothing left to restore; otherwise persist a viewer-only
        // `Phase::Committed` record without `update-intent` so `update recover` can retry without blocking tasks.
        let viewer_up = recover_single_instance_viewer_with(
            paused,
            tx.viewer_was_running,
            service::viewer_find_checked,
            crate::service::resume_viewer_checked,
        );
        if !viewer_up {
            super::fleet::record_pending_default_viewer(socket, &installed)?;
            bail!(
                "{}",
                ictl_l10n::tr!(
                    "程序已恢复，但默认实例的控制台未能恢复运行：查看上方输出后运行 iphone-control update recover",
                    "The program was recovered, but the default instance's viewer failed to start again: check the output above and run iphone-control update recover"
                )
            );
        }
        return Ok(());
    }
    if paused.is_some() {
        if crate::service::resume_viewer_checked(paused)
            && let Err(e) = super::fleet::clear_pending_default_viewer()
        {
            eprintln!("{e:#}");
        }
    } else {
        crate::service::resume_viewer(paused);
    }
    super::fleet::recover(&installed).await
}

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, windows))]
mod tests_win;
