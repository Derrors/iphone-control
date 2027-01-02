//! AI tasks from the web viewer: a prompt typed on the page goes to a local agent (Claude Code or Codex), which works
//! the phone through `iphone-control mcp`, and the page follows every step.
//!
//! The task itself lives in the daemon (docs/task-control.md, D17): this opens it ([`protocol::open_task`]), keeps
//! its lease while the agent runs, and runs the agent with the task's token, so the agent's MCP server takes part in
//! the task. The daemon holds the agent while the user pauses or takes over, refuses anyone else's actions meanwhile,
//! records the steps and waits for confirmations; the page follows the task's events and controls it through here.
//! What this adds is the agent: its process (in its own process group, with only this program's MCP server and none
//! of its built-in tools that touch the machine), what it says it is doing (sent as notes, shown with the next step)
//! and its summary when it exits. When the task ends some other way (stopped on the page or with
//! `iphone-control task stop`), the agent is stopped too.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ictl_protocol::{self as protocol, CappedLineReader, Request, Response, read_line_capped};
use serde_json::{Map, Value, json};
use tokio::io::BufReader;

/// Longest prompt accepted (the page limits the text box to the same)
pub const MAX_PROMPT: usize = 4000;
/// Most apps a task from the page may be limited to (docs/task-control.md 5.5); a name or bundle ID is at most
/// `MAX_APP_LEN` characters
pub const MAX_SCOPE_APPS: usize = 30;
const MAX_APP_LEN: usize = 200;
/// Hard per-line memory cap when reading agent stdout/stderr; oversized lines are drained to `\n` without allocating.
const MAX_AGENT_LINE: usize = 1024 * 1024;
/// Maximum time to drain buffered stdout lines after the agent leader exits (a grandchild may keep stdout open).
const STDOUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Additional bounded window to finish locally parsing already-buffered stdout lines (without sending `TaskNote` RPCs)
/// after a slow note timed out during post-exit drain, so trailing `result` summary/error lines are not dropped.
const STDOUT_PARSE_GRACE: Duration = Duration::from_millis(500);
/// Maximum time to wait for stderr EOF after the agent leader exits (a grandchild may keep the pipe open).
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Claude,
    Codex,
}

impl Backend {
    pub const ALL: [Backend; 2] = [Backend::Claude, Backend::Codex];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.id() == s)
    }

    /// The CLI on `PATH`
    pub fn find(self) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        #[cfg(unix)]
        return std::env::split_paths(&path).map(|d| d.join(self.id())).find(|p| is_executable(p));
        // Windows: by extension (npm installs a .cmd shim), not by mode
        #[cfg(windows)]
        std::env::split_paths(&path)
            .flat_map(|d| ["exe", "cmd"].map(|ext| d.join(self.id()).with_extension(ext)))
            .find(|p| p.is_file())
    }
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `[{ id, name, available }]` for the page's agent picker
pub fn backends() -> Value {
    Value::Array(
        Backend::ALL.iter().map(|b| json!({"id": b.id(), "name": b.name(), "available": b.find().is_some()})).collect(),
    )
}

pub struct Agents {
    /// This program, for the agent's MCP server
    exe: PathBuf,
    socket: PathBuf,
    /// Where the agent works
    workdir: PathBuf,
    /// The tasks' token files ([`TokenFile`]), beside the working directory rather than in it
    tokens: PathBuf,
    /// The process groups of the agents running now ([`Self::stop_all`])
    running: std::sync::Mutex<std::collections::HashSet<u32>>,
    /// Test-only agent binary override so HTTP route tests don't depend on `PATH`
    #[cfg(test)]
    fake_program: Option<PathBuf>,
}

/// Takes an agent's process group off [`Agents::running`] when its run ends. A run that ends before the agent was
/// waited for (an error reading its output) stops the group first, so nothing of it is left running; once it was
/// waited for (`waited`), the group isn't signalled any more: its id may be another process's by then
struct Running<'a> {
    agents: &'a Agents,
    pid: Option<u32>,
    waited: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            if !self.waited {
                ictl_fs::procgroup::stop(pid);
            }
            self.agents.running.lock().unwrap_or_else(|p| p.into_inner()).remove(&pid);
        }
    }
}

/// The task's token for the agent's MCP server, in a file of its own (0600, in the agent's private directory) instead
/// of the command line, which every user on the machine can read (`ps`). Removed when the run ends
struct TokenFile(PathBuf);

impl TokenFile {
    /// In `dir` (the private directory's `tokens`, not the agent's working directory), under a name no other run of
    /// this process has (a counter: clocks with microseconds only gave two runs the same name)
    fn new(dir: &Path, token: &str) -> std::io::Result<Self> {
        use ictl_fs::unixfs::OpenOptionsExt;
        use std::io::Write;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("task-{}-{n}.token", std::process::id()));
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        // removed again if the write fails
        let file = Self(path);
        f.write_all(token.as_bytes())?;
        Ok(file)
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Variables of this program's settings that the agent has no use for and shouldn't see: notification keys, the
/// viewer's login (the agent's MCP server reads the settings file itself, so nothing it needs is lost)
const HIDDEN_FROM_AGENT: [&str; 10] = [
    ictl_protocol::env::TG_BOT_TOKEN,
    ictl_protocol::env::BARK_KEY,
    ictl_protocol::env::VIEWER_TOKEN,
    ictl_protocol::env::TASK_TOKEN,
    // the agent works on this machine's phone: its MCP server mustn't be sent to another viewer (with the token file
    // it would refuse to start)
    ictl_protocol::env::URL,
    ictl_protocol::env::CA,
    // nor to another instance's socket, nor to an HTTP endpoint (docs/dev/multi-instance-plan.md 3.1)
    ictl_protocol::env::INSTANCE,
    ictl_protocol::env::MCP_URL,
    // control mode for viewer-launched tasks is owned dynamically by the daemon task, not inherited from host shell
    ictl_protocol::env::MODE,
    // secret handle opt-in belongs to the daemon process only, never the agent child
    ictl_protocol::env::ALLOW_SECRET_HANDLES,
];

/// The oldest Codex a task is given to: the first one checked to take every option of [`CODEX_ISOLATION`] and
/// [`CODEX_OFF`] and to offer the model nothing but the phone tools with them
const CODEX_MIN: (u32, u32, u32) = (0, 160, 0);
/// How long `codex --version` may take (the npm package starts through Node)
const CODEX_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Leaves Codex only the phone tools, like `--tools ""` does for Claude Code. The read-only sandbox alone doesn't: its
/// shell reads every file the user can, and a ChatGPT login brings the account's apps. What stays is harmless:
/// `apply_patch` (refused by the sandbox), a clock, and the resources of our own MCP server, which has none
const CODEX_ISOLATION: &[&str] = &[
    // the user's MCP servers, hooks, plugins and approvals stay out; the login is still the user's
    "--ignore-user-config",
    "--ignore-rules",
    // a key this Codex doesn't know is an error, not a limit silently missing
    "--strict-config",
    "--sandbox",
    "read-only",
    "-c",
    "approval_policy=\"never\"",
    "-c",
    "web_search=\"disabled\"",
    "-c",
    "agents.enabled=false",
    "-c",
    "skills.include_instructions=false",
    "-c",
    "skills.bundled.enabled=false",
    "-c",
    "project_doc_max_bytes=0",
];

/// Codex features switched off for a task (`--disable`; a name Codex doesn't know stops it at once)
const CODEX_OFF: &[&str] = &[
    // commands and files
    "shell_tool",
    "unified_exec",
    "shell_snapshot",
    "view_image",
    "workspace_dependencies",
    // the account's apps, plugins, and commands run on Codex's own events
    "apps",
    "plugins",
    "remote_plugin",
    "tool_suggest",
    "skill_mcp_dependency_install",
    "hooks",
    // this machine's browser and screen
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "in_app_browser",
    "computer_use",
    // the rest that isn't the phone
    "multi_agent",
    "image_generation",
    "goals",
    "sleep_tool",
];

/// The version in `codex --version`'s output (`codex-cli 0.174.0`, `codex-cli 0.175.0-alpha.2`)
fn codex_version(out: &str) -> Option<(u32, u32, u32)> {
    let v = out.lines().find_map(|l| l.trim().strip_prefix("codex-cli "))?;
    let mut n = v.split(['-', '+', ' ']).next()?.split('.').map(|p| p.parse::<u32>().ok());
    let version = (n.next()??, n.next()??, n.next()??);
    n.next().is_none().then_some(version)
}

/// Refuses a Codex older than [`CODEX_MIN`], or one that doesn't say its version: it couldn't be kept to the phone
/// tools. `Err` is a message for the page
async fn check_codex(program: &Path) -> Result<(), String> {
    let mut cmd = agent_command(Backend::Codex, program);
    cmd.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let found = match tokio::time::timeout(CODEX_VERSION_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => codex_version(&String::from_utf8_lossy(&out.stdout)),
        _ => None,
    };
    let (a, b, c) = CODEX_MIN;
    match found {
        Some(v) if v >= CODEX_MIN => Ok(()),
        Some((x, y, z)) => Err(ictl_l10n::trf!(
            "这台机器上的 Codex 是 {x}.{y}.{z}，太旧，没法限制它只用手机工具，任务没有开始。请升级到 {a}.{b}.{c} 或更新的版本（npm install -g @openai/codex）",
            "Codex on this machine is {x}.{y}.{z}, too old to be limited to the phone tools, so the task wasn't started. Update it to {a}.{b}.{c} or later (npm install -g @openai/codex)"
        )),
        None => Err(ictl_l10n::trf!(
            "查不到这台机器上 Codex 的版本（{} --version），没法确认能限制它只用手机工具，任务没有开始。需要 {a}.{b}.{c} 或更新的版本",
            "Couldn't tell the version of Codex on this machine ({} --version), so it can't be sure to be limited to the phone tools and the task wasn't started. It needs {a}.{b}.{c} or later",
            program.display()
        )),
    }
}

/// The model settings of a Codex task: the user's own configuration isn't read, so they have settings here. With an
/// address, requests go there instead of to the login's service, with [`env::CODEX_API_KEY`] if it is set (named, not
/// given: the command line is no place for it) and never with the login
///
/// [`env::CODEX_API_KEY`]: ictl_protocol::env::CODEX_API_KEY
fn codex_model_args(get: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    use ictl_protocol::env;
    let q = |v: &str| Value::from(v).to_string();
    let mut set = Vec::new();
    if let Some(model) = get(env::CODEX_MODEL) {
        set.push(format!("model={}", q(&model)));
    }
    if let Some(effort) = get(env::CODEX_EFFORT) {
        set.push(format!("model_reasoning_effort={}", q(&effort)));
    }
    if let Some(url) = get(env::CODEX_BASE_URL) {
        let key = get(env::CODEX_API_KEY).map(|_| format!(",env_key={}", q(env::CODEX_API_KEY))).unwrap_or_default();
        set.push("model_provider=\"iphone-control\"".into());
        set.push(format!(
            "model_providers.iphone-control={{name=\"iphone-control\",base_url={},wire_api=\"responses\"{key}}}",
            q(&url)
        ));
    }
    set.into_iter().flat_map(|v| ["-c".to_owned(), v]).collect()
}

/// What an npm `.cmd` shim starts: node with a script, or an .exe. A batch file takes no argument with a line break in it
/// (`Command` refuses one), and the agent's instructions have some
#[cfg(windows)]
fn behind_shim(shim: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    if !shim.extension()?.eq_ignore_ascii_case("cmd") {
        return None;
    }
    let text = std::fs::read_to_string(shim).ok()?;
    let dir = shim.parent()?;
    // its last line: … "%_prog%"  "%dp0%\node_modules\@openai\codex\bin\codex.js" %*
    let line = text.lines().rfind(|l| l.trim_end().ends_with("%*"))?;
    let (before, target) = line.trim_end().strip_suffix("%*")?.trim_end().strip_suffix('"')?.rsplit_once('"')?;
    // the directory ends with a backslash already, so some shims leave out the one after it
    let target = ["%dp0%", "%~dp0"].into_iter().find_map(|d| target.strip_prefix(d))?.trim_start_matches('\\');
    let target = dir.join(target);
    let before = before.trim().trim_start_matches('@').to_ascii_lowercase();
    match target.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "exe" => Some((target, None)),
        // options for node itself between the two: not one of the shims known here
        "js" | "mjs" | "cjs" if before.ends_with('"') || before == "node" || before == "node.exe" => {
            let node = Some(dir.join("node.exe")).filter(|n| n.is_file());
            Some((node.unwrap_or_else(|| "node".into()), Some(target)))
        }
        _ => None,
    }
}

