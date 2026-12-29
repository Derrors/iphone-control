//! Developer tools (`IPHONE_CONTROL_DEV_TOOLS`): the phone's logs, crash reports, installing and removing apps.
//!
//! The MCP server only lists these tools when the switch is on; the daemon always understands the requests.
//!
//! Logs come from os_trace_relay. It only streams what happens from now on, so the first `AppLogs` request
//! starts a capture into a ring buffer (at most [`MAX_LINES`]); later requests read from it, which is what makes
//! `since` work. The capture follows the controlled device: it stops when the daemon switches to another device or
//! the device goes offline, and after [`IDLE`] without a request (checked by the health check, see
//! [`Daemon::log_housekeeping`]), so a session that used the tool once doesn't keep a log stream running.
//!
//! The reader task only ever awaits the next entry: an entry is several reads, and cancelling one half-way (as a
//! `select!` against a timer would) leaves the stream out of step.
//!
//! The stream leaves out debug messages (see `ictl_device::Device::log_stream`: asking for them slows the phone), and
//! the info ones that still arrive are dropped ([`kept`]). It is still every process, tens of lines a second, so the
//! buffer is bounded by size as well as by count ([`MAX_BYTES`]): messages are cut to [`MAX_LINE_CHARS`] and processes
//! kept by name only when they arrive. How far back it reaches depends on how busy the phone is, so every answer says
//! so.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ictl_device::{AppInfo, LogEntry, LogLevel};
use tokio::task::JoinHandle;

use crate::core::{Daemon, Inner};

const MAX_LINES: usize = 20_000;
/// Text kept in the buffer (messages, process names, subsystems); the oldest lines go first
const MAX_BYTES: usize = 8 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(15 * 60);
/// Longest crash report text returned; the start holds the exception, the crashed thread and the app version
const MAX_REPORT_CHARS: usize = 40_000;
const MAX_LINE_CHARS: usize = 600;
/// The first line arrives a moment after recording starts; a gap larger than this means older lines were dropped
const DROPPED_MARGIN: u64 = 3;

pub(crate) struct Capture {
    udid: String,
    started: Instant,
    buf: Arc<Mutex<Buffer>>,
    last_query: Instant,
    task: JoinHandle<()>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
impl Capture {
    pub(crate) fn for_test(udid: impl Into<String>, task: JoinHandle<()>) -> Self {
        let now = Instant::now();
        Self { udid: udid.into(), started: now, buf: Arc::new(Mutex::new(Buffer::default())), last_query: now, task }
    }

    pub(crate) fn for_test_entries(udid: impl Into<String>, entries: Vec<LogEntry>, task: JoinHandle<()>) -> Self {
        let now = Instant::now();
        let mut buf = Buffer::default();
        for e in entries {
            buf.push(now, compact(e));
        }
        Self { udid: udid.into(), started: now, buf: Arc::new(Mutex::new(buf)), last_query: now, task }
    }
}

/// Outcome of reading a single crash report under privacy guard (`1A`).
pub(crate) enum CrashRead {
    Text(String),
    Protected(ictl_tasks::ProtectedMatch),
}

impl Daemon {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn app_logs(
        &self,
        g: &mut Inner,
        process: &str,
        grep: &str,
        since: Duration,
        limit: usize,
        errors_only: bool,
        privacy_active: bool,
        approved_task: Option<&ictl_tasks::Task>,
        one_shot_approved_bundle: Option<&str>,
    ) -> crate::error::Result<String> {
        let device = g.conn.device().cloned().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        // Ensure installed app executables are populated when privacy filtering is active so protected third-party
        // apps (1Password, banks, etc.) are filtered out by executable name in addition to built-in core processes.
        if privacy_active && self.cfg.privacy_policy.enabled {
            let _ = self.list_apps(g, false).await;
            let _ = self.list_apps(g, true).await;
        }
        let protected_procs = if privacy_active {
            crate::tools::privacy::ProtectedProcesses::from_cached(
                g,
                &self.cfg.privacy_policy,
                approved_task,
                one_shot_approved_bundle,
            )
        } else {
            crate::tools::privacy::ProtectedProcesses::default()
        };

        let running = g.dev.log_capture.as_ref().is_some_and(|c| c.udid == device.udid && !c.task.is_finished());
        if !running {
            let mut stream = device.log_stream().await?;
            let buf = Arc::new(Mutex::new(Buffer::default()));
            let b = buf.clone();
            let task = tokio::spawn(async move {
                // never cancelled mid-entry (see the module docs); stopped by aborting the task
                loop {
                    match stream.next().await {
                        Ok(e) => {
                            if kept(&e) {
                                b.lock().unwrap_or_else(|p| p.into_inner()).push(Instant::now(), compact(e));
                            }
                        }
                        Err(e) => {
                            tracing::debug!("app_logs stream ended: {e}");
                            break;
                        }
                    }
                }
            });
            let now = Instant::now();
            g.dev.log_capture = Some(Capture { udid: device.udid.clone(), started: now, buf, last_query: now, task });
        }
        if let Some(c) = g.dev.log_capture.as_mut() {
            c.last_query = Instant::now();
        }

        // an app's name or bundle ID → the process it runs as; anything else is taken as a process name
        let wanted = if process.is_empty() { None } else { Some(self.process_name(g, process).await) };
        let c = g.dev.log_capture.as_ref().expect("set above");
        let filter = LogFilter::new(wanted.as_deref(), grep, errors_only);
        let from = Instant::now().checked_sub(since);
        let (lines, oldest) = {
            let b = c.buf.lock().unwrap_or_else(|p| p.into_inner());
            let mut hits: Vec<String> = b
                .lines
                .iter()
                .rev()
                .filter(|(t, _)| from.is_none_or(|f| *t >= f))
                .filter(|(_, e)| !privacy_active || protected_procs.match_process(&e.process).is_none())
                .filter_map(|(t, e)| {
                    // Redact OTP BEFORE matching `grep` so regex/substring grep cannot act as an enumeration oracle.
                    let msg: std::borrow::Cow<'_, str> = if privacy_active {
                        std::borrow::Cow::Owned(ictl_ui::redact::redact_otp(&e.message).text)
                    } else {
                        std::borrow::Cow::Borrowed(&e.message)
                    };
                    filter.matches_message(e, &msg).then(|| format_line_with(t.elapsed(), e, &msg))
                })
                .take(limit)
                .collect();
            hits.reverse();
            (hits, b.lines.front().map(|(t, _)| t.elapsed().as_secs()))
        };
        let mut out = if running {
            ictl_l10n::trf!(
                "最近 {} 秒内 {} 行匹配(日志从 {} 秒前开始记录):",
                "In the last {} s, {} lines match (capture running for {} s):",
                since.as_secs(),
                lines.len(),
                c.started.elapsed().as_secs()
            )
        } else {
            ictl_l10n::tr!(
                "刚开始记录日志,这次调用之前的日志拿不到。复现问题后再调一次。",
                "Log capture started just now; lines from before this call aren't available. Reproduce the problem, then call again."
            )
            .to_owned()
        };
        if running && lines.is_empty() {
            out += ictl_l10n::tr!(" 没有。", " none.");
        }
        // the buffer may reach back less far than `since`: say how far, so a missing line isn't taken as "didn't happen"
        // (only when lines were really dropped: right after the start the first sentence already says how far it goes)
        let recording_for = c.started.elapsed().as_secs();
        if running && let Some(o) = oldest.filter(|o| *o < since.as_secs() && o + DROPPED_MARGIN < recording_for) {
            out += &ictl_l10n::trf!(
                "\n(缓冲里最早一行是 {o} 秒前,更早的已经挤出去了)",
                "\n(the oldest line in the buffer is from {o} s ago; earlier lines have been dropped)"
            );
        }
        for l in lines {
            out.push('\n');
            out += &l;
        }
        Ok(out)
    }

    /// Stops the log capture after [`IDLE`] without a request, or once its stream has ended. Called from the health
    /// check, which holds the daemon lock
    pub(crate) fn log_housekeeping(g: &mut Inner) {
        if g.dev.log_capture.as_ref().is_some_and(|c| c.last_query.elapsed() > IDLE || c.task.is_finished()) {
            g.dev.log_capture = None;
        }
    }

    /// The executable name of an installed app given by name or bundle ID, or `process` itself
    async fn process_name(&self, g: &mut Inner, process: &str) -> String {
        for system in [false, true] {
            if let Ok(apps) = self.list_apps(g, system).await
                && let Some(exe) = executable_for_process(process, &apps)
            {
                return exe;
            }
        }
        process.to_owned()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn crash_reports(
        &self,
        device: &ictl_device::Device,
        filter: &str,
        name: &str,
        privacy_active: bool,
        protected_procs: &crate::tools::privacy::ProtectedProcesses,
        approved_task: Option<&ictl_tasks::Task>,
        allow_protected_once: bool,
    ) -> crate::error::Result<CrashRead> {
        if !name.is_empty() {
            if name.contains('/') || name.contains("..") {
                return Err(ictl_l10n::tr!(
                    "name 要是 iphone_crash_reports 列出的文件名",
                    "name must be a file name listed by iphone_crash_reports"
                )
                .into());
            }
            if privacy_active
                && !allow_protected_once
                && let Some(matched) = protected_procs.match_crash_filename(name)
            {
                return Ok(CrashRead::Protected(matched.clone()));
            }
            #[cfg(test)]
            let data = {
                let backend = self.test_crash_reports.lock().unwrap_or_else(|p| p.into_inner()).clone();
                match backend {
                    Some(b) => (b.read)(name)?,
                    None => device.crash_report(name).await?,
                }
            };
            #[cfg(not(test))]
            let data = device.crash_report(name).await?;
            let raw_text = String::from_utf8_lossy(&data);
            if privacy_active && !allow_protected_once {
                let (header_bundle, header_proc) = crate::tools::privacy::extract_crash_report_identity(&raw_text);
                if let Some(bid) = header_bundle
                    && let Some(matched) = self.cfg.privacy_policy.match_bundle(&bid)
                    && !approved_task.is_some_and(|t| t.is_protected_approved(&matched.bundle_id))
                {
                    return Ok(CrashRead::Protected(matched));
                }
                if let Some(proc_name) = header_proc
                    && let Some(matched) = protected_procs.match_process(&proc_name)
                {
                    return Ok(CrashRead::Protected(matched.clone()));
                }
            }
            let text: std::borrow::Cow<'_, str> = if privacy_active {
                std::borrow::Cow::Owned(ictl_ui::redact::redact_otp(&raw_text).text)
            } else {
                raw_text
            };
            let n = text.chars().count();
            if n <= MAX_REPORT_CHARS {
                return Ok(CrashRead::Text(text.into_owned()));
            }
            let head: String = text.chars().take(MAX_REPORT_CHARS).collect();
            return Ok(CrashRead::Text(
                head + &ictl_l10n::trf!(
                    "\n…(共 {n} 个字符,只返回前 {MAX_REPORT_CHARS} 个)",
                    "\n… ({n} characters in total, only the first {MAX_REPORT_CHARS} returned)"
                ),
            ));
        }
        #[cfg(test)]
        let names = {
            let backend = self.test_crash_reports.lock().unwrap_or_else(|p| p.into_inner()).clone();
            match backend {
                Some(b) => (b.list)()?,
                None => device.crash_reports().await?,
            }
        };
        #[cfg(not(test))]
        let names = device.crash_reports().await?;
        let mut hidden = 0usize;
        let visible_names: Vec<String> = if privacy_active {
            names
                .into_iter()
                .filter(|n| {
                    if protected_procs.match_crash_filename(n).is_some() {
                        hidden += 1;
                        false
                    } else {
                        true
                    }
                })
                .collect()
        } else {
            names
        };
        let list = crash_list(visible_names, filter);
        let note = crate::tools::privacy::hidden_apps_note(hidden);
        if list.is_empty() {
            let empty = if filter.is_empty() {
                ictl_l10n::tr!("没有崩溃报告", "No crash reports").to_owned()
            } else {
                ictl_l10n::trf!("没有包含「{filter}」的崩溃报告", "No crash reports containing “{filter}”")
            };
            return Ok(CrashRead::Text(empty + &note));
        }
        Ok(CrashRead::Text(
            ictl_l10n::tr!(
                "崩溃报告(新的在前;用 name 取其中一份的内容):\n",
                "Crash reports (newest first; pass one as name to read it):\n"
            )
            .to_owned()
                + &list.join("\n")
                + &note,
        ))
    }