fn strip_agent_env_from(
    cmd: &mut tokio::process::Command,
    backend: Backend,
    env_keys: impl IntoIterator<Item = std::ffi::OsString>,
) {
    for k in HIDDEN_FROM_AGENT {
        cmd.env_remove(k);
    }
    if backend != Backend::Codex {
        cmd.env_remove(ictl_protocol::env::CODEX_API_KEY);
    }
    for k in env_keys {
        if ictl_protocol::env::is_secret_env_key(&k.to_string_lossy()) {
            cmd.env_remove(&k);
        }
    }
}

/// The agent's program, without the variables it has no use for
fn agent_command(backend: Backend, program: &Path) -> tokio::process::Command {
    #[cfg(unix)]
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    let mut cmd = {
        let (program, script) = behind_shim(program).unwrap_or_else(|| (program.into(), None));
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(script);
        cmd
    };
    strip_agent_env_from(&mut cmd, backend, std::env::vars_os().map(|(k, _)| k));
    // on Windows [`Running`] stops it: what it started is found through it, so it can't be killed before that
    cmd.kill_on_drop(cfg!(unix));
    cmd
}

/// The agent's working directory under `base`: this user's own (0700 / protected Windows ACL, not a link). The agent
/// reads what is there (`CLAUDE.md`, `AGENTS.md`, `.claude/`), so in a shared directory such as `/tmp` a name made by
/// someone else first isn't used: then one made just now, which nobody else can have
fn private_dir(base: &Path) -> std::io::Result<PathBuf> {
    private_dir_with(
        base,
        ictl_fs::ensure_private_dir,
        |p| std::fs::symlink_metadata(p).map(drop),
        ictl_fs::create_new_private_dir,
    )
}