    /// Runs without holding the daemon lock (an install can take minutes), like re-signing
    /// Installs are queued one at a time inside `Device::install` (they share one upload path on the phone)
    pub(crate) async fn install_app(
        &self,
        device: &ictl_device::Device,
        pass: &crate::admission::Pass,
        path: &str,
    ) -> crate::error::Result<String> {
        let p = std::path::Path::new(path);
        if !p.exists() {
            return Err(ictl_l10n::trf!(
                "找不到 {path}(路径要在运行守护进程的机器上)",
                "{path} not found (the path is on the machine that runs the daemon)"
            )
            .into());
        }
        #[cfg(test)]
        if let Some(ops) = self.test_device_ops.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            ops.lock().unwrap_or_else(|p| p.into_inner()).push(format!("install:{path}"));
            return Ok(ictl_l10n::trf!("已安装 {path}", "Installed {path}"));
        }
        device.install(p).await?;
        // Clear the cached app list whenever this device is still under the same lease (including across a brief
        // Wi-Fi disappearance that advanced the attachment generation without dropping `g.dev`).
        let mut g = self.inner.lock().await;
        if pass.same_lease() && g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&device.udid)) {
            g.dev.invalidate_apps();
        }
        Ok(ictl_l10n::trf!("已安装 {path}", "Installed {path}"))
    }

    /// The bundle ID to uninstall for `app`. Uninstalling deletes the app's data, so unlike launching, the name must
    /// match exactly: a bundle ID or the whole display name. The app lists are read again first, so an app installed
    /// a moment ago is found. The uninstall itself is the caller's, without the device lock (`core`'s `Lane::Apart`)
    pub(crate) async fn uninstall_target_of(&self, g: &mut Inner, app: &str) -> crate::error::Result<String> {
        #[cfg(test)]
        if let Some((entered, release, bid)) = {
            let guard = self.test_uninstall_resolve.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().map(|h| (h.entered.clone(), h.release.clone(), h.bundle_id.clone()))
        } {
            entered.notify_one();
            release.notified().await;
            return Ok(bid);
        }
        g.dev.invalidate_apps();
        let user = self.list_apps(g, false).await?;
        let system = self.list_apps(g, true).await?;
        let mut all = Vec::with_capacity(user.len() + system.len());
        all.extend_from_slice(&user);
        all.extend_from_slice(&system);
        let bid = uninstall_target(app, &all)?;
        if is_wda_runner(&bid, g.persisted.wda_bundle.as_deref()) {
            return Err(ictl_l10n::trf!(
                "{bid} 是 WebDriverAgent,iphone-control 靠它控制手机,不能卸载",
                "{bid} is WebDriverAgent, which iphone-control needs to control the phone; it can't be uninstalled"
            )
            .into());
        }
        Ok(bid)
    }
}

/// The captured lines, bounded by [`MAX_LINES`] and [`MAX_BYTES`]
#[derive(Default)]
pub(crate) struct Buffer {
    lines: VecDeque<(Instant, LogEntry)>,
    bytes: usize,
}

impl Buffer {
    fn push(&mut self, at: Instant, e: LogEntry) {
        self.bytes += size(&e);
        self.lines.push_back((at, e));
        while self.lines.len() > MAX_LINES || self.bytes > MAX_BYTES {
            let Some((_, old)) = self.lines.pop_front() else { break };
            self.bytes -= size(&old);
        }
    }
}

fn size(e: &LogEntry) -> usize {
    e.process.len() + e.message.len() + e.subsystem.as_ref().map_or(0, String::len)
}

/// Only the default (Notice), Error and Fault levels are kept. The stream is started without debug messages, but some
/// processes still send Info ones (seen from MobileTimer on iOS 27.2.1); they are dropped here so the tool returns
/// what it says, and they don't take room in the buffer
fn kept(e: &LogEntry) -> bool {
    !matches!(e.level, LogLevel::Debug | LogLevel::Info)
}

/// What the buffer keeps of an entry: the process by name (the filter and the output only use the name) and the
/// message cut to [`MAX_LINE_CHARS`] (marked with `…`)
fn compact(mut e: LogEntry) -> LogEntry {
    if let Some(name) = e.process.rsplit('/').next()
        && name.len() < e.process.len()
    {
        e.process = name.to_owned();
    }
    if let Some((i, _)) = e.message.char_indices().nth(MAX_LINE_CHARS) {
        e.message.truncate(i);
        e.message.push('…');
    }
    e.message.shrink_to_fit();
    e
}

/// The bundle ID to uninstall: `app` is an installed bundle ID, or exactly one app's display name (ignoring case).
/// Anything else is refused, listing similar names, since a wrong guess deletes an app with its data
fn uninstall_target(app: &str, apps: &[AppInfo]) -> Result<String, String> {
    let app = app.trim();
    if app.is_empty() {
        return Err(ictl_l10n::tr!("app 不能为空", "app can't be empty").into());
    }
    if let Some(a) = apps.iter().find(|a| a.bundle_id.eq_ignore_ascii_case(app)) {
        return Ok(a.bundle_id.clone());
    }
    let exact: Vec<&AppInfo> = apps.iter().filter(|a| !a.hidden && a.name.eq_ignore_ascii_case(app)).collect();
    let line = |a: &&AppInfo| format!("{}\t{}", a.name, a.bundle_id);
    match exact.as_slice() {
        [one] => Ok(one.bundle_id.clone()),
        [] => {
            let needle = app.to_lowercase();
            let similar: Vec<String> = apps
                .iter()
                .filter(|a| !a.hidden && a.name.to_lowercase().contains(&needle))
                .take(5)
                .map(|a| line(&a))
                .collect();
            Err(if similar.is_empty() {
                ictl_l10n::trf!(
                    "没有装 \"{app}\"(卸载要用 Bundle ID 或完整的 App 名字),用 iphone_list_apps 查看",
                    "\"{app}\" is not installed (uninstalling needs the bundle ID or the full app name); see iphone_list_apps"
                )
            } else {
                ictl_l10n::trf!(
                    "没有名字正好是 \"{app}\" 的 App,没有卸载;卸载要用 Bundle ID 或完整的名字。相近的:\n{}",
                    "No app is named exactly \"{app}\", nothing uninstalled; uninstalling needs the bundle ID or the full name. Similar:\n{}",
                    similar.join("\n")
                )
            })
        }
        many => Err(ictl_l10n::trf!(
            "有 {} 个 App 叫 \"{app}\",没有卸载;用 Bundle ID 指定:\n{}",
            "{} apps are named \"{app}\", nothing uninstalled; pass the bundle ID:\n{}",
            many.len(),
            many.iter().map(line).collect::<Vec<_>>().join("\n")
        )),
    }
}

/// Resolves a log-filter `process` (bundle ID or visible display name) to its executable name.
/// Hidden system services (`SBAppTags: ["hidden"]`, e.g. `com.apple.CarPlaySettings` sorted ahead of
/// `com.apple.Preferences`) are skipped on display-name matching while still reachable by explicit bundle ID.
fn executable_for_process(process: &str, apps: &[AppInfo]) -> Option<String> {
    apps.iter()
        .find(|a| a.bundle_id == process || (!a.hidden && a.name == process))
        .filter(|a| !a.executable.is_empty())
        .map(|a| a.executable.clone())
}

/// The WDA runner this daemon signed, or any other WebDriverAgent build
fn is_wda_runner(bid: &str, signed: Option<&str>) -> bool {
    signed.is_some_and(|s| s.eq_ignore_ascii_case(bid)) || bid.to_ascii_lowercase().contains("webdriveragentrunner")
}

struct LogFilter<'a> {
    /// executable name, matched against the last path component, ignoring case
    process: Option<&'a str>,
    /// already lowercased ([`LogFilter::new`]): it is matched against up to 20,000 entries
    grep: String,
    errors_only: bool,
}

impl<'a> LogFilter<'a> {
    fn new(process: Option<&'a str>, grep: &str, errors_only: bool) -> Self {
        Self { process, grep: grep.to_lowercase(), errors_only }
    }

    #[cfg(test)]
    fn matches(&self, e: &LogEntry) -> bool {
        self.matches_message(e, &e.message)
    }

    fn matches_message(&self, e: &LogEntry, message: &str) -> bool {
        if self.errors_only && !matches!(e.level, LogLevel::Error | LogLevel::Fault) {
            return false;
        }
        if let Some(p) = self.process {
            let name = e.process.rsplit('/').next().unwrap_or_default();
            if !name.eq_ignore_ascii_case(p) {
                return false;
            }
        }
        if !self.grep.is_empty() {
            let g = &self.grep;
            let sub = e.subsystem.as_deref().unwrap_or_default();
            if !message.to_lowercase().contains(g) && !sub.to_lowercase().contains(g) {
                return false;
            }
        }
        true
    }
}

/// `-12.3s Process[pid] <Error> subsystem:category message`, the message cut to [`MAX_LINE_CHARS`]
#[cfg(test)]
fn format_line(age: Duration, e: &LogEntry) -> String {
    format_line_with(age, e, &e.message)
}

fn format_line_with(age: Duration, e: &LogEntry, message: &str) -> String {
    let name = e.process.rsplit('/').next().unwrap_or_default();
    let level = match e.level {
        LogLevel::Debug => "<Debug> ",
        LogLevel::Info => "<Info> ",
        LogLevel::Notice => "",
        LogLevel::Error => "<Error> ",
        LogLevel::Fault => "<Fault> ",
    };
    let sub = e.subsystem.as_deref().map(|s| format!("{s} ")).unwrap_or_default();
    // already cut when stored (`compact`); cut again for entries that didn't go through it
    let mut msg: String = message.chars().take(MAX_LINE_CHARS).collect();
    if msg.len() < message.len() {
        msg.push('…');
    }
    format!("-{:.1}s {name}[{}] {level}{sub}{}", age.as_secs_f64(), e.pid, msg.replace('\n', " ⏎ "))
}