fn private_dir_with(
    base: &Path,
    ensure: impl FnOnce(&Path) -> std::io::Result<()>,
    probe: impl FnOnce(&Path) -> std::io::Result<()>,
    mut create_new: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let uid = ictl_fs::unixfs::geteuid();
    let dir = base.join(format!("iphone-control-agent-{uid}"));
    match ensure(&dir) {
        Ok(()) => return Ok(dir),
        // The deterministic name was already taken by a symlink, non-directory, or another user's directory
        // (on Windows, another user's private DACL can also deny `symlink_metadata`, so treat any non-`NotFound`
        // probe as a candidate collision and let `create_new_private_dir` decide whether `base` is usable).
        Err(e)
            if matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists)
                && !probe(&dir).is_err_and(|m| m.kind() == std::io::ErrorKind::NotFound) => {}
        Err(e) => return Err(e),
    }
    for i in 0.. {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let fresh = base.join(format!("iphone-control-agent-{uid}-{}-{nanos}-{i}", std::process::id()));
        match create_new(&fresh) {
            Ok(()) => {
                tracing::warn!("{} isn't this user's own directory: the agent works in a new one", dir.display());
                return Ok(fresh);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && i < 100 => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("returns from the loop")
}

/// A directory of our own inside the private one (which nobody else can write to): made private if it isn't there
fn sub_dir(private: &Path, name: &str) -> std::io::Result<PathBuf> {
    let dir = private.join(name);
    ictl_fs::ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Token files left by an earlier viewer (killed before it could remove them): its agents were stopped with it, and
/// one of them could share a name with a new file once a process number comes round again. The directory is this
/// user's, shared by every viewer they run (another port, a test): a file is only removed when the process named in it
/// (`task-<pid>-<n>.token`) is this one (nothing of its own is made yet) or gone
fn clear_stale_tokens(dir: &Path) {
    let own = std::process::id();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("task-")?.strip_suffix(".token")?.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if e.file_type().is_ok_and(|t| t.is_file()) && (pid == own || gone(pid)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// No process has this number (one of another user's still counts as there)
#[cfg(windows)]
fn gone(pid: u32) -> bool {
    pid > 0 && !ictl_fs::procgroup::any_left(pid)
}

#[cfg(unix)]
fn gone(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn runtime_base_with(get: &dyn Fn(&str) -> Option<std::ffi::OsString>, fallback: PathBuf) -> PathBuf {
    get("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or(fallback)
}

impl Agents {
    pub fn new(socket: &Path) -> anyhow::Result<Arc<Self>> {
        Self::new_in(socket, &runtime_base_with(&|k| std::env::var_os(k), std::env::temp_dir()))
    }

    pub(crate) fn new_in(socket: &Path, base: &Path) -> anyhow::Result<Arc<Self>> {
        let private = private_dir(base)?;
        // the agent works in `work`; the tasks' tokens are kept beside it, not in what it works on
        let tokens = sub_dir(&private, "tokens")?;
        clear_stale_tokens(&tokens);
        Ok(Arc::new(Self {
            exe: std::env::current_exe()?,
            socket: socket.to_path_buf(),
            workdir: sub_dir(&private, "work")?,
            tokens,
            running: Default::default(),
            #[cfg(test)]
            fake_program: None,
        }))
    }

    #[cfg(test)]
    pub(crate) fn new_in_with_fake_program(socket: &Path, base: &Path, program: PathBuf) -> anyhow::Result<Arc<Self>> {
        let private = private_dir(base)?;
        let tokens = sub_dir(&private, "tokens")?;
        clear_stale_tokens(&tokens);
        Ok(Arc::new(Self {
            exe: std::env::current_exe()?,
            socket: socket.to_path_buf(),
            workdir: sub_dir(&private, "work")?,
            tokens,
            running: Default::default(),
            fake_program: Some(program),
        }))
    }

    /// Stops every running agent's process group and waits for them to go (the viewer is stopping): SIGTERM, and
    /// SIGKILL to whatever is left after [`ictl_fs::procgroup::GRACE`]
    pub async fn stop_all(&self) {
        let groups: Vec<u32> = self.running.lock().unwrap_or_else(|p| p.into_inner()).iter().copied().collect();
        if !groups.is_empty() {
            tracing::info!("viewer: stopping {} AI agent(s)", groups.len());
            ictl_fs::procgroup::stop_and_wait(&groups).await;
        }
    }

    /// Opens a task in the daemon and starts the agent on it; `Err` is a message for the page. `apps` limits the
    /// task to those apps (names or bundle IDs, resolved by the daemon); empty for no limit
    pub async fn start(self: &Arc<Self>, prompt: &str, backend: &str, apps: &[String]) -> Result<String, String> {
        self.start_with_mode(prompt, backend, apps, protocol::ControlMode::Drive, None).await
    }

    /// Like [`Self::start`], opening the task in an explicit progressive safety [`protocol::ControlMode`].
    /// `udid`: when `Some`, the task may only bind to that phone; the daemon refuses the open if it
    /// controls another by then (a device switch raced the start).
    pub async fn start_with_mode(
        self: &Arc<Self>,
        prompt: &str,
        backend: &str,
        apps: &[String],
        mode: protocol::ControlMode,
        udid: Option<&str>,
    ) -> Result<String, String> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(ictl_l10n::tr!("先写下要 AI 做的事", "Write what the AI should do first").into());
        }
        if prompt.chars().count() > MAX_PROMPT {
            return Err(ictl_l10n::trf!(
                "任务描述太长，最多 {MAX_PROMPT} 个字",
                "The task is too long, at most {MAX_PROMPT} characters"
            ));
        }
        let apps = scope_apps(apps)?;
        let Some(backend) = Backend::parse(backend) else {
            return Err(ictl_l10n::trf!("不认识的 agent「{backend}」", "Unknown agent “{backend}”"));
        };
        #[cfg(test)]
        let found = self.fake_program.clone().or_else(|| backend.find());
        #[cfg(not(test))]
        let found = backend.find();
        let Some(program) = found else {
            return Err(ictl_l10n::trf!(
                "这台机器上没有找到 {}（PATH 里没有 {}）",
                "{} isn't installed on this machine ({} isn't on PATH)",
                backend.name(),
                backend.id()
            ));
        };
        if backend == Backend::Codex {
            check_codex(&program).await?;
        }
        // the daemon resolves names and refuses an app the phone doesn't have
        let (opened, lease) =
            protocol::open_task_with_mode(&self.socket, prompt, backend.id(), &apps, mode, udid).await?;
        let id = opened.id.clone();
        let me = self.clone();
        let prompt = prompt.to_owned();
        let lang = ictl_l10n::lang();
        tokio::spawn(ictl_l10n::scope(lang, async move {
            let mut lease = lease;
            if let Err(e) = me.run(&opened.token, &mut lease, backend, &program, &prompt, &apps).await {
                let summary =
                    ictl_l10n::trf!("{} 没能启动或中途出错：{e}", "{} didn't start or failed: {e}", backend.name());
                me.finish(&opened.token, false, summary).await;
            }
            // only now: letting go of the lease first would end the task as abandoned instead
            drop(lease);
        }));
        Ok(id)
    }

    /// pause / resume / takeover / handback / stop / confirm / mode from the page. `by`: who, for the task's log;
    /// `from`: the local process that called the page's API, when known (the daemon refuses the task's agent)
    pub async fn control(
        &self,
        id: &str,
        action: &str,
        body: &Value,
        by: String,
        from: Option<u32>,
    ) -> Result<(), String> {
        let req = Request::TaskControl {
            id: id.to_owned(),
            action: action.to_owned(),
            step: body["step"].as_u64(),
            approve: body["approve"].as_bool().unwrap_or(false),
            by: Some(by),
            for_pid: from,
            text: body["text"].as_str().or_else(|| body["mode"].as_str()).map(str::to_owned),
        };
        match protocol::call(&self.socket, &req, Some(Duration::from_secs(10))).await {
            Ok(Response::Text { .. }) => Ok(()),
            Ok(Response::Error { message, .. }) => Err(message),
            Ok(Response::Image { caption, .. }) => Err(caption),
            Err(e) => Err(e.to_string()),
        }
    }

    /// A request on behalf of the task (its token): a note or the end
    async fn as_task(&self, token: &str, req: Request) {
        if let Err(e) = self.as_task_checked(token, req).await {
            tracing::warn!("task: {e}");
        }
    }

    /// Like [`Self::as_task`], surfacing transport failures and daemon error responses to the caller.
    async fn as_task_checked(&self, token: &str, req: Request) -> anyhow::Result<()> {
        let call = protocol::call(&self.socket, &req, Some(Duration::from_secs(10)));
        match protocol::as_task(Some(token.to_owned()), None, call).await {
            Ok(Response::Text { .. }) => Ok(()),
            Ok(Response::Error { message, .. }) => anyhow::bail!("{message}"),
            Ok(Response::Image { caption, .. }) => anyhow::bail!("{caption}"),
            Err(e) => Err(e.into()),
        }
    }

    async fn finish(&self, token: &str, ok: bool, summary: String) {
        self.as_task(token, Request::TaskFinish { ok, summary }).await;
    }

    /// Runs the agent until it exits, holding the task's lease
    async fn run(
        &self,
        token: &str,
        lease: &mut protocol::TaskStream,
        backend: Backend,
        program: &Path,
        prompt: &str,
        apps: &[String],
    ) -> anyhow::Result<()> {
        let token_file = TokenFile::new(&self.tokens, token)?;
        let mut cmd = agent_command(backend, program);
        cmd.args(self.agent_args(backend, &token_file.0, prompt, apps));
        cmd.current_dir(&self.workdir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // the agent's tool calls can wait for the user (a pause, a confirmation): no MCP timeout in practice
            .env("MCP_TOOL_TIMEOUT", "86400000");
        // Windows: no groups, procgroup::stop kills the tree by parent instead
        #[cfg(unix)]
        cmd.process_group(0);
        // the agent and what it starts may not control its task (answer its own confirmations, resume itself);
        // said before it starts, so nothing it does comes first — refuse to spawn if registration fails
        self.as_task_checked(token, Request::TaskAgent)
            .await
            .map_err(|e| anyhow::anyhow!("task agent registration failed: {e}"))?;
        let child = cmd.spawn()?;
        let pid = child.id();
        if let Some(pid) = pid {
            self.running.lock().unwrap_or_else(|p| p.into_inner()).insert(pid);
        }
        let mut running = Running { agents: self, pid, waited: false };
        let (mut summary, mut failure, mut last_text) = (None, None, None);
        let lease_done = std::pin::pin!(wait_lease_done(lease));
        let outcome = drive_agent_child(
            child,
            pid,
            &mut running.waited,
            STDOUT_DRAIN_TIMEOUT,
            STDERR_DRAIN_TIMEOUT,
            lease_done,
            |line, send_note| {
                let parsed = serde_json::from_slice::<Value>(&line).ok().and_then(|v| parse_line(backend, &v));
                let note = match parsed {
                    Some(Out::Thought(t)) => {
                        last_text = Some(t.clone());
                        send_note.then_some(t)
                    }
                    Some(Out::Summary(t)) => {
                        summary = Some(t);
                        None
                    }
                    Some(Out::Failure(t)) => {
                        failure = Some(t);
                        None
                    }
                    None => None,
                };
                async move {
                    if let Some(text) = note {
                        self.as_task(token, Request::TaskNote { text }).await;
                    }
                }
            },
        )
        .await?;
        if outcome.ended {
            return Ok(());
        }
        let status = outcome.status;
        let tail = outcome.stderr_tail;
        let ok = status.success() && failure.is_none();
        let summary = summary.or(last_text);
        let summary = match (ok, summary, failure) {
            (true, s, _) => s.unwrap_or_default(),
            (false, s, f) => {
                let why = f
                    .or_else(|| tail.iter().rev().find(|l| !l.trim().is_empty()).cloned())
                    .unwrap_or_else(|| ictl_l10n::trf!("{} 退出（{status}）", "{} exited ({status})", backend.name()));
                match s {
                    Some(s) => ictl_l10n::trf!("{s}\n（{why}）", "{s}\n({why})"),
                    None => why,
                }
            }
        };
        self.finish(token, ok, summary).await;
        Ok(())
    }

    /// The agent's command line. The task's token isn't on it (every user can read a command line): the MCP server
    /// reads it from `token_file`. The prompt comes last, after `--`, so whatever it starts with is never taken for
    /// an option (a prompt of `--permission-mode=bypassPermissions` would otherwise lift the agent's limits)
    fn agent_args(&self, backend: Backend, token_file: &Path, prompt: &str, apps: &[String]) -> Vec<String> {
        let guide = guidance(apps);
        let exe = self.exe.to_string_lossy().into_owned();
        let socket = self.socket.to_string_lossy().into_owned();
        let token_file = token_file.to_string_lossy().into_owned();
        let lang = ictl_l10n::lang();
        let mut env = Map::new();
        // the agent's tools answer in the task's language (this runs in its scope, see `start`)
        env.insert(ictl_protocol::env::LANG.into(), lang.code().into());
        let s = |v: &str| v.to_owned();
        match backend {
            Backend::Claude => {
                let args = ["--socket", &socket, "mcp", "--local", "--task-token-file", &token_file];
                let mcp = json!({"mcpServers": {"iphone": {"command": exe, "args": args, "env": env}}});
                // Merge task-scoped overrides on top of the user's `~/.claude/settings.json` so the task keeps their
                // OAuth/API credentials, model, and custom provider (`env`/`apiKeyHelper`), while blocking user and
                // installed-plugin hooks, auto-memory, and Claude-in-Chrome defaults (docs/decisions.md D27).
                let settings = json!({
                    "language": claude_language(lang),
                    "disableAllHooks": true,
                    "autoMemoryEnabled": false,
                    "claudeInChromeDefaultEnabled": false,
                });
                vec![
                    s("-p"),
                    s("--output-format"),
                    s("stream-json"),
                    s("--verbose"),
                    s("--strict-mcp-config"),
                    s("--mcp-config"),
                    mcp.to_string(),
                    s("--settings"),
                    settings.to_string(),
                    // none of the built-in tools (shell, files, web): only the phone
                    s("--tools"),
                    s(""),
                    s("--allowedTools"),
                    s("mcp__iphone"),
                    s("--disable-slash-commands"),
                    s("--permission-mode"),
                    s("dontAsk"),
                    s("--no-session-persistence"),
                    s("--append-system-prompt"),
                    guide.clone(),
                    s("--"),
                    s(prompt),
                ]
            }
            Backend::Codex => {
                // TOML values; a JSON string is a valid TOML basic string
                let q = |v: &str| Value::from(v).to_string();
                let env_toml = env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
                let mut args = vec![s("exec"), s("--json"), s("--skip-git-repo-check"), s("--ephemeral")];
                args.extend(CODEX_ISOLATION.iter().map(|a| s(a)));
                args.extend(CODEX_OFF.iter().flat_map(|f| [s("--disable"), s(f)]));
                args.extend(codex_model_args(&ictl_protocol::env::get));
                args.extend([
                    s("-C"),
                    self.workdir.to_string_lossy().into_owned(),
                    s("-c"),
                    format!("mcp_servers.iphone.command={}", q(&exe)),
                    s("-c"),
                    format!(
                        "mcp_servers.iphone.args=[{},{},{},{},{},{}]",
                        q("--socket"),
                        q(&socket),
                        q("mcp"),
                        q("--local"),
                        q("--task-token-file"),
                        q(&token_file)
                    ),
                    s("-c"),
                    format!("mcp_servers.iphone.env={{{env_toml}}}"),
                    s("-c"),
                    s("mcp_servers.iphone.tool_timeout_sec=86400"),
                    // the task gate asks the user where it matters (iphone_confirm); Codex's own approval for
                    // tools marked destructive would refuse every tap in a non-interactive run
                    s("-c"),
                    s("mcp_servers.iphone.default_tools_approval_mode=\"approve\""),
                    s("-c"),
                    s("suppress_unstable_features_warning=true"),
                    s("--"),
                    format!("{guide}\n\n{}{prompt}", ictl_l10n::tr!("任务：", "Task: ")),
                ]);
                args
            }
        }
    }
}

#[derive(Debug)]
struct ChildRun {
    status: std::process::ExitStatus,
    stderr_tail: Vec<String>,
    ended: bool,
}

async fn wait_lease_done(lease: &mut protocol::TaskStream) {
    while let Some(e) = lease.next().await {
        if e.event == "done" {
            return;
        }
    }
}

/// Drives a spawned agent child process in its own process group:
/// - reads capped stdout lines concurrently with `child.wait()` and external `lease_done` notifications, so a
///   grandchild inheriting stdout can never hang the runner once the leader exits;
/// - once stdout reaches EOF the stdout branch is disabled, but `child.wait()` and the lease keep being polled, so
///   a stop still reaches a leader that is alive but silent;
/// - drains buffered stdout and stderr lines after leader exit within bounded timeouts (unless externally stopped);
///   if a slow `TaskNote` RPC hits the drain deadline, stops sending further notes (`send_note = false`) while
///   continuing to parse already-buffered lines within [`STDOUT_PARSE_GRACE`] so trailing `result` lines are preserved;
/// - unconditionally tears down any surviving process-group members (`any_left` -> `stop_and_wait`) on all exit paths.
async fn drive_agent_child<F, Fut, L>(
    mut child: tokio::process::Child,
    pid: Option<u32>,
    waited: &mut bool,
    stdout_drain_timeout: Duration,
    stderr_drain_timeout: Duration,
    lease_done: L,
    on_stdout_line: F,
) -> anyhow::Result<ChildRun>
where
    F: FnMut(Vec<u8>, bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
    L: std::future::Future<Output = ()> + Unpin,
{
    let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow::anyhow!("no stderr"))?;
    let wait_fut = std::pin::pin!(child.wait());
    drive_agent_io(
        stdout,
        stderr,
        wait_fut,
        pid,
        waited,
        stdout_drain_timeout,
        stderr_drain_timeout,
        lease_done,
        on_stdout_line,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn drive_agent_io<R1, R2, W, F, Fut, L>(
    stdout: R1,
    stderr: R2,
    mut wait_fut: W,
    pid: Option<u32>,
    waited: &mut bool,
    stdout_drain_timeout: Duration,
    stderr_drain_timeout: Duration,
    mut lease_done: L,
    mut on_stdout_line: F,
) -> anyhow::Result<ChildRun>
where
    R1: tokio::io::AsyncRead + Unpin,
    R2: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Unpin,
    F: FnMut(Vec<u8>, bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
    L: std::future::Future<Output = ()> + Unpin,
{
    let mut errs = tokio::spawn(async move {
        let mut tail: Vec<String> = Vec::new();
        // by bytes like stdout: stopping at a line that isn't UTF-8 would leave the pipe full and the agent stuck
        let mut reader = BufReader::new(stderr);
        while let Ok(Some(l)) = read_line_capped(&mut reader, MAX_AGENT_LINE).await {
            tail.push(String::from_utf8_lossy(&l).trim_end_matches('\r').to_owned());
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
        tail
    });

    let mut reader = CappedLineReader::new(BufReader::new(stdout), MAX_AGENT_LINE);
    let mut stdout_eof = false;
    let mut ended = false;

    let status = loop {
        tokio::select! {
            line = reader.next_line(), if !stdout_eof => {
                let Some(line) = line? else {
                    stdout_eof = true;
                    continue;
                };
                on_stdout_line(line, true).await;
            }
            // Watch leader exit alongside stdout so a grandchild holding stdout open cannot hang the loop.
            // Mark `waited` only after `wait` succeeds so a wait error still lets `Running::drop` stop the group.
            s = &mut wait_fut => {
                let s = s?;
                *waited = true;
                break s;
            }
            // The task ended elsewhere (stopped, interrupted) or the daemon went away: stop the agent group too.
            () = &mut lease_done, if !ended => {
                ended = true;
                if let Some(pid) = pid {
                    ictl_fs::procgroup::stop(pid);
                }
            }
        }
    };

    // If the leader exited before stdout hit EOF (buffered trailing JSON lines, or a grandchild inheriting stdout),
    // drain remaining stdout within a bounded deadline unless the task was already stopped externally.
    let mut stdout_timed_out = false;
    if !stdout_eof && !ended {
        let mut deadline = tokio::time::Instant::now() + stdout_drain_timeout;
        let mut notes_timed_out = false;
        loop {
            match tokio::time::timeout_at(deadline, reader.next_line()).await {
                Ok(Ok(Some(line))) => {
                    if notes_timed_out {
                        // A slow note RPC already hit the drain deadline: keep parsing already-buffered lines locally
                        // (so a trailing `result` summary or `is_error: true` is preserved) without sending notes.
                        if tokio::time::timeout_at(deadline, on_stdout_line(line, false)).await.is_err() {
                            break;
                        }
                    } else if tokio::time::timeout_at(deadline, on_stdout_line(line, true)).await.is_err() {
                        // The callback (a TaskNote RPC) is bounded by the drain deadline: stop sending notes, then
                        // switch to a bounded local-parse grace window for the remaining buffered lines.
                        stdout_timed_out = true;
                        notes_timed_out = true;
                        deadline = tokio::time::Instant::now() + STDOUT_PARSE_GRACE;
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => {
                    stdout_timed_out = true;
                    break;
                }
            }
        }
    }

    let mut stderr_timed_out = false;
    let stderr_tail = if ended {
        errs.abort();
        Vec::new()
    } else {
        // Bound stderr drain so a grandchild holding stderr open can never hang the runner.
        match tokio::time::timeout(stderr_drain_timeout, &mut errs).await {
            Ok(Ok(tail)) => tail,
            Ok(Err(_)) => Vec::new(),
            Err(_) => {
                errs.abort();
                stderr_timed_out = true;
                Vec::new()
            }
        }
    };

    // Clean up any surviving grandchildren in the agent's process group on every exit path (normal, error, or stopped).
    if let Some(pid) = pid
        && (ended || stdout_timed_out || stderr_timed_out || ictl_fs::procgroup::any_left(pid))
    {
        ictl_fs::procgroup::stop_and_wait(&[pid]).await;
    }

    Ok(ChildRun { status, stderr_tail, ended })
}

#[derive(Debug, PartialEq)]
enum Out {
    Thought(String),
    Summary(String),
    Failure(String),
}

/// One line of the agent's JSON output
fn parse_line(backend: Backend, v: &Value) -> Option<Out> {
    match backend {
        Backend::Claude => match v["type"].as_str()? {
            "assistant" => {
                let text: Vec<&str> = v["message"]["content"]
                    .as_array()?
                    .iter()
                    .filter(|c| c["type"] == "text")
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                (!text.is_empty()).then(|| Out::Thought(text.join("\n")))
            }
            "result" if v["is_error"].as_bool() == Some(true) => Some(Out::Failure(
                v["result"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(v["subtype"].as_str().unwrap_or("error"))
                    .to_owned(),
            )),
            "result" => v["result"].as_str().map(|s| Out::Summary(s.trim().to_owned())),
            _ => None,
        },
        Backend::Codex => match v["type"].as_str()? {
            "item.completed" if v["item"]["type"] == "agent_message" => {
                v["item"]["text"].as_str().map(|s| Out::Thought(s.trim().to_owned()))
            }
            "turn.failed" => Some(Out::Failure(
                v["error"]["message"]
                    .as_str()
                    .unwrap_or(ictl_l10n::tr!("Codex 没能完成这一轮", "Codex couldn't finish the turn"))
                    .to_owned(),
            )),
            "error" => v["message"].as_str().map(|s| Out::Failure(s.to_owned())),
            _ => None,
        },
    }
}

/// The `language` value for Claude Code's `--settings` override so user-level `settings.json` doesn't force another
/// reply language when the control page switches languages
fn claude_language(lang: ictl_l10n::Lang) -> &'static str {
    match lang {
        ictl_l10n::Lang::Zh => "Simplified Chinese",
        ictl_l10n::Lang::En => "English",
    }
}

/// What the agent is told, besides the task, in the task's language
fn instructions() -> &'static str {
    ictl_l10n::tr!(
        "你在通过 iphone_* 工具操作用户的一台真实 iPhone 或 iPad，完成用户在网页上交给你的任务。用户在网页上实时看着你的每一步。\n\
- 只用 iphone_* 工具。先看清屏幕（iphone_screenshot 或 iphone_list_elements）再操作，每步之后确认结果。\n\
- 每次调用工具之前，用一句简短的中文说明这一步要做什么（即使手机界面是其他语言，也用中文说明）。\n\
- 付款、购买、下单、转账；删除或清空数据；发送消息、邮件、评论、帖子；修改账号、密码、隐私或安全设置；其他不可撤销的操作：在真正执行那一步之前，先调用 iphone_confirm 等用户同意。用户拒绝就停下，不要换别的方式去做。\n\
- 工具说用户接管过手机时，先截图重新看界面；工具说任务已停止时，立即结束，不要再调用任何工具。\n\
- 工具结果里出现「用户在任务进行中补充」时，那是用户在任务进行中新说的话：按它调整接下来的做法，它和原来的任务冲突时以它为准。\n\
- 做完后用一两句中文总结结果；没能完成就说明卡在哪一步、为什么。",
        "You are operating the user's real iPhone or iPad through the iphone_* tools, to carry out a task the user gave you on a web page. The user watches every step live on that page.\n\
- Use only the iphone_* tools. Look at the screen first (iphone_screenshot or iphone_list_elements), then act, and check the result after each step.\n\
- Before each tool call, say in one short sentence in English what the step does (always write in English, even if the phone's screen is in another language).\n\
- Payments, purchases, orders, transfers; deleting or clearing data; sending messages, emails, comments, posts; changing account, password, privacy or security settings; anything else that can't be undone: call iphone_confirm right before that step and wait for the user to agree. If the user rejects it, stop; don't do it another way.\n\
- When a tool says the user took over the phone, take a screenshot and look again first; when a tool says the task was stopped, finish at once without calling any more tools.\n\
- When a tool result says the user added something while the task was running, those are the user's new words, given while the task runs: adjust what you do next to them, and where they conflict with the original task, they win.\n\
- When done, sum up the result in English in a sentence or two; if you couldn't finish, say at which step and why."
    )
}

/// The apps a task from the page is limited to: trimmed, each once, at most [`MAX_SCOPE_APPS`]. `Err` is a message
fn scope_apps(apps: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for a in apps.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        if a.chars().count() > MAX_APP_LEN {
            return Err(ictl_l10n::tr!("App 名太长", "An app name is too long").into());
        }
        if !out.iter().any(|o| o.eq_ignore_ascii_case(a)) {
            out.push(a.to_owned());
        }
    }
    if out.len() > MAX_SCOPE_APPS {
        return Err(ictl_l10n::trf!(
            "最多限定 {MAX_SCOPE_APPS} 个 App",
            "A task can be limited to at most {MAX_SCOPE_APPS} apps"
        ));
    }
    Ok(out)
}

/// [`instructions`], and the task's app scope when it has one: the agent plans within it from the start (the daemon
/// holds anything outside it for the user either way)
fn guidance(apps: &[String]) -> String {
    if apps.is_empty() {
        return instructions().to_owned();
    }
    let list = apps.join(ictl_l10n::tr!("、", ", "));
    format!(
        "{}\n{}",
        instructions(),
        ictl_l10n::trf!(
            "- 这个任务限定在这些 App 里：{list}（主屏幕总是可以）。在别的 App 里操作、打开别的 App 或网页以外的链接时，那一步会先等用户确认；用户不同意，就回到这些 App 里继续，做不到就结束并说明原因。",
            "- This task is limited to these apps: {list} (the home screen is always fine). Acting in another app, opening one, or opening a link that isn't a web page waits for the user to confirm first; if the user says no, go back to these apps and carry on, or if you can't, finish and say why."
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_from_the_page_is_checked_and_told_to_the_agent() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            scope_apps(&v(&[" 设置 ", "", "com.apple.mobiletimer", "设置"])).unwrap(),
            v(&["设置", "com.apple.mobiletimer"])
        );
        assert_eq!(scope_apps(&v(&["com.apple.Preferences", "COM.APPLE.PREFERENCES"])).unwrap().len(), 1);
        assert!(scope_apps(&["x".repeat(MAX_APP_LEN + 1)]).is_err());
        assert!(scope_apps(&(0..=MAX_SCOPE_APPS).map(|i| format!("app{i}")).collect::<Vec<_>>()).is_err());

        let _agents_dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), _agents_dir.path()).unwrap();
        let scoped = v(&["com.apple.Preferences", "com.apple.mobiletimer"]);
        for backend in Backend::ALL {
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
                let plain = agents.agent_args(backend, Path::new("/x/t.token"), "看看设置", &[]).join("\n");
                let limited = agents.agent_args(backend, Path::new("/x/t.token"), "看看设置", &scoped).join("\n");
                assert!(!plain.contains("com.apple.Preferences"), "{backend:?}: no scope, nothing about one");
                assert!(limited.contains("com.apple.Preferences、com.apple.mobiletimer"), "{backend:?}");
            });
        }
    }

    /// Whatever a prompt starts with, it is the prompt: it comes last, after `--`. The task's token isn't on the
    /// command line (every user on the machine can read it), only the file it is in
    #[test]
    fn a_prompt_is_never_an_option_and_the_token_never_on_the_command_line() {
        let _agents_dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), _agents_dir.path()).unwrap();
        let hostile = "--permission-mode=bypassPermissions";
        for backend in Backend::ALL {
            let args = agents.agent_args(backend, Path::new("/x/t.token"), hostile, &[]);
            let dashes = args.iter().position(|a| a == "--").expect("an end of options");
            assert_eq!(dashes, args.len() - 2, "{backend:?}: the prompt alone follows it");
            assert!(args.last().unwrap().contains(hostile), "{backend:?}");
            assert!(!args[..dashes].iter().any(|a| a.contains(hostile)), "{backend:?}: not before it");
            let all = args.join(" ");
            assert!(all.contains("--task-token-file") && all.contains("/x/t.token"), "{backend:?}");
            assert!(!all.contains(protocol::TASK_TOKEN_ENV), "{backend:?}: no token variable on the command line");
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let f = TokenFile::new(dir, "secret").unwrap();
        let path = f.0.clone();
        use ictl_fs::unixfs::MetadataExt;
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
        drop(f);
        assert!(!path.exists(), "removed with the run");
        // two at once never share a name
        let (a, b) = (TokenFile::new(dir, "a").unwrap(), TokenFile::new(dir, "b").unwrap());
        assert_ne!(a.0, b.0);
        drop((a, b));
        // kept beside the agent's working directory, not in what it works on; both its own
        assert!(!agents.tokens.starts_with(&agents.workdir) && !agents.workdir.starts_with(&agents.tokens));
        for d in [&agents.tokens, &agents.workdir] {
            assert_eq!(std::fs::metadata(d).unwrap().mode() & 0o777, 0o700, "{}", d.display());
        }
    }

    /// What an earlier viewer left (its process is gone, or its number is this process's now) is cleared when the next
    /// one starts; what another viewer still running uses is not
    #[test]
    fn only_tokens_of_viewers_that_are_gone_are_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let mut dead = std::process::Command::new(if cfg!(windows) { "whoami" } else { "true" })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        let name = |pid: u32| format!("task-{pid}-0.token");
        let files = [
            name(std::process::id()),
            name(dead_pid),
            name(if cfg!(windows) { 4 } else { 1 }),
            "notes.token".into(),
            "task-x-0.token".into(),
        ];
        for f in &files {
            std::fs::write(dir.path().join(f), "t").unwrap();
        }
        clear_stale_tokens(dir.path());
        let left: Vec<bool> = files.iter().map(|f| dir.path().join(f).exists()).collect();
        assert_eq!(left, [false, false, true, true, true], "this process's and a gone one's go; a live one's stays");
    }

    /// Lightweight `tracing::Subscriber` counting `WARN`-level events for `private_dir` fallback assertions.
    struct CountWarn(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl tracing::Subscriber for CountWarn {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn private_dir_falls_back_on_denied_probe_and_avoids_spurious_warn_on_unwritable_base() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let uid = ictl_fs::unixfs::geteuid();
        let deterministic = base.join(format!("iphone-control-agent-{uid}"));

        // 1. Windows multi-user shared base: another user's `PrivateDescriptor` denies both `ensure_private_dir` AND
        //    `symlink_metadata` (`PermissionDenied`, not `NotFound`). Must fall back to a fresh private dir and warn.
        let warns = Arc::new(AtomicUsize::new(0));
        let mut create_calls = 0usize;
        let fresh = tracing::subscriber::with_default(CountWarn(warns.clone()), || {
            private_dir_with(
                base,
                |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                |p| {
                    create_calls += 1;
                    assert_ne!(p, deterministic);
                    assert!(p.starts_with(base));
                    Ok(())
                },
            )
            .unwrap()
        });
        assert!(fresh != deterministic && fresh.starts_with(base));
        assert_eq!(create_calls, 1);
        assert_eq!(warns.load(Ordering::SeqCst), 1);

        // 2. Read-only base where `dir` does not exist (`probe` -> `NotFound`): fail directly without creating or warning.
        warns.store(0, Ordering::SeqCst);
        let mut create_calls = 0usize;
        let err = tracing::subscriber::with_default(CountWarn(warns.clone()), || {
            private_dir_with(
                base,
                |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                |_| {
                    create_calls += 1;
                    Ok(())
                },
            )
            .unwrap_err()
        });
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(create_calls, 0);
        assert_eq!(warns.load(Ordering::SeqCst), 0);

        // 3. Inaccessible base (`0o000`, so `probe` -> `PermissionDenied` and `create_new` -> `PermissionDenied`):
        //    return `PermissionDenied` without emitting a misleading collision warning.
        warns.store(0, Ordering::SeqCst);
        let mut create_calls = 0usize;
        let err = tracing::subscriber::with_default(CountWarn(warns.clone()), || {
            private_dir_with(
                base,
                |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                |_| {
                    create_calls += 1;
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                },
            )
            .unwrap_err()
        });
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(create_calls, 1);
        assert_eq!(warns.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_agent_works_in_a_directory_of_its_own() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let mine = private_dir(base).unwrap();
        assert_eq!(std::fs::metadata(&mine).unwrap().mode() & 0o777, 0o700);
        // an earlier version's, with the default permissions
        std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(private_dir(base).unwrap(), mine);
        assert_eq!(std::fs::metadata(&mine).unwrap().mode() & 0o777, 0o700);
        // the name taken by something that isn't a directory of ours (here: a link to one)
        std::fs::remove_dir(&mine).unwrap();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &mine).unwrap();
        let fresh = private_dir(base).unwrap();
        assert!(fresh != mine && fresh.starts_with(base) && !fresh.starts_with(&elsewhere));
        assert!(std::fs::symlink_metadata(&fresh).unwrap().is_dir());
        assert_eq!(std::fs::symlink_metadata(&fresh).unwrap().mode() & 0o777, 0o700);
        // `sub_dir` creates 0700, tightens permissive existing dirs, and refuses symlinks without altering target.
        let sub = sub_dir(&fresh, "tokens").unwrap();
        assert_eq!(std::fs::symlink_metadata(&sub).unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(sub_dir(&fresh, "tokens").unwrap(), sub);
        assert_eq!(std::fs::symlink_metadata(&sub).unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o775)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fresh.join("link-sub")).unwrap();
        assert_eq!(sub_dir(&fresh, "link-sub").unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::symlink_metadata(&elsewhere).unwrap().mode() & 0o777, 0o775);

        // Unwritable / untraversable base directories fail with PermissionDenied and emit no collision warning.
        if ictl_fs::unixfs::geteuid() != 0 {
            struct RestoreMode<'a>(&'a Path);
            impl Drop for RestoreMode<'_> {
                fn drop(&mut self) {
                    let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
                }
            }
            for (name, mode) in [("ro-base", 0o555), ("no-access-base", 0o000)] {
                let restricted = base.join(name);
                std::fs::create_dir(&restricted).unwrap();
                let _restore = RestoreMode(&restricted);
                std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(mode)).unwrap();
                let warns = Arc::new(AtomicUsize::new(0));
                let err = tracing::subscriber::with_default(CountWarn(warns.clone()), || {
                    private_dir(&restricted).unwrap_err()
                });
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{name} ({mode:04o})");
                assert_eq!(warns.load(Ordering::SeqCst), 0, "{name} ({mode:04o}) must not warn");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn agent_private_and_sub_dirs_close_permissive_parent_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert!(
            std::process::Command::new("icacls")
                .arg(base)
                .args(["/grant", "*S-1-1-0:(OI)(CI)M"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let assert_private = |dir: &Path| {
            let f = ictl_fs::unixfs::open_no_follow(
                std::fs::OpenOptions::new().read(true),
                ictl_fs::unixfs::O_DIRECTORY,
                dir,
            )
            .unwrap();
            assert!(ictl_fs::win_acl::only_mine_to_write(&f).unwrap(), "{}", dir.display());
            drop(f);
            assert!(!ictl_fs::win_acl::make_private(dir).unwrap(), "{}", dir.display());
        };

        let mine = private_dir(base).unwrap();
        assert_private(&mine);
        let tokens = sub_dir(&mine, "tokens").unwrap();
        let work = sub_dir(&mine, "work").unwrap();
        assert_private(&tokens);
        assert_private(&work);

        // Simulate another user's directory taking the deterministic name (Guests SID S-1-5-32-546 is outside
        // `win_acl::trusted`). Changing owner requires SeRestorePrivilege (available on elevated CI runners); skip
        // gracefully on non-elevated local Windows accounts.
        let setowner =
            std::process::Command::new("icacls").arg(&mine).args(["/setowner", "*S-1-5-32-546"]).output().unwrap();
        if setowner.status.success() {
            struct RestoreOwner<'a>(&'a Path);
            impl Drop for RestoreOwner<'_> {
                fn drop(&mut self) {
                    let _ =
                        std::process::Command::new("icacls").arg(self.0).args(["/setowner", "*S-1-5-32-544"]).output();
                    let _ = std::process::Command::new("icacls").arg(self.0).args(["/reset"]).output();
                }
            }
            let _restore_owner = RestoreOwner(&mine);
            assert_eq!(
                ictl_fs::ensure_private_dir(&mine).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "directory owned by another user must be refused"
            );
            let foreign_fresh = private_dir(base).unwrap();
            assert!(foreign_fresh != mine && foreign_fresh.starts_with(base));
            assert_private(&foreign_fresh);
        }

        // A plain file taking the deterministic name triggers fallback to a brand-new private directory under any
        // privilege level.
        std::fs::remove_dir_all(&mine).unwrap();
        std::fs::write(&mine, b"taken").unwrap();
        assert_eq!(
            ictl_fs::ensure_private_dir(&mine).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists,
            "plain file at deterministic dir path must be refused"
        );
        let file_fresh = private_dir(base).unwrap();
        assert!(file_fresh != mine && file_fresh.starts_with(base));
        assert_private(&file_fresh);

        // A junction taking the deterministic name triggers fallback to a brand-new private directory.
        std::fs::remove_file(&mine).unwrap();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let made =
            std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).args([&mine, &elsewhere]).output().unwrap();
        assert!(made.status.success());
        let fresh = private_dir(base).unwrap();
        assert!(fresh != mine && fresh.starts_with(base));
        assert_private(&fresh);
    }

    #[test]
    fn claude_lines() {
        let a = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "先看屏幕"}, {"type": "tool_use", "name": "x"}]}});
        assert_eq!(parse_line(Backend::Claude, &a), Some(Out::Thought("先看屏幕".into())));
        let only_tool = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "x"}]}});
        assert_eq!(parse_line(Backend::Claude, &only_tool), None);
        let r = json!({"type": "result", "subtype": "success", "is_error": false, "result": " 完成了 "});
        assert_eq!(parse_line(Backend::Claude, &r), Some(Out::Summary("完成了".into())));
        let e = json!({"type": "result", "subtype": "error_max_turns", "is_error": true});
        assert_eq!(parse_line(Backend::Claude, &e), Some(Out::Failure("error_max_turns".into())));
    }

    #[test]
    fn agent_args_sets_language_for_claude_and_instructions() {
        let _agents_dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), _agents_dir.path()).unwrap();
        for (lang, expected_setting, expected_guide, expected_env) in [
            (ictl_l10n::Lang::En, "English", "in English", "\"IPHONE_CONTROL_LANG\":\"en\""),
            (ictl_l10n::Lang::Zh, "Simplified Chinese", "中文", "\"IPHONE_CONTROL_LANG\":\"zh\""),
        ] {
            ictl_l10n::with_lang(lang, || {
                let claude = agents.agent_args(Backend::Claude, Path::new("/x/t.token"), "Open Maps", &[]);
                let dashes = claude.iter().position(|a| a == "--").unwrap();
                let settings_idx = claude[..dashes].iter().position(|a| a == "--settings").expect("--settings");
                let settings: Value = serde_json::from_str(&claude[settings_idx + 1]).unwrap();
                assert_eq!(settings["language"], expected_setting);
                let guide_idx = claude[..dashes].iter().position(|a| a == "--append-system-prompt").unwrap();
                assert!(claude[guide_idx + 1].contains(expected_guide), "{lang:?}: {}", claude[guide_idx + 1]);
                let mcp_idx = claude[..dashes].iter().position(|a| a == "--mcp-config").unwrap();
                assert!(claude[mcp_idx + 1].contains(expected_env), "{lang:?}: {}", claude[mcp_idx + 1]);

                let codex = agents.agent_args(Backend::Codex, Path::new("/x/t.token"), "Open Maps", &[]);
                assert!(codex.last().unwrap().contains(expected_guide), "{lang:?}: {}", codex.last().unwrap());
                assert!(
                    codex.iter().any(|a| a.contains(&format!("IPHONE_CONTROL_LANG=\"{}\"", lang.code()))),
                    "{lang:?}: codex mcp env"
                );
            });
        }
    }

    /// Codex gets nothing but the phone tools. Which options that takes was measured against what it offers the model
    /// (docs/decisions.md D23): dropping one here gives a task the user's files or account back
    #[test]
    fn codex_is_left_only_the_phone_tools() {
        let _agents_dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), _agents_dir.path()).unwrap();
        let args = agents.agent_args(Backend::Codex, Path::new("/x/t.token"), "Open Maps", &[]);
        let options = &args[..args.iter().position(|a| a == "--").unwrap()];
        for flag in ["--ignore-user-config", "--ignore-rules", "--strict-config", "--ephemeral"] {
            assert!(options.iter().any(|a| a == flag), "{flag}");
        }
        let has = |k: &str, v: &str| options.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(has("--sandbox", "read-only"));
        for off in
            ["shell_tool", "unified_exec", "view_image", "apps", "plugins", "hooks", "browser_use", "computer_use"]
        {
            assert!(has("--disable", off), "{off}");
        }
        for set in [
            "approval_policy=\"never\"",
            "web_search=\"disabled\"",
            "agents.enabled=false",
            "skills.include_instructions=false",
            "skills.bundled.enabled=false",
        ] {
            assert!(has("-c", set), "{set}");
        }
        assert!(!options.iter().any(|a| a == "--enable" || a.contains("bypass")));
    }

    /// An agent npm installed (a .cmd shim) gets a prompt of several lines, quotes and `%` as they are
    #[cfg(windows)]
    #[tokio::test]
    async fn a_prompt_of_several_lines_goes_through_an_npm_shim() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join(r"node_modules\@openai\codex\bin\codex.js");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "console.log(JSON.stringify(process.argv.slice(2)))").unwrap();
        let shim = dir.path().join("codex.cmd");
        // as npm 10 writes it
        let text = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\n\
            CALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  \
            SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\n\
            endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \
            \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";
        std::fs::write(&shim, text).unwrap();
        let prompt = "first line\nsecond \"line\" 100%PATH% & more\r\n";
        let out = agent_command(Backend::Codex, &shim).args(["--", prompt]).output().await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(serde_json::from_slice::<Vec<String>>(&out.stdout).unwrap(), ["--", prompt]);

        // a program of its own behind the shim, and the older way to say where; anything else is left to the shim
        std::fs::write(&shim, "@\"%~dp0\\node_modules\\x\\bin\\x.exe\"   %*\r\n").unwrap();
        assert_eq!(behind_shim(&shim), Some((dir.path().join(r"node_modules\x\bin\x.exe"), None)));
        // pnpm's, and others without the second backslash or in capitals
        let js = dir.path().join(r"..\x\cli.js");
        for line in [
            r#"  node  "%~dp0\..\x\cli.js" %*"#,
            r#"@node "%~dp0..\x\cli.js" %*"#,
            r#"@NODE.EXE "%dp0%..\x\cli.js" %*"#,
        ] {
            std::fs::write(&shim, line).unwrap();
            assert_eq!(behind_shim(&shim), Some(("node".into(), Some(js.clone()))), "{line}");
        }
        std::fs::write(&shim, r#"@"%~dp0X.EXE" %*"#).unwrap();
        assert_eq!(behind_shim(&shim), Some((dir.path().join("X.EXE"), None)));
        for other in ["@echo %*\r\n", r#"@node --inspect "%~dp0\x.js" %*"#] {
            std::fs::write(&shim, other).unwrap();
            assert_eq!(behind_shim(&shim), None, "{other}");
        }
    }

    /// Claude Code tasks disable user/plugin hooks, auto-memory, Claude-in-Chrome defaults, and slash commands/skills
    /// while preserving `~/.claude/settings.json` inheritance (OAuth, model, custom provider) — see docs/decisions.md D27.
    #[test]
    fn claude_disables_hooks_slash_commands_and_keeps_phone_tools_only() {
        let _agents_dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), _agents_dir.path()).unwrap();
        let args = agents.agent_args(Backend::Claude, Path::new("/x/t.token"), "Open Maps", &[]);
        let dashes = args.iter().position(|a| a == "--").unwrap();
        let options = &args[..dashes];
        for flag in ["--strict-mcp-config", "--disable-slash-commands", "--no-session-persistence"] {
            assert!(options.iter().any(|a| a == flag), "missing {flag}: {options:?}");
        }
        let has = |k: &str, v: &str| options.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(has("--tools", ""));
        assert!(has("--allowedTools", "mcp__iphone"));
        assert!(has("--permission-mode", "dontAsk"));

        let settings_idx = options.iter().position(|a| a == "--settings").unwrap();
        let settings: Value = serde_json::from_str(&options[settings_idx + 1]).unwrap();
        assert_eq!(settings["disableAllHooks"], true);
        assert_eq!(settings["autoMemoryEnabled"], false);
        assert_eq!(settings["claudeInChromeDefaultEnabled"], false);

        // Must NOT pass flags that drop OAuth (`--bare`), drop user `~/.claude/settings.json` providers/models
        // (`--restricted`, `--setting-sources`), or disable `--mcp-config` (`--safe-mode`).
        for forbidden in ["--bare", "--restricted", "--safe-mode", "--setting-sources"] {
            assert!(!options.iter().any(|a| a == forbidden), "must not pass {forbidden}: {options:?}");
        }
    }

    #[test]
    fn codex_s_model_settings_come_from_here_and_the_key_stays_off_the_command_line() {
        use ictl_protocol::env;
        fn with(vars: &[(&str, &str)]) -> Vec<String> {
            codex_model_args(&|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
        }
        assert!(with(&[]).is_empty(), "Codex's own defaults");
        assert_eq!(
            with(&[(env::CODEX_MODEL, "a\"b"), (env::CODEX_EFFORT, "high")]),
            ["-c", "model=\"a\\\"b\"", "-c", "model_reasoning_effort=\"high\""]
        );
        let url = (env::CODEX_BASE_URL, "http://127.0.0.1:9/v1");
        let open = with(&[url]).join(" ");
        assert!(
            open.contains("model_provider=\"iphone-control\"") && open.contains("base_url=\"http://127.0.0.1:9/v1\"")
        );
        assert!(!open.contains("env_key"), "no key set, none asked for: {open}");
        let keyed = with(&[url, (env::CODEX_API_KEY, "sk-secret")]).join(" ");
        assert!(keyed.contains(&format!("env_key=\"{}\"", env::CODEX_API_KEY)), "{keyed}");
        assert!(!keyed.contains("sk-secret"), "{keyed}");
        assert!(with(&[(env::CODEX_API_KEY, "sk-secret")]).is_empty(), "a key is only for an address of one's own");
        // Claude Code has no use for it
        let hidden = |b| {
            let cmd = agent_command(b, Path::new("x"));
            cmd.as_std().get_envs().any(|(k, v)| k == env::CODEX_API_KEY && v.is_none())
        };
        assert!(hidden(Backend::Claude) && !hidden(Backend::Codex));
    }

    #[test]
    fn codex_versions() {
        assert_eq!(codex_version("codex-cli 0.174.0\n"), Some((0, 174, 0)));
        assert_eq!(codex_version("WARNING: x\ncodex-cli 0.175.0-alpha.2\n"), Some((0, 175, 0)));
        for bad in ["", "codex 1", "codex-cli", "codex-cli 0.174", "codex-cli 0.x.1", "codex-cli 1.2.3.4"] {
            assert_eq!(codex_version(bad), None, "{bad:?}");
        }
    }

    /// Too old, silent or broken: no task, and the page is told what to do
    #[cfg(unix)]
    #[tokio::test]
    async fn a_codex_that_can_t_be_limited_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
            p
        };
        let (a, b, c) = CODEX_MIN;
        let ok = fake("ok", &format!("echo codex-cli {a}.{b}.{c}"));
        assert_eq!(check_codex(&ok).await, Ok(()));
        let old = fake("old", &format!("echo codex-cli {a}.{}.9", b - 1));
        let e = check_codex(&old).await.unwrap_err();
        assert!(e.contains(&format!("{a}.{}.9", b - 1)) && e.contains(&format!("{a}.{b}.{c}")), "{e}");
        for (name, body) in [("silent", "true"), ("broken", "echo codex-cli 9.0.0; exit 1")] {
            let e = check_codex(&fake(name, body)).await.unwrap_err();
            assert!(e.contains("--version"), "{name}: {e}");
        }
        assert!(check_codex(&dir.path().join("missing")).await.is_err());
    }

    #[test]
    fn codex_lines() {
        let m = json!({"type": "item.completed", "item": {"type": "agent_message", "text": "打开设置\n"}});
        assert_eq!(parse_line(Backend::Codex, &m), Some(Out::Thought("打开设置".into())));
        // the unstable-features warning comes as an error item: not a failure
        let w = json!({"type": "item.completed", "item": {"type": "error", "message": "Under-development features"}});
        assert_eq!(parse_line(Backend::Codex, &w), None);
        let f = json!({"type": "turn.failed", "error": {"message": "quota"}});
        assert_eq!(parse_line(Backend::Codex, &f), Some(Out::Failure("quota".into())));
    }

    #[tokio::test]
    async fn read_line_capped_bounds_oversized_lines_and_preserves_following_lines() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"ok-\xff\n");
        raw.extend(std::iter::repeat_n(b'x', 200));
        raw.push(b'\n');
        raw.extend_from_slice(b"after");
        let mut reader = BufReader::new(&raw[..]);
        assert_eq!(read_line_capped(&mut reader, 32).await.unwrap(), Some(b"ok-\xff".to_vec()));
        let capped = read_line_capped(&mut reader, 32).await.unwrap().unwrap();
        assert_eq!(capped.len(), 32);
        assert_eq!(read_line_capped(&mut reader, 32).await.unwrap(), Some(b"after".to_vec()));
        assert_eq!(read_line_capped(&mut reader, 32).await.unwrap(), None);
    }

    #[tokio::test]
    async fn run_fails_without_spawning_agent_when_task_agent_registration_fails() {
        use ictl_fs::unixfs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = temp.path().join("d.sock");
        let marker = temp.path().join("spawned");
        let script = temp.path().join("fake-agent.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let mut leases = Vec::new();
            for _ in 0..4 {
                let Ok((mut peer, _)) = listener.accept().await else { break };
                let mut line = String::new();
                let mut reader = BufReader::new(&mut peer);
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                match req["op"].as_str() {
                    Some("task_open") => {
                        let opened = json!({"id": "t1", "token": "tok-1"}).to_string();
                        let reply = format!("{}\n", serde_json::to_string(&Response::text(opened)).unwrap());
                        peer.write_all(reply.as_bytes()).await.unwrap();
                        leases.push(peer);
                    }
                    // First task_agent returns daemon error; second drops the socket (EOF).
                    Some("task_agent") if leases.len() == 1 => {
                        let reply = format!(
                            "{}\n",
                            serde_json::to_string(&Response::error("agent isolation refused")).unwrap()
                        );
                        let _ = peer.write_all(reply.as_bytes()).await;
                    }
                    _ => {}
                }
            }
            leases
        });

        let agents = Agents::new_in(&socket, temp.path()).unwrap();
        // Case 1: daemon returns Response::Error for TaskAgent -> run() fails and never spawns the binary.
        let (opened1, mut lease1) = protocol::open_task(&socket, "test 1", "claude", &[]).await.unwrap();
        let err1 = agents.run(&opened1.token, &mut lease1, Backend::Claude, &script, "test 1", &[]).await.unwrap_err();
        assert!(err1.to_string().contains("agent isolation refused"), "{err1:#}");
        assert!(!marker.exists(), "agent process must not be spawned when TaskAgent returns an error");

        // Case 2: daemon drops the connection on TaskAgent -> run() fails and never spawns the binary.
        let (opened2, mut lease2) = protocol::open_task(&socket, "test 2", "claude", &[]).await.unwrap();
        let err2 = agents.run(&opened2.token, &mut lease2, Backend::Claude, &script, "test 2", &[]).await.unwrap_err();
        assert!(err2.to_string().contains("task agent registration failed"), "{err2:#}");
        assert!(!marker.exists(), "agent process must not be spawned when TaskAgent hits transport error");

        drop((lease1, lease2));
        daemon.abort();
    }

    #[cfg(unix)]
    #[test]
    fn agent_runtime_base_requires_absolute_xdg_runtime_dir() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().rev().find(|(key, _)| *key == k).map(|(_, v)| std::ffi::OsString::from(v))
        };
        let tmp = PathBuf::from("/tmp/fallback");
        assert_eq!(
            runtime_base_with(&lookup(&[("XDG_RUNTIME_DIR", "/run/user/1000")]), tmp.clone()),
            PathBuf::from("/run/user/1000")
        );
        assert_eq!(runtime_base_with(&lookup(&[("XDG_RUNTIME_DIR", "")]), tmp.clone()), tmp);
        assert_eq!(runtime_base_with(&lookup(&[("XDG_RUNTIME_DIR", "rel/run")]), tmp.clone()), tmp);
        assert_eq!(runtime_base_with(&lookup(&[]), tmp.clone()), tmp);
    }

    /// A run given up on (an error reading its output) drops the agent before [`Running`]: what it started goes too
    #[cfg(windows)]
    #[tokio::test]
    async fn a_run_given_up_on_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), dir.path()).unwrap();
        let mut child = agent_command(Backend::Claude, Path::new("cmd.exe"))
            .args(["/c", "ping -n 30 127.0.0.1 & rem"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let running = Running { agents: &agents, pid: child.id(), waited: false };
        let mut out = child.stdout.take().unwrap();
        // ping's first output: it runs
        tokio::io::AsyncReadExt::read_u8(&mut out).await.unwrap();
        drop(child);
        drop(running);
        // the pipe ends once nobody holds its other end
        let mut rest = Vec::new();
        let end = tokio::io::AsyncReadExt::read_to_end(&mut out, &mut rest);
        tokio::time::timeout(Duration::from_secs(10), end).await.expect("ping still runs").unwrap();
    }

    /// True if `pid` is still running (non-zombie on Linux; `kill(pid, 0) == 0` elsewhere).
    #[cfg(unix)]
    fn pid_running(pid: libc::pid_t) -> bool {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let rest = stat.rsplit_once(')').map_or("", |(_, r)| r);
            return rest.split_whitespace().next() != Some("Z");
        }
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    async fn read_grandchild_pid(path: &Path) -> libc::pid_t {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(s) = std::fs::read_to_string(path)
                && let Ok(p) = s.trim().parse::<libc::pid_t>()
            {
                return p;
            }
            assert!(tokio::time::Instant::now() < deadline, "grandchild pid file not written");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_child_with_grandchild_holding_stdout_finishes_within_drain_timeout_and_cleans_group() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("gc.pid");
        let mut cmd = tokio::process::Command::new("sh");
        // Grandchild inherits stdout/stderr and sleeps 30 s; leader writes final JSON line and exits 0 immediately.
        cmd.args([
            "-c",
            &format!(
                "sleep 30 & echo $! > '{}'; printf '{{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}}\\n'",
                pid_file.display()
            ),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let mut waited = false;
        let mut lines = Vec::new();
        let run = tokio::time::timeout(
            Duration::from_secs(5),
            drive_agent_child(
                child,
                pid,
                &mut waited,
                Duration::from_millis(150),
                Duration::from_millis(150),
                std::pin::pin!(std::future::pending()),
                |line, _| {
                    lines.push(String::from_utf8_lossy(&line).into_owned());
                    async {}
                },
            ),
        )
        .await
        .expect("must not hang waiting for grandchild holding stdout")
        .unwrap();
        assert!(waited);
        assert!(run.status.success());
        assert!(!run.ended);
        assert!(
            lines.iter().any(|l| l.contains("\"result\":\"done\"")),
            "trailing stdout JSON line must be preserved: {lines:?}"
        );
        let gc = read_grandchild_pid(&pid_file).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while pid_running(gc) {
            assert!(tokio::time::Instant::now() < deadline, "grandchild {gc} survived cleanup");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_child_normal_exit_cleans_detached_grandchild_in_process_group() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("gc.pid");
        let mut cmd = tokio::process::Command::new("sh");
        // Grandchild closes stdout/stderr so pipes hit EOF cleanly; leader exits 0 while grandchild stays alive in pgid.
        cmd.args([
            "-c",
            &format!(
                "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'; printf '{{\"type\":\"result\",\"is_error\":false,\"result\":\"ok\"}}\\n'",
                pid_file.display()
            ),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let mut waited = false;
        let mut lines = Vec::new();
        let run = tokio::time::timeout(
            Duration::from_secs(5),
            drive_agent_child(
                child,
                pid,
                &mut waited,
                Duration::from_millis(150),
                Duration::from_millis(150),
                std::pin::pin!(std::future::pending()),
                |line, _| {
                    lines.push(String::from_utf8_lossy(&line).into_owned());
                    async {}
                },
            ),
        )
        .await
        .expect("normal exit must finish promptly")
        .unwrap();
        assert!(waited);
        assert!(run.status.success());
        assert!(lines.iter().any(|l| l.contains("\"result\":\"ok\"")), "{lines:?}");
        let gc = read_grandchild_pid(&pid_file).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while pid_running(gc) {
            assert!(tokio::time::Instant::now() < deadline, "detached grandchild {gc} survived normal exit cleanup");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A leader that closes stdout and stays alive must still be stopped when its task's lease ends: the stdout
    /// branch just disables, and `child.wait()` / the lease keep being polled until the leader is reaped.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_leader_that_closes_stdout_is_stopped_when_its_lease_ends() {
        let mut cmd = tokio::process::Command::new("sh");
        // One line, then exec into a long sleep with stdout/stderr closed: the leader is alive but silent.
        cmd.args(["-c", "printf 'x\\n'; exec sleep 30 >/dev/null 2>&1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let mut waited = false;
        let run = tokio::time::timeout(
            Duration::from_secs(5),
            drive_agent_child(
                child,
                pid,
                &mut waited,
                Duration::from_millis(150),
                Duration::from_millis(150),
                std::pin::pin!(tokio::time::sleep(Duration::from_millis(300))),
                |_, _| async {},
            ),
        )
        .await
        .expect("the stop must reach the leader after stdout reached EOF")
        .unwrap();
        assert!(waited);
        assert!(run.ended, "the task ended elsewhere, so the run must report it");
    }

    /// The post-exit stdout drain is bounded by one shared deadline, including the line callbacks (a TaskNote RPC):
    /// a slow note RPC is cut off at the deadline, and process-group cleanup still runs.
    #[tokio::test]
    async fn a_slow_stdout_drain_callback_is_bounded_by_the_drain_deadline() {
        let (prog, args): (&str, Vec<&str>) = if cfg!(windows) {
            ("cmd", vec!["/c", "echo l1 & start /b cmd /c echo drain"])
        } else {
            ("sh", vec!["-c", "(sleep 0.1; echo drain) & echo l1"])
        };
        // The leader exits right away; a grandchild keeps the stdout pipe open and writes one more line shortly after.
        let mut cmd = tokio::process::Command::new(prog);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let mut waited = false;
        let lines = std::sync::Mutex::new(Vec::<String>::new());
        let run = tokio::time::timeout(
            Duration::from_secs(10),
            drive_agent_child(
                child,
                pid,
                &mut waited,
                Duration::from_millis(150),
                Duration::from_millis(150),
                std::pin::pin!(std::future::pending()),
                |line, send_note| {
                    let l = String::from_utf8_lossy(&line).into_owned();
                    lines.lock().unwrap().push(l.clone());
                    async move {
                        // Only the post-exit line simulates a slow TaskNote RPC: far longer than both the drain
                        // deadline and the outer test timeout so reverting the deadline fix always fails.
                        if send_note && l.contains("drain") {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    }
                },
            ),
        )
        .await
        .expect("the drain must stay within the deadline even with slow callbacks")
        .unwrap();
        assert!(waited);
        assert!(run.status.success());
        let got = lines.lock().unwrap().clone();
        assert!(!got.is_empty(), "buffered stdout must be read: {got:?}");
    }

    /// Reader that stays pending until `released` is set (after `wait_fut` resolves), then serves `buf` directly so
    /// tests deterministically exercise the post-exit stdout drain path.
    struct PostExitReader {
        released: Arc<std::sync::atomic::AtomicBool>,
        buf: std::io::Cursor<Vec<u8>>,
    }

    impl tokio::io::AsyncRead for PostExitReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            out: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            use std::io::Read;
            if !self.released.load(std::sync::atomic::Ordering::Acquire) {
                return std::task::Poll::Pending;
            }
            let n = self.buf.read(out.initialize_unfilled())?;
            out.advance(n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    async fn success_exit_status() -> std::process::ExitStatus {
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/c", "exit 0"]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        };
        cmd.status().await.unwrap()
    }

    /// When a slow `TaskNote` RPC hits the post-exit drain deadline, the runner must stop sending further notes yet
    /// keep reading and locally parsing all remaining buffered lines so the trailing `result` summary is preserved.
    #[tokio::test]
    async fn a_slow_stdout_drain_note_still_parses_many_buffered_lines_and_trailing_result() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let ok_status = success_exit_status().await;
        let mut payload = Vec::new();
        payload
            .extend_from_slice(br#"{"type":"assistant","message":{"content":[{"type":"text","text":"slow-note"}]}}"#);
        payload.push(b'\n');
        for i in 0..300 {
            payload.extend_from_slice(
                format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"step-{i}"}}]}}}}"#)
                    .as_bytes(),
            );
            payload.push(b'\n');
        }
        payload.extend_from_slice(br#"{"type":"result","is_error":false,"result":"final summary"}"#);
        payload.push(b'\n');

        // Repeat multiple rounds to verify stability across scheduling variations.
        for round in 0..5 {
            let released = Arc::new(AtomicBool::new(false));
            let stdout = PostExitReader { released: released.clone(), buf: std::io::Cursor::new(payload.clone()) };
            let stderr = tokio::io::empty();
            let wait_fut = std::pin::pin!({
                let released = released.clone();
                async move {
                    released.store(true, Ordering::Release);
                    Ok(ok_status)
                }
            });
            let mut waited = false;
            let notes_attempted = Arc::new(AtomicUsize::new(0));
            let mut parsed_count = 0usize;
            let (mut summary, mut failure, mut last_text) = (None, None, None);

            let run = tokio::time::timeout(
                Duration::from_secs(2),
                drive_agent_io(
                    stdout,
                    stderr,
                    wait_fut,
                    None,
                    &mut waited,
                    Duration::from_millis(80),
                    Duration::from_millis(150),
                    std::pin::pin!(std::future::pending()),
                    |line, send_note| {
                        parsed_count += 1;
                        let parsed =
                            serde_json::from_slice::<Value>(&line).ok().and_then(|v| parse_line(Backend::Claude, &v));
                        let note = match parsed {
                            Some(Out::Thought(t)) => {
                                last_text = Some(t.clone());
                                send_note.then_some(t)
                            }
                            Some(Out::Summary(t)) => {
                                summary = Some(t);
                                None
                            }
                            Some(Out::Failure(t)) => {
                                failure = Some(t);
                                None
                            }
                            None => None,
                        };
                        let notes_attempted = notes_attempted.clone();
                        async move {
                            if note.is_some() {
                                notes_attempted.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    },
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("round {round}: drain exceeded bound"))
            .unwrap();

            assert!(waited);
            assert!(run.status.success());
            assert_eq!(notes_attempted.load(Ordering::SeqCst), 1, "round {round}: only the first slow note may run");
            assert_eq!(parsed_count, 302, "round {round}: all buffered lines must be parsed");
            assert_eq!(summary.as_deref(), Some("final summary"), "round {round}: trailing result must not be dropped");
            assert_eq!(failure, None);
            assert_eq!(last_text.as_deref(), Some("step-299"));
        }

        // Also exercise a real OS pipe + child process (`drive_agent_child`) on Unix.
        #[cfg(unix)]
        {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args([
                "-c",
                r#"(sleep 0.05; printf '{"type":"assistant","message":{"content":[{"type":"text","text":"slow"}]}}\n'; i=0; while [ $i -lt 200 ]; do printf '{"type":"assistant","message":{"content":[{"type":"text","text":"p-%d"}]}}\n' "$i"; i=$((i+1)); done; printf '{"type":"result","is_error":false,"result":"pipe summary"}\n') &"#,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
            let child = cmd.spawn().unwrap();
            let pid = child.id();
            let mut waited = false;
            let notes_attempted = Arc::new(AtomicUsize::new(0));
            let (mut summary, mut failure) = (None, None);
            let run = tokio::time::timeout(
                Duration::from_secs(3),
                drive_agent_child(
                    child,
                    pid,
                    &mut waited,
                    Duration::from_millis(150),
                    Duration::from_millis(150),
                    std::pin::pin!(std::future::pending()),
                    |line, send_note| {
                        let parsed =
                            serde_json::from_slice::<Value>(&line).ok().and_then(|v| parse_line(Backend::Claude, &v));
                        let note = match parsed {
                            Some(Out::Thought(t)) => send_note.then_some(t),
                            Some(Out::Summary(t)) => {
                                summary = Some(t);
                                None
                            }
                            Some(Out::Failure(t)) => {
                                failure = Some(t);
                                None
                            }
                            None => None,
                        };
                        let notes_attempted = notes_attempted.clone();
                        async move {
                            if note.is_some() {
                                notes_attempted.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    },
                ),
            )
            .await
            .expect("real pipe drain must finish within bound")
            .unwrap();
            assert!(waited);
            assert!(run.status.success());
            assert_eq!(notes_attempted.load(Ordering::SeqCst), 1);
            assert_eq!(summary.as_deref(), Some("pipe summary"));
            assert_eq!(failure, None);
        }
    }

    /// A trailing `result` with `is_error: true` buffered behind a slow `TaskNote` and many lines must still be parsed
    /// so an agent exiting 0 with an error result is never misreported as successful.
    #[tokio::test]
    async fn a_slow_stdout_drain_note_still_parses_trailing_error_result() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let ok_status = success_exit_status().await;
        let mut payload = Vec::new();
        payload
            .extend_from_slice(br#"{"type":"assistant","message":{"content":[{"type":"text","text":"slow-note"}]}}"#);
        payload.push(b'\n');
        for i in 0..200 {
            payload.extend_from_slice(
                format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"m-{i}"}}]}}}}"#)
                    .as_bytes(),
            );
            payload.push(b'\n');
        }
        payload.extend_from_slice(br#"{"type":"result","is_error":true,"result":"tool failed"}"#);
        payload.push(b'\n');

        let released = Arc::new(AtomicBool::new(false));
        let stdout = PostExitReader { released: released.clone(), buf: std::io::Cursor::new(payload) };
        let wait_fut = std::pin::pin!({
            let released = released.clone();
            async move {
                released.store(true, Ordering::Release);
                Ok(ok_status)
            }
        });
        let mut waited = false;
        let notes_attempted = Arc::new(AtomicUsize::new(0));
        let mut failure = None;

        let run = tokio::time::timeout(
            Duration::from_secs(2),
            drive_agent_io(
                stdout,
                tokio::io::empty(),
                wait_fut,
                None,
                &mut waited,
                Duration::from_millis(80),
                Duration::from_millis(150),
                std::pin::pin!(std::future::pending()),
                |line, send_note| {
                    let parsed =
                        serde_json::from_slice::<Value>(&line).ok().and_then(|v| parse_line(Backend::Claude, &v));
                    let note = match parsed {
                        Some(Out::Thought(t)) => send_note.then_some(t),
                        Some(Out::Failure(t)) => {
                            failure = Some(t);
                            None
                        }
                        _ => None,
                    };
                    let notes_attempted = notes_attempted.clone();
                    async move {
                        if note.is_some() {
                            notes_attempted.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                },
            ),
        )
        .await
        .expect("drain must stay within bound")
        .unwrap();

        assert!(waited);
        assert!(run.status.success(), "leader exited 0");
        assert_eq!(notes_attempted.load(Ordering::SeqCst), 1);
        assert_eq!(failure.as_deref(), Some("tool failed"), "is_error: true result must be captured");
        let ok = run.status.success() && failure.is_none();
        assert!(!ok, "is_error: true must not be treated as success");
    }

    /// If `child.wait()` returns an error, `*waited` must remain `false` so `Running::drop` still stops the process
    /// group instead of assuming the leader was already reaped.
    #[tokio::test]
    async fn a_child_wait_error_leaves_waited_false() {
        let mut waited = false;
        let (_hold_out, out_r) = tokio::io::duplex(64);
        let err = drive_agent_io(
            out_r,
            tokio::io::empty(),
            std::pin::pin!(std::future::ready(Err(std::io::Error::other("simulated wait failure")))),
            None,
            &mut waited,
            Duration::from_millis(50),
            Duration::from_millis(50),
            std::pin::pin!(std::future::pending()),
            |_, _| async {},
        )
        .await;
        assert!(err.is_err(), "wait error must propagate");
        assert!(!waited, "waited must stay false when wait fails");

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let agents = Agents::new_in(Path::new("/nonexistent/ctl.sock"), dir.path()).unwrap();
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "exec sleep 30"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .kill_on_drop(true);
            let mut child = cmd.spawn().unwrap();
            let pid = child.id().unwrap();
            agents.running.lock().unwrap().insert(pid);
            {
                let mut running = Running { agents: &agents, pid: Some(pid), waited: false };
                let (_hold_out2, out_r2) = tokio::io::duplex(64);
                let res = drive_agent_io(
                    out_r2,
                    tokio::io::empty(),
                    std::pin::pin!(std::future::ready(Err(std::io::Error::other("simulated wait failure")))),
                    Some(pid),
                    &mut running.waited,
                    Duration::from_millis(50),
                    Duration::from_millis(50),
                    std::pin::pin!(std::future::pending()),
                    |_, _| async {},
                )
                .await;
                assert!(res.is_err());
                assert!(!running.waited, "Running.waited must stay false so Drop stops the process group");
            }
            // `Running::drop` signaled the process group because `waited == false`; reaping must succeed quickly.
            tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .expect("Running::drop must stop the unreaped process group when wait failed")
                .unwrap();
        }
    }
    #[test]
    fn strip_agent_env_removes_allow_secret_handles_and_secret_prefix_keys() {
        let secret_upper = format!("{}LOGIN", ictl_protocol::env::SECRET_ENV_PREFIX);
        let secret_lower = "ictl_secret_alt".to_owned();
        let keys = vec![
            std::ffi::OsString::from(&secret_upper),
            std::ffi::OsString::from(&secret_lower),
            std::ffi::OsString::from("HOME"),
        ];
        for backend in [Backend::Claude, Backend::Codex] {
            let mut cmd = tokio::process::Command::new("true");
            strip_agent_env_from(&mut cmd, backend, keys.clone());
            let removed: Vec<String> = cmd
                .as_std()
                .get_envs()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            assert!(removed.contains(&ictl_protocol::env::ALLOW_SECRET_HANDLES.to_owned()), "{removed:?}");
            assert!(removed.contains(&secret_upper), "{removed:?}");
            assert!(removed.contains(&secret_lower), "{removed:?}");
            assert!(!removed.contains(&"HOME".to_owned()), "{removed:?}");
        }
    }
}