/// Report files (not directories such as `Retired`), filtered, newest first, at most 50
fn crash_list(names: Vec<String>, filter: &str) -> Vec<String> {
    let f = filter.to_lowercase();
    let mut v: Vec<String> = names
        .into_iter()
        .filter(|n| n.contains('.') && !n.starts_with('.'))
        .filter(|n| f.is_empty() || n.to_lowercase().contains(&f))
        .collect();
    v.sort_by(|a, b| report_date(b).cmp(report_date(a)).then_with(|| a.cmp(b)));
    v.truncate(50);
    v
}

/// `MyApp-2026-11-08-120000.ips` → `2026-11-08-120000`, for sorting by date across apps. Searched in the whole name:
/// process names can contain dots (`com.apple.WebKit.WebContent-2026-….ips`, `Foo.cpu_resource-….ips`)
fn report_date(name: &str) -> &str {
    let b = name.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    (0..b.len().saturating_sub(16))
        .rev()
        .find(|&i| {
            digits(i..i + 4)
                && b[i + 4] == b'-'
                && digits(i + 5..i + 7)
                && b[i + 7] == b'-'
                && digits(i + 8..i + 10)
                && b[i + 10] == b'-'
                && digits(i + 11..i + 17)
        })
        .map_or("", |i| &name[i..i + 17])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(process: &str, level: LogLevel, msg: &str) -> LogEntry {
        LogEntry {
            pid: 42,
            process: process.into(),
            level,
            subsystem: Some("com.example:net".into()),
            message: msg.into(),
        }
    }

    #[test]
    fn uninstall_needs_an_exact_name() {
        let app = |n: &str, b: &str| AppInfo {
            name: n.into(),
            bundle_id: b.into(),
            executable: String::new(),
            path: String::new(),
            schemes: Vec::new(),
            hidden: false,
        };
        let apps = [
            app("Test Flight", "com.apple.TestFlight"),
            app("MyTest", "com.example.mytest"),
            app("Notes", "com.apple.mobilenotes"),
            app("Notes", "com.other.notes"),
            AppInfo {
                name: "PDUIApp".into(),
                bundle_id: "com.apple.PDUIApp".into(),
                executable: "PDUIApp".into(),
                path: "/Applications/PDUIApp.app".into(),
                schemes: Vec::new(),
                hidden: true,
            },
        ];
        assert!(uninstall_target("", &apps).is_err(), "empty must not match the first app");
        assert!(uninstall_target("  ", &apps).is_err());
        assert_eq!(uninstall_target("com.example.MyTest", &apps).as_deref(), Ok("com.example.mytest"));
        assert_eq!(uninstall_target("mytest", &apps).as_deref(), Ok("com.example.mytest"));
        let e = uninstall_target("Test", &apps).unwrap_err();
        assert!(e.contains("com.apple.TestFlight") && e.contains("com.example.mytest"), "{e}");
        assert!(uninstall_target("Notes", &apps).unwrap_err().contains("com.other.notes"), "ambiguous");
        assert!(uninstall_target("com.not.installed", &apps).is_err());
        let hidden_err = uninstall_target("PDUIApp", &apps).unwrap_err();
        assert!(
            !hidden_err.contains("com.apple.PDUIApp"),
            "hidden system app must not match display name: {hidden_err}"
        );
    }

    #[test]
    fn process_name_skips_hidden_system_service_sharing_display_name() {
        // System apps are sorted by `(name, bundle_id)`, so hidden `com.apple.CarPlaySettings` precedes
        // visible `com.apple.Preferences` when both share the display name "设置" / "Settings".
        let apps = [
            AppInfo {
                name: "设置".into(),
                bundle_id: "com.apple.CarPlaySettings".into(),
                executable: "CarPlaySettings".into(),
                path: "/Applications/CarPlaySettings.app".into(),
                schemes: Vec::new(),
                hidden: true,
            },
            AppInfo {
                name: "设置".into(),
                bundle_id: "com.apple.Preferences".into(),
                executable: "Preferences".into(),
                path: "/Applications/Preferences.app".into(),
                schemes: Vec::new(),
                hidden: false,
            },
        ];
        assert_eq!(executable_for_process("设置", &apps).as_deref(), Some("Preferences"));
        assert_eq!(executable_for_process("com.apple.CarPlaySettings", &apps).as_deref(), Some("CarPlaySettings"));
        assert_eq!(executable_for_process("com.apple.Preferences", &apps).as_deref(), Some("Preferences"));
    }

    #[test]
    fn wda_runner_cannot_be_uninstalled() {
        let signed = Some("com.facebook.WebDriverAgentRunner.xctrunner.ABC123");
        assert!(is_wda_runner("com.facebook.WebDriverAgentRunner.xctrunner.ABC123", signed));
        // another build of the runner, or ours before a re-sign changed the suffix
        assert!(is_wda_runner("com.example.WebDriverAgentRunner.xctrunner", None));
        assert!(!is_wda_runner("com.example.myapp", signed));
    }

    #[test]
    fn log_filter() {
        let app = "/private/var/containers/Bundle/Application/X/My App.app/MyApp";
        let e = entry(app, LogLevel::Error, "Request failed: timeout");
        let f = |process, grep, errors_only| LogFilter::new(process, grep, errors_only);
        assert!(f(Some("myapp"), "", false).matches(&e));
        assert!(!f(Some("App"), "", false).matches(&e));
        assert!(f(None, "TIMEOUT", true).matches(&e));
        assert!(f(None, "example:net", false).matches(&e));
        assert!(!f(None, "", true).matches(&entry(app, LogLevel::Notice, "ok")));
    }

    #[test]
    fn log_line_format() {
        let e = entry("/usr/libexec/backboardd", LogLevel::Fault, "a\nb");
        assert_eq!(format_line(Duration::from_millis(1500), &e), "-1.5s backboardd[42] <Fault> com.example:net a ⏎ b");
        let long = entry("/x/P", LogLevel::Notice, &"é".repeat(700));
        assert!(format_line(Duration::ZERO, &long).ends_with("é…"));
    }

    /// Lines are kept short and the buffer stays within its byte budget, dropping the oldest lines first
    #[test]
    fn buffer_is_bounded_by_size() {
        let e = compact(entry("/private/var/containers/X.app/MyApp", LogLevel::Debug, &"x".repeat(5000)));
        assert_eq!(e.process, "MyApp");
        assert_eq!(e.message.chars().count(), MAX_LINE_CHARS + 1);
        let mut b = Buffer::default();
        let t = Instant::now();
        let per = size(&e);
        for i in 0..(MAX_BYTES / per + 100) {
            b.push(t + Duration::from_micros(i as u64), e.clone());
        }
        assert!(b.bytes <= MAX_BYTES && b.lines.len() <= MAX_LINES, "{} bytes, {} lines", b.bytes, b.lines.len());
        assert_eq!(b.bytes, b.lines.iter().map(|(_, e)| size(e)).sum::<usize>());
        assert!(b.lines.front().unwrap().0 > t, "the oldest lines went first");
    }

    #[test]
    fn info_and_debug_entries_are_not_kept() {
        let level = |l| kept(&entry("/x/P", l, "m"));
        assert!(!level(LogLevel::Debug) && !level(LogLevel::Info));
        assert!(level(LogLevel::Notice) && level(LogLevel::Error) && level(LogLevel::Fault));
    }

    #[test]
    fn crash_reports_newest_first() {
        let names = vec![
            "Retired".into(),
            "MyApp-2026-11-07-090000.ips".into(),
            "Other-2026-11-08-120000.ips".into(),
            "MyApp-2026-11-08-101500.ips".into(),
        ];
        assert_eq!(
            crash_list(names.clone(), ""),
            ["Other-2026-11-08-120000.ips", "MyApp-2026-11-08-101500.ips", "MyApp-2026-11-07-090000.ips"]
        );
        assert_eq!(crash_list(names, "myapp").len(), 2);
        assert_eq!(report_date("JetsamEvent-2026-11-08-101500.ips"), "2026-11-08-101500");
        assert_eq!(report_date("weird.ips"), "");
        assert_eq!(report_date("com.apple.WebKit.WebContent-2026-11-09-101500.ips"), "2026-11-09-101500");
        assert_eq!(report_date("Foo.cpu_resource-2026-11-01-080000.ips.synced"), "2026-11-01-080000");
        let names =
            vec!["Old-2026-11-01-080000.ips".into(), "com.apple.WebKit.WebContent-2026-11-09-101500.ips".into()];
        assert_eq!(crash_list(names, "")[0], "com.apple.WebKit.WebContent-2026-11-09-101500.ips");
    }

    /// Kills mutation M17 & verifies Item 2 fix:
    /// - `app_logs` redacts OTP BEFORE matching `grep` (blocks `grep: "482910"` oracle, redacts `[OTP_REDACTED]` on
    ///   `grep: "验证码"`), filters out protected processes, and leaves exempt/unrestricted callers unredacted;
    /// - Inside an AI task, approving a one-shot `AppLogs { process: "1Password" }` confirmation returns `1Password`'s
    ///   OTP-redacted lines (not 0 lines!), still hides `Passbook`, and NEVER writes `1Password` into
    ///   `task.protected_approved`.
    #[tokio::test]
    async fn app_logs_filters_protected_processes_redacts_before_grep_and_honors_one_shot_approval() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = crate::core::tests::test_daemon("app-logs-privacy");
                let udid = "00008020-00DD00DD00DD00DD";
                let keep_alive = tokio::spawn(std::future::pending::<()>());
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: udid.into(),
                        device_id: 11,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.conn.state = crate::protocol::DeviceState::Ready;
                    g.dev.insert_apps(
                        false,
                        vec![
                            AppInfo {
                                bundle_id: "com.1password.1password".into(),
                                name: "1Password".into(),
                                executable: "1Password".into(),
                                path: String::new(),
                                schemes: Vec::new(),
                                hidden: false,
                            },
                            AppInfo {
                                bundle_id: "com.example.notes".into(),
                                name: "DemoNotes".into(),
                                executable: "DemoNotes".into(),
                                path: String::new(),
                                schemes: Vec::new(),
                                hidden: false,
                            },
                        ],
                    );
                    g.dev.insert_apps(true, Vec::new());
                    g.dev.log_capture = Some(Capture::for_test_entries(
                        udid,
                        vec![
                            entry("DemoNotes", LogLevel::Notice, "您的验证码是 482910，5分钟内有效"),
                            entry("1Password", LogLevel::Notice, "vault sync 验证码是 739201"),
                            entry("Passbook", LogLevel::Notice, "wallet card updated"),
                        ],
                        keep_alive,
                    ));
                }

                // 1. Standalone MCP (privacy_active = true): `grep: "482910"` finds 0 matches (anti-oracle).
                let r_oracle = d
                    .handle(
                        crate::protocol::Request::AppLogs {
                            process: String::new(),
                            grep: "482910".into(),
                            since_secs: 60,
                            limit: 50,
                            errors_only: false,
                        },
                        Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text: oracle_txt, .. } = r_oracle else { panic!("{r_oracle:?}") };
                assert!(!oracle_txt.contains("482910") && !oracle_txt.contains("DemoNotes"), "{oracle_txt}");

                // 2. Standalone MCP: `grep: "验证码"` matches DemoNotes with [OTP_REDACTED], excludes 1Password & Passbook.
                let r_redacted = d
                    .handle(
                        crate::protocol::Request::AppLogs {
                            process: String::new(),
                            grep: "验证码".into(),
                            since_secs: 60,
                            limit: 50,
                            errors_only: false,
                        },
                        Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text: red_txt, .. } = r_redacted else {
                    panic!("{r_redacted:?}");
                };
                assert!(red_txt.contains("DemoNotes") && red_txt.contains("[OTP_REDACTED]"), "{red_txt}");
                assert!(
                    !red_txt.contains("482910") && !red_txt.contains("1Password") && !red_txt.contains("Passbook"),
                    "{red_txt}"
                );

                // 3. Exempt viewer (`watched: true`): `grep: "482910"` sees unredacted plaintext.
                let r_watched = d
                    .handle(
                        crate::protocol::Request::AppLogs {
                            process: String::new(),
                            grep: "482910".into(),
                            since_secs: 60,
                            limit: 50,
                            errors_only: false,
                        },
                        Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                let crate::protocol::Response::Text { text: w_txt, .. } = r_watched else { panic!("{r_watched:?}") };
                assert!(w_txt.contains("482910"), "{w_txt}");

                // 4. Standalone MCP explicitly querying `process: "1Password"` is hard-denied.
                let req_1pw = crate::protocol::Request::AppLogs {
                    process: "1Password".into(),
                    grep: String::new(),
                    since_secs: 60,
                    limit: 50,
                    errors_only: false,
                };
                let r_deny = d.handle(req_1pw.clone(), Instant::now(), crate::core::CallCtx::default()).await;
                assert!(matches!(r_deny, crate::protocol::Response::Error { .. }), "{r_deny:?}");
                assert_eq!(r_deny.delivery(&req_1pw), crate::protocol::Delivery::NotSent);
                assert_eq!(r_deny.failure_stage(), Some(crate::protocol::FailureStage::Preflight));

                // 5. AI task querying `process: "1Password"`: prompts once, after approval returns 1Password's OTP-redacted
                //    log line (NOT 0 lines!), still excludes Passbook, and does NOT write `protected_approved`.
                let (task, tok) = d.tasks.open("查日志", "test", Some(udid), Vec::new(), None).unwrap();
                let d_ref = Arc::clone(&d);
                let tok1 = tok.clone();
                let req1 = req_1pw.clone();
                let fut = tokio::task::spawn_local(async move {
                    d_ref
                        .handle(req1, Instant::now(), crate::core::CallCtx { task: Some(tok1), ..Default::default() })
                        .await
                });
                for _ in 0..80 {
                    if d.tasks.infos().iter().any(|i| i.id == task.id() && i.state == "waiting") {
                        let ctrl = crate::protocol::Request::TaskControl {
                            id: task.id().to_owned(),
                            action: "confirm".into(),
                            step: None,
                            approve: true,
                            by: None,
                            for_pid: None,
                            text: None,
                        };
                        let _ = d.tasks.handle(&ctrl, None, None, &mut None).await;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let r_ok = fut.await.unwrap();
                let crate::protocol::Response::Text { text: log_txt, .. } = r_ok else { panic!("{r_ok:?}") };
                assert!(
                    log_txt.contains("1Password")
                        && log_txt.contains("vault sync")
                        && log_txt.contains("[OTP_REDACTED]"),
                    "one-shot approved AI task AppLogs must return redacted 1Password log: {log_txt}"
                );
                assert!(!log_txt.contains("739201") && !log_txt.contains("Passbook"), "{log_txt}");
                assert!(
                    !task.is_protected_approved("com.1password.1password"),
                    "one-shot AppLogs approval must NEVER persist in task.protected_approved"
                );
                task.end(ictl_tasks::End::Completed, "done");
            })
            .await;
    }

    /// Kills mutation M18: exercises `Lane::Apart` + `Daemon::crash_reports` end-to-end:
    /// listing filters protected filenames with hidden count note, reading by protected filename or `.ips` header
    /// `bundleID` is blocked for standalone MCP, normal report OTPs are redacted, watched viewer stays unfiltered,
    /// and AI task reading a protected report confirms one-shot without writing `protected_approved`.
    #[tokio::test]
    async fn crash_reports_filters_protected_files_blocks_header_bundle_and_redacts_otp() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = crate::core::tests::test_daemon("crash-reports-privacy");
                let udid = "00008020-00EE00EE00EE00EE";
                let read_hits = Arc::new(AtomicUsize::new(0));
                let read_hits_cb = Arc::clone(&read_hits);
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: udid.into(),
                        device_id: 12,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.conn.state = crate::protocol::DeviceState::Ready;
                    g.dev.insert_apps(
                        false,
                        vec![AppInfo {
                            bundle_id: "com.1password.1password".into(),
                            name: "1Password".into(),
                            executable: "1Password".into(),
                            path: String::new(),
                            schemes: Vec::new(),
                            hidden: false,
                        }],
                    );
                }
                *d.test_crash_reports.lock().unwrap() = Some(crate::core::TestCrashBackend {
                    list: Arc::new(|| {
                        Ok(vec![
                            "1Password-2026-12-29-120000.ips".into(),
                            "PassbookUIService-2026-12-29-110000.ips".into(),
                            "DemoNotes-2026-12-29-100000.ips".into(),
                        ])
                    }),
                    read: Arc::new(move |name| {
                        read_hits_cb.fetch_add(1, Ordering::SeqCst);
                        let body = match name {
                            "1Password-2026-12-29-120000.ips" => {
                                "{\"app_name\":\"1Password\",\"bundleID\":\"com.1password.1password\"}\n验证码 884210"
                            }
                            "Renamed-2026-12-29-120000.ips" => {
                                "{\"app_name\":\"Neutral\",\"bundleID\":\"com.1password.1password\"}\ncrash"
                            }
                            "DemoNotes-2026-12-29-100000.ips" => {
                                "{\"app_name\":\"DemoNotes\",\"bundleID\":\"com.example.notes\"}\n您的验证码是 482910，5分钟内有效"
                            }
                            other => return Err(format!("missing {other}").into()),
                        };
                        Ok(body.as_bytes().to_vec())
                    }),
                });

                // 1. Standalone MCP listing hides 1Password & PassbookUIService and appends hidden count.
                let r_list = d
                    .handle(
                        crate::protocol::Request::CrashReports { filter: String::new(), name: String::new() },
                        Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text: list_txt, .. } = r_list else { panic!("{r_list:?}") };
                assert!(list_txt.contains("DemoNotes-2026-12-29-100000.ips"), "{list_txt}");
                assert!(!list_txt.contains("1Password") && !list_txt.contains("PassbookUIService"), "{list_txt}");
                assert!(list_txt.contains("2"), "must report 2 hidden protected crash reports: {list_txt}");

                // 2. Standalone MCP reading protected filename hard-denies WITHOUT even fetching report bytes.
                let req_by_name = crate::protocol::Request::CrashReports {
                    filter: String::new(),
                    name: "1Password-2026-12-29-120000.ips".into(),
                };
                let r_by_name = d.handle(req_by_name.clone(), Instant::now(), crate::core::CallCtx::default()).await;
                assert!(matches!(r_by_name, crate::protocol::Response::Error { .. }), "{r_by_name:?}");
                assert_eq!(r_by_name.delivery(&req_by_name), crate::protocol::Delivery::NotSent);
                assert_eq!(r_by_name.failure_stage(), Some(crate::protocol::FailureStage::Preflight));
                assert_eq!(read_hits.load(Ordering::SeqCst), 0, "filename block must not fetch report bytes");

                // 3. Standalone MCP reading neutral filename whose `.ips` header names protected `bundleID` is blocked.
                let req_hdr = crate::protocol::Request::CrashReports {
                    filter: String::new(),
                    name: "Renamed-2026-12-29-120000.ips".into(),
                };
                let r_hdr = d.handle(req_hdr.clone(), Instant::now(), crate::core::CallCtx::default()).await;
                assert!(matches!(r_hdr, crate::protocol::Response::Error { .. }), "{r_hdr:?}");
                assert_eq!(r_hdr.delivery(&req_hdr), crate::protocol::Delivery::NotSent);
                assert_eq!(r_hdr.failure_stage(), Some(crate::protocol::FailureStage::Preflight));

                // 4. Standalone MCP reading normal report redacts OTP in body.
                let r_norm = d
                    .handle(
                        crate::protocol::Request::CrashReports {
                            filter: String::new(),
                            name: "DemoNotes-2026-12-29-100000.ips".into(),
                        },
                        Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await;
                let crate::protocol::Response::Text { text: norm_txt, .. } = r_norm else { panic!("{r_norm:?}") };
                assert!(norm_txt.contains("[OTP_REDACTED]") && !norm_txt.contains("482910"), "{norm_txt}");

                // 5. Watched viewer sees full list and unredacted report.
                let r_w_list = d
                    .handle(
                        crate::protocol::Request::CrashReports { filter: String::new(), name: String::new() },
                        Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                let crate::protocol::Response::Text { text: w_list_txt, .. } = r_w_list else { panic!() };
                assert!(w_list_txt.contains("1Password") && w_list_txt.contains("PassbookUIService"), "{w_list_txt}");

                let r_w_read = d
                    .handle(
                        crate::protocol::Request::CrashReports {
                            filter: String::new(),
                            name: "DemoNotes-2026-12-29-100000.ips".into(),
                        },
                        Instant::now(),
                        crate::core::CallCtx { watched: true, ..Default::default() },
                    )
                    .await;
                let crate::protocol::Response::Text { text: w_read_txt, .. } = r_w_read else { panic!() };
                assert!(w_read_txt.contains("482910"), "{w_read_txt}");

                // 6. AI task reading protected crash report confirms one-shot, redacts OTP, never writes `protected_approved`.
                let (task, tok) = d.tasks.open("查崩溃", "test", Some(udid), Vec::new(), None).unwrap();
                let d_ref = Arc::clone(&d);
                let fut = tokio::task::spawn_local(async move {
                    d_ref
                        .handle(
                            req_by_name,
                            Instant::now(),
                            crate::core::CallCtx { task: Some(tok), ..Default::default() },
                        )
                        .await
                });
                for _ in 0..80 {
                    if d.tasks.infos().iter().any(|i| i.id == task.id() && i.state == "waiting") {
                        let ctrl = crate::protocol::Request::TaskControl {
                            id: task.id().to_owned(),
                            action: "confirm".into(),
                            step: None,
                            approve: true,
                            by: None,
                            for_pid: None,
                            text: None,
                        };
                        let _ = d.tasks.handle(&ctrl, None, None, &mut None).await;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let r_task = fut.await.unwrap();
                let crate::protocol::Response::Text { text: task_txt, .. } = r_task else { panic!("{r_task:?}") };
                assert!(task_txt.contains("[OTP_REDACTED]") && !task_txt.contains("884210"), "{task_txt}");
                assert!(!task.is_protected_approved("com.1password.1password"));
                task.end(ictl_tasks::End::Completed, "done");
            })
            .await;
    }
}
