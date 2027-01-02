//! `iphone-control task`: AI tasks from the command line, for agent platforms other than the control page
//! (docs/task-control.md).
//!
//! `task run -- <command>` is the whole integration for most platforms: it opens a task on the controlled phone,
//! holds its lease, and runs the command with the task's token in `IPHONE_CONTROL_TASK_TOKEN`, so an
//! `iphone-control mcp` started anywhere below it takes part in the task (the page shows its steps, pausing and
//! taking over hold it, confirmations wait for the user). When the command exits the task ends with its exit
//! status; when the task ends elsewhere (stopped on the page, the phone changed), the command is stopped. Ctrl-C
//! stops the task. The other subcommands follow and steer tasks, whoever started them.
//!
//! With `--url <viewer>` (or `IPHONE_CONTROL_URL`) every subcommand works on a phone on another machine, through
//! its viewer ([`remote`]).

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use ictl_protocol::{self as protocol, Request, Response};
use ictl_tasks::replay::{MAX_REPLAY_EVENTS, TaskReplayReport, is_valid_task_id};
use serde_json::json;

use crate::remote;

const REPLAY_STREAM_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Args)]
pub struct TaskRunArgs {
    #[arg(long, help = ictl_l10n::tr!("任务标题，显示在控制台上；默认是命令本身", "The task's title, shown on the control page; the command itself by default"))]
    pub title: Option<String>,
    #[arg(long, default_value = "external", help = ictl_l10n::tr!("谁在执行，显示在控制台上", "Who runs it, shown on the control page"))]
    pub owner: String,
    #[arg(long = "app", value_name = "APP", help = ictl_l10n::tr!("任务只在这些 App 里操作（App 名或 Bundle ID，可以写多次）；到了别的 App 每一步都先等你确认。不写就不限制", "Limit the task to these apps (name or bundle ID, repeatable); in any other app each step waits for you first. No limit if not given"))]
    pub apps: Vec<String>,
    #[arg(long, value_enum, env = ictl_protocol::env::MODE, default_value_t = crate::CliControlMode::Drive, help = ictl_l10n::tr!("渐进式安全控制模式：drive（默认自主控制）/ dry_run（预演标注不触屏）/ guide（引导标注禁止写操作）/ read_only（只读观察）", "Progressive safety control mode: drive (default), dry_run, guide, or read_only"))]
    pub mode: crate::CliControlMode,
    #[arg(long, help = ictl_l10n::tr!("任务期间自动录制屏幕为 fMP4（仅支持本机守护进程、iOS 27+ 原生流，默认保存至 <data_dir>/tasks/<id>.mp4）", "Record the screen to fMP4 during the task (local daemon + iOS 27+ native stream only; defaults to <data_dir>/tasks/<id>.mp4)"))]
    pub record: bool,
    #[arg(long = "record-out", value_name = "FILE", help = ictl_l10n::tr!("指定任务录屏输出路径（隐含 --record，仅支持本机守护进程）", "Output path for task screen recording (implies --record; local daemon only)"))]
    pub record_out: Option<PathBuf>,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

#[derive(Args)]
pub struct TaskReplayArgs {
    #[arg(help = ictl_l10n::tr!("任务 ID（也可直接传存在的本地 .jsonl 日志文件路径）", "Task ID (or path to an existing local .jsonl task log file)"))]
    pub id: String,
    #[arg(long, help = ictl_l10n::tr!("输出结构化 JSON", "Output structured JSON"))]
    pub json: bool,
}

#[derive(Args)]
pub struct TaskExportArgs {
    #[arg(help = ictl_l10n::tr!("任务 ID（也可直接传存在的本地 .jsonl 日志文件路径）", "Task ID (or path to an existing local .jsonl task log file)"))]
    pub id: String,
    #[arg(
        short,
        long,
        value_name = "FILE",
        help = ictl_l10n::tr!("输出 HTML 文件路径（默认 ./task-<id>-report.html）", "Output HTML file path (default: ./task-<id>-report.html)")
    )]
    pub output: Option<PathBuf>,
    #[arg(
        long,
        help = ictl_l10n::tr!("跳过二次脱敏，保留原始 UDID、地址与文本（分享前请谨慎）", "Skip secondary redaction and keep raw UDIDs, addresses, and text (review carefully before sharing)")
    )]
    pub raw: bool,
}

#[derive(Args)]
pub struct TaskListArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct TaskIdArgs {
    pub id: String,
}

#[derive(Args)]
pub struct TaskConfirmArgs {
    pub id: String,
    #[arg(long)]
    pub step: Option<u64>,
}

#[derive(Args)]
pub struct TaskSayArgs {
    pub id: String,
    #[arg(required = true, num_args = 1..)]
    pub text: Vec<String>,
}

#[derive(Args)]
pub struct TaskFinishArgs {
    #[arg(long)]
    pub failed: bool,
    pub summary: Vec<String>,
}

#[derive(Args)]
pub struct TaskModeArgs {
    #[arg(value_enum, help = ictl_l10n::tr!("目标控制模式：drive / dry_run / guide / read_only", "Target control mode: drive / dry_run / guide / read_only"))]
    pub mode: crate::CliControlMode,
    #[arg(help = ictl_l10n::tr!("任务 ID（省略时自动作用于当前活跃任务）", "Task ID (defaults to the active task when omitted)"))]
    pub id: Option<String>,
}

#[derive(Subcommand)]
pub enum TaskAction {
    #[command(about = ictl_l10n::tr!("开一个任务并在其中运行命令：命令里启动的 iphone-control mcp 自动接入这个任务（控制台能看到每一步、暂停、接管、确认）。命令结束任务就结束；任务在别处被停止时命令也被停止", "Open a task and run a command in it: an iphone-control mcp started by the command takes part in the task (the control page shows every step and can pause, take over and confirm). The task ends when the command does; when the task is stopped elsewhere, so is the command"))]
    Run(TaskRunArgs),
    #[command(about = ictl_l10n::tr!("最近的任务（--json 给程序读）", "Recent tasks (--json for programs)"))]
    List(TaskListArgs),
    #[command(about = ictl_l10n::tr!("跟着一个任务的事件，每行一个 JSON，任务结束时退出", "Follow a task's events, one JSON per line, until it ends"))]
    Events(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("回放已完成任务的执行轨迹与各步骤 6 阶段耗时统计（支持离线读取本地 JSONL 或经 --url 拉取远端已完成任务）", "Replay a finished task's trajectory and 6-stage step latency statistics (supports local offline JSONL or remote --url)"))]
    Replay(TaskReplayArgs),
    #[command(about = ictl_l10n::tr!("导出已完成任务的单文件离线 HTML 审计报告（默认二次脱敏 UDID/IP/邮箱/路径/令牌/验证码）", "Export a self-contained offline HTML audit report for a finished task (secondary redaction enabled by default)"))]
    Export(TaskExportArgs),
    #[command(about = ictl_l10n::tr!("暂停：任务停在下一步之前", "Pause: the task holds before its next step"))]
    Pause(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("继续暂停的任务", "Resume a paused task"))]
    Resume(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("接管：任务停在下一步之前，你可以自己操作手机", "Take over: the task holds before its next step and you may act on the phone"))]
    Takeover(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("交还控制：任务先重新看界面再继续", "Hand back: the task looks at the screen again, then goes on"))]
    Handback(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("停止任务（task run 的命令也会被停止）", "Stop the task (and the command of a task run)"))]
    Stop(TaskIdArgs),
    #[command(about = ictl_l10n::tr!("同意任务正在等确认的那一步", "Approve the step the task is waiting on"))]
    Approve(TaskConfirmArgs),
    #[command(about = ictl_l10n::tr!("拒绝任务正在等确认的那一步", "Reject the step the task is waiting on"))]
    Reject(TaskConfirmArgs),
    #[command(about = ictl_l10n::tr!("给正在执行的任务补充一句话（换个账号、跳过某一页之类）：AI 下一次调用工具时看到；要做的那一步会先停下、不执行", "Tell a running task something (another account, skip a page and the like): the AI sees it at its next tool call, and an action it was about to do waits, not done"))]
    Say(TaskSayArgs),
    #[command(about = ictl_l10n::tr!("动态切换正在运行任务的控制模式（仅限人工操作，AI 进程无法提权）；省略任务 ID 时自动选中当前活跃任务", "Switch the control mode of an active task (human-only; agents cannot self-escalate); omits task ID to target the active task"))]
    Mode(TaskModeArgs),
    #[command(about = ictl_l10n::tr!("在任务里（IPHONE_CONTROL_TASK_TOKEN）给出结果并结束任务；task run 的命令可以用它写总结", "From inside a task (IPHONE_CONTROL_TASK_TOKEN): end it with a result; a command under task run can use it for its summary"))]
    Finish(TaskFinishArgs),
}

/// Commands that print and end (see `restore_sigpipe` in main)
pub fn prints_and_exits(a: &TaskAction) -> bool {
    matches!(a, TaskAction::List(_) | TaskAction::Events(_))
}

fn resolve_active_task_id(tasks: &[protocol::TaskInfo], id: Option<String>) -> anyhow::Result<String> {
    if let Some(id) = id {
        return Ok(id);
    }
    tasks.iter().find(|t| t.active()).map(|t| t.id.clone()).ok_or_else(|| {
        anyhow::anyhow!(ictl_l10n::tr!(
            "当前没有正在进行的任务；请指定任务 ID 或先启动一个任务",
            "No active task is running; specify a task ID or start a task first"
        ))
    })
}

/// `url`, `ca`: the viewer of another machine (`--url`, `IPHONE_CONTROL_URL`) instead of the daemon here
pub async fn run(
    socket: &Path,
    data_dir: &Path,
    url: Option<String>,
    ca: Option<std::path::PathBuf>,
    action: TaskAction,
) -> anyhow::Result<()> {
    if let Some(url) = url {
        return run_remote(&url, ca.as_deref(), action).await;
    }
    let control = |id: String, action: &str, step: Option<u64>, approve: bool| Request::TaskControl {
        id,
        action: action.into(),
        step,
        approve,
        by: Some("cli".into()),
        for_pid: None,
        text: None,
    };
    let req = match action {
        TaskAction::Run(TaskRunArgs { title, owner, apps, mode, record, record_out, command }) => {
            let rec = if record || record_out.is_some() {
                if let Some(ref dest) = record_out {
                    let _ = crate::diagnose::validate_output_path(dest)?;
                }
                Some(TaskRecordCfg { data_dir, custom_out: record_out })
            } else {
                None
            };
            return run_command(&Backend::Local(socket), title, &owner, &apps, mode.into(), rec, &command).await;
        }
        TaskAction::List(TaskListArgs { json }) => return list(socket, json).await,
        TaskAction::Events(TaskIdArgs { id }) => {
            let mut s = protocol::task_events(socket, &id).await.map_err(anyhow::Error::msg)?;
            let mut finished = false;
            // a stream that breaks is an error, not the end: exiting 0 here would look like the whole task
            while let Some(e) = s.next_event().await.with_context(|| {
                ictl_l10n::trf!(
                    "读取任务 {id} 的事件流出错（连接断了或数据不完整）",
                    "Reading the event stream of task {id} failed (the connection broke, or the data is incomplete)"
                )
            })? {
                finished = e.event == "done";
                println!("{}", serde_json::to_string(&e)?);
            }
            if !finished {
                bail!(
                    "{}",
                    ictl_l10n::trf!(
                        "任务 {id} 的事件流在结束事件之前断了",
                        "The event stream of task {id} ended before its end event"
                    )
                );
            }
            return Ok(());
        }
        TaskAction::Replay(TaskReplayArgs { id, json }) => {
            let report = load_local_replay(socket, data_dir, &id).await?;
            return print_replay(&report, json);
        }
        TaskAction::Export(TaskExportArgs { id, output, raw }) => {
            if let Some(dest) = output.as_deref() {
                let _ = crate::diagnose::validate_output_path(dest)?;
            }
            let report = load_local_replay(socket, data_dir, &id).await?;
            let html = ictl_tasks::report::render_html(&report, !raw);
            let dest = output.unwrap_or_else(|| default_export_path(&report.task.id, &id));
            return write_export_html(&dest, &html, raw);
        }
        TaskAction::Finish(TaskFinishArgs { failed, summary }) => {
            let token = std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.is_empty()).with_context(|| {
                ictl_l10n::trf!("没有设 {}：不在任务里", "{} isn't set: not inside a task", protocol::TASK_TOKEN_ENV)
            })?;
            let req = Request::TaskFinish { ok: !failed, summary: summary.join(" ") };
            return expect_ok(protocol::as_task(Some(token), None, ask(socket, &req)).await);
        }
        TaskAction::Pause(TaskIdArgs { id }) => control(id, "pause", None, false),
        TaskAction::Resume(TaskIdArgs { id }) => control(id, "resume", None, false),
        TaskAction::Takeover(TaskIdArgs { id }) => control(id, "takeover", None, false),
        TaskAction::Handback(TaskIdArgs { id }) => control(id, "handback", None, false),
        TaskAction::Stop(TaskIdArgs { id }) => control(id, "stop", None, false),
        TaskAction::Approve(TaskConfirmArgs { id, step }) => control(id, "confirm", step, true),
        TaskAction::Reject(TaskConfirmArgs { id, step }) => control(id, "confirm", step, false),
        TaskAction::Say(TaskSayArgs { id, text }) => Request::TaskControl {
            id,
            action: "say".into(),
            step: None,
            approve: false,
            by: Some("cli".into()),
            for_pid: None,
            text: Some(text.join(" ")),
        },
        TaskAction::Mode(TaskModeArgs { mode, id }) => {
            let target_id = match id {
                Some(id) => id,
                None => {
                    let tasks = protocol::task_list(socket).await.map_err(anyhow::Error::msg)?;
                    resolve_active_task_id(&tasks, None)?
                }
            };
            let mode: protocol::ControlMode = mode.into();
            Request::TaskControl {
                id: target_id,
                action: "mode".into(),
                step: None,
                approve: false,
                by: Some("cli".into()),
                for_pid: None,
                text: Some(mode.as_str().to_owned()),
            }
        }
    };
    // inside a task (its agent's shell) the token goes along, and the daemon refuses: only the user controls a task
    let token = std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.is_empty());
    expect_ok(protocol::as_task(token, None, ask(socket, &req)).await)
}

async fn ask(socket: &Path, req: &Request) -> anyhow::Result<Response> {
    protocol::call(socket, req, Some(Duration::from_secs(10))).await.with_context(|| {
        ictl_l10n::trf!(
            "连不上守护进程（{}）；确认它在运行（iphone-control status）",
            "Can't reach the daemon ({}); make sure it is running (iphone-control status)",
            socket.display()
        )
    })
}

fn expect_ok(r: anyhow::Result<Response>) -> anyhow::Result<()> {
    match r? {
        Response::Error { message, .. } => bail!("{message}"),
        _ => Ok(()),
    }
}

async fn list(socket: &Path, json: bool) -> anyhow::Result<()> {
    print_list(protocol::task_list(socket).await.map_err(anyhow::Error::msg)?, json)
}

fn print_list(tasks: Vec<protocol::TaskInfo>, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&tasks)?);
        return Ok(());
    }
    if tasks.is_empty() {
        println!("{}", ictl_l10n::tr!("还没有任务", "No tasks yet"));
    }
    for t in &tasks {
        let title: String = t.title.lines().next().unwrap_or_default().chars().take(60).collect();
        let mode_tag = if t.mode.is_drive() { String::new() } else { format!(" [{}]", t.mode) };
        println!(
            "{}  {:<11} {:>3} {}  {:<10}{mode_tag} {title}",
            t.id,
            t.state,
            t.steps,
            ictl_l10n::tr!("步", "steps"),
            t.owner
        );
    }
    Ok(())
}

async fn stream_remote_events(r: &remote::Remote, id: &str) -> anyhow::Result<()> {
    let mut events = r.events(id).await?;
    let mut finished = false;
    while let Some(e) = events.next().await.with_context(|| {
        ictl_l10n::trf!(
            "读取远端任务 {id} 的事件流出错（连接断了或数据不完整）",
            "Reading the remote event stream of task {id} failed (the connection broke, or the data is incomplete)"
        )
    })? {
        finished = e.event == "done";
        println!("{}", serde_json::to_string(&e)?);
    }
    if !finished {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "远端任务 {id} 的事件流在结束事件之前断了",
                "The remote event stream of task {id} ended before its end event"
            )
        );
    }
    Ok(())
}

/// Every subcommand through another machine's viewer: the login (`IPHONE_CONTROL_VIEWER_TOKEN`) for all of them but
/// `finish`, which is the task's own (its token). In a command `task run --url` started the login isn't there, so
/// the agent can't pause or confirm its own task, as on this machine
async fn run_remote(url: &str, ca: Option<&Path>, action: TaskAction) -> anyhow::Result<()> {
    if let TaskAction::Run(TaskRunArgs { record, record_out, .. }) = &action
        && (*record || record_out.is_some())
    {
        bail!(
            "{}",
            ictl_l10n::tr!(
                "--record / --record-out 仅支持本机守护进程录屏，暂不支持 --url 远端任务",
                "--record / --record-out only supports local daemon recording and is not supported with --url"
            )
        );
    }
    if let TaskAction::Finish(TaskFinishArgs { failed, summary }) = &action {
        let token = std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.is_empty()).with_context(|| {
            ictl_l10n::trf!("没有设 {}：不在任务里", "{} isn't set: not inside a task", protocol::TASK_TOKEN_ENV)
        })?;
        return remote::Remote::new(url, ca, None)?.finish(&token, !failed, &summary.join(" ")).await;
    }
    let r = remote::Remote::new(url, ca, Some(remote::Remote::login_from_env()?))?;
    let (id, action, body) = match action {
        TaskAction::Run(TaskRunArgs { title, owner, apps, mode, command, .. }) => {
            return run_command(&Backend::Remote(r), title, &owner, &apps, mode.into(), None, &command).await;
        }
        TaskAction::List(TaskListArgs { json }) => return print_list(r.list().await?, json),
        TaskAction::Events(TaskIdArgs { id }) => return stream_remote_events(&r, &id).await,
        TaskAction::Replay(TaskReplayArgs { id, json }) => {
            let report = load_remote_replay(&r, &id).await?;
            return print_replay(&report, json);
        }
        TaskAction::Export(TaskExportArgs { id, output, raw }) => {
            validate_task_id_arg(&id)?;
            let dest = output.unwrap_or_else(|| default_export_path(&id, &id));
            // Pre-validate the destination before making remote calls so an existing dir/symlink fails fast.
            let _ = crate::diagnose::validate_output_path(&dest)?;
            let html = if !raw {
                match r.export_html(&id).await? {
                    Some(html) => html,
                    None => {
                        // Connected to an older viewer without `/export`: fall back to SSE events + local render.
                        let report = load_remote_replay(&r, &id).await?;
                        ictl_tasks::report::render_html(&report, true)
                    }
                }
            } else {
                let report = load_remote_replay(&r, &id).await?;
                ictl_tasks::report::render_html(&report, false)
            };
            return write_export_html(&dest, &html, raw);
        }
        TaskAction::Finish(_) => unreachable!("handled above"),
        TaskAction::Pause(TaskIdArgs { id }) => (id, "pause", json!({})),
        TaskAction::Resume(TaskIdArgs { id }) => (id, "resume", json!({})),
        TaskAction::Takeover(TaskIdArgs { id }) => (id, "takeover", json!({})),
        TaskAction::Handback(TaskIdArgs { id }) => (id, "handback", json!({})),
        TaskAction::Stop(TaskIdArgs { id }) => (id, "stop", json!({})),
        TaskAction::Approve(TaskConfirmArgs { id, step }) => (id, "confirm", json!({"step": step, "approve": true})),
        TaskAction::Reject(TaskConfirmArgs { id, step }) => (id, "confirm", json!({"step": step, "approve": false})),
        TaskAction::Say(TaskSayArgs { id, text }) => (id, "say", json!({"text": text.join(" ")})),
        TaskAction::Mode(TaskModeArgs { mode, id }) => {
            let target_id = match id {
                Some(id) => id,
                None => {
                    let tasks = r.list().await?;
                    resolve_active_task_id(&tasks, None)?
                }
            };
            let mode: protocol::ControlMode = mode.into();
            (target_id, "mode", json!({"mode": mode.as_str()}))
        }
    };
    r.control(&id, action, &body).await
}

/// Where `task run` opens its task
enum Backend<'a> {
    /// The daemon's socket, on this machine
    Local(&'a Path),
    /// Another machine's viewer (`--url`)
    Remote(remote::Remote),
}

/// The open task's lease, with its events
enum Lease {
    Local(protocol::TaskStream),
    Remote(remote::Events),
}

impl Lease {
    async fn next(&mut self) -> Option<protocol::TaskEvent> {
        match self {
            Self::Local(s) => s.next().await,
            Self::Remote(e) => match e.next().await {
                Ok(ev) => ev,
                Err(err) => {
                    tracing::warn!("remote task event stream error: {err}");
                    None
                }
            },
        }
    }
}

impl Backend<'_> {
    async fn open(
        &self,
        title: &str,
        owner: &str,
        apps: &[String],
        mode: protocol::ControlMode,
    ) -> anyhow::Result<(protocol::TaskOpened, Lease)> {
        Ok(match self {
            Self::Local(socket) => {
                let (o, s) = protocol::open_task_with_mode(socket, title, owner, apps, mode, None)
                    .await
                    .map_err(anyhow::Error::msg)?;
                (o, Lease::Local(s))
            }
            Self::Remote(r) => {
                let (o, e) = r.open_with_mode(title, owner, apps, mode).await?;
                (o, Lease::Remote(e))
            }
        })
    }

    /// Before the command starts: what it starts is the task's agent, which may not control the task. On another
    /// machine the agent never has the login that could
    async fn agent_follows(&self, token: &str) {
        if let Self::Local(socket) = self {
            let _ = protocol::as_task(Some(token.to_owned()), None, ask(socket, &Request::TaskAgent)).await;
        }
    }

    /// The command's environment, besides the task's token and id
    fn env(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::Local(socket) => {
                // Keep the child on the same daemon this task opened on without setting `ICTL_SOCKET` when using the
                // default socket (so `--instance X` inside the child never hits a managed-key conflict).
                local_child_env(
                    socket,
                    &ictl_protocol::default_socket(),
                    std::env::var(ictl_protocol::env::SOCKET).ok().as_deref(),
                    std::env::var(ictl_protocol::env::INSTANCE).ok().as_deref(),
                )
            }
            Self::Remote(r) => r.env(),
        }
    }

    /// Ends the task with the command's result (nothing changes if it ended already)
    async fn finish(&self, token: &str, ok: bool, summary: &str) {
        match self {
            Self::Local(socket) => {
                let req = Request::TaskFinish { ok, summary: summary.to_owned() };
                let _ = protocol::as_task(Some(token.to_owned()), None, ask(socket, &req)).await;
            }
            Self::Remote(r) => {
                let _ = r.finish(token, ok, summary).await;
            }
        }
    }

    /// The user stops the task (Ctrl-C, SIGTERM); whether it was taken
    async fn stop(&self, id: &str) -> bool {
        match self {
            Self::Local(socket) => {
                let req = Request::TaskControl {
                    id: id.into(),
                    action: "stop".into(),
                    step: None,
                    approve: false,
                    by: Some("owner".into()),
                    for_pid: None,
                    text: None,
                };
                matches!(ask(socket, &req).await, Ok(Response::Text { .. }))
            }
            Self::Remote(r) => r.stop(id).await,
        }
    }

    async fn state(&self, id: &str) -> Option<String> {
        match self {
            Self::Local(socket) => {
                protocol::task_list(socket).await.ok()?.into_iter().find(|t| t.id == id).map(|t| t.state)
            }
            Self::Remote(r) => r.state(id).await,
        }
    }
}

struct TaskRecordCfg<'a> {
    data_dir: &'a Path,
    custom_out: Option<PathBuf>,
}

struct ActiveTaskRecorder {
    stop_tx: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<anyhow::Result<crate::record::RecordOutcome>>,
}

const TASK_RECORD_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);

fn start_task_recorder(socket: &Path, cfg: TaskRecordCfg<'_>, task_id: &str) -> ActiveTaskRecorder {
    let rec_path = match cfg.custom_out {
        Some(p) => p,
        None => {
            let tasks_dir = cfg.data_dir.join("tasks");
            let _ = ictl_fs::ensure_private_dir(&tasks_dir);
            tasks_dir.join(format!("{task_id}.mp4"))
        }
    };
    eprintln!("{}", ictl_l10n::trf!("已开始任务录屏 -> {}", "Recording task screen -> {}", rec_path.display()));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sock = socket.to_path_buf();
    let handle = tokio::spawn(async move { crate::record::record_to_file(&sock, &rec_path, None, stop_rx).await });
    ActiveTaskRecorder { stop_tx, handle }
}

async fn finish_task_recorder(rec: ActiveTaskRecorder) {
    let _ = rec.stop_tx.send(true);
    let abort_handle = rec.handle.abort_handle();
    match tokio::time::timeout(TASK_RECORD_FLUSH_TIMEOUT, rec.handle).await {
        Ok(Ok(Ok(outcome))) => {
            if outcome.config_changed {
                eprintln!(
                    "{}",
                    ictl_l10n::trf!(
                        "警告：任务录屏期间视频流参数变化，已干净保存前 {} 帧完整可播视频",
                        "Warning: video stream parameters changed during task recording; cleanly saved the first {} playable frames",
                        outcome.summary.frames
                    )
                );
            }
            eprintln!("{}", crate::record::format_saved_summary(&outcome));
        }
        Ok(Ok(Err(e))) => {
            eprintln!(
                "{}",
                ictl_l10n::trf!(
                    "警告：任务录屏未保存（不影响任务结果）：{e:#}",
                    "Warning: task recording was not saved (task result unaffected): {e:#}"
                )
            );
        }
        Ok(Err(e)) => {
            eprintln!(
                "{}",
                ictl_l10n::trf!(
                    "警告：任务录屏后台任务异常结束：{e}",
                    "Warning: task recording background task failed: {e}"
                )
            );
        }
        Err(_) => {
            abort_handle.abort();
            eprintln!(
                "{}",
                ictl_l10n::tr!(
                    "警告：等待任务录屏收尾超时（3 秒），已继续退出",
                    "Warning: timed out waiting 3s for task recording to flush; continuing exit"
                )
            );
        }
    }
}

/// `task run`: the task lives as long as the command
async fn run_command(
    backend: &Backend<'_>,
    title: Option<String>,
    owner: &str,
    apps: &[String],
    mode: protocol::ControlMode,
    record: Option<TaskRecordCfg<'_>>,
    command: &[String],
) -> anyhow::Result<()> {
    let title = title.unwrap_or_else(|| command.join(" "));
    let (opened, mut lease) = backend.open(&title, owner, apps, mode).await?;
    eprintln!("{}", ictl_l10n::trf!("任务 {} 已开始", "Task {} started", opened.id));
    if !mode.is_drive() {
        eprintln!("{}", ictl_l10n::trf!("控制模式：{mode}", "Control mode: {mode}"));
    }
    if !apps.is_empty() {
        eprintln!("{}", ictl_l10n::trf!("只在这些 App 里操作：{}", "Limited to these apps: {}", apps.join(", ")));
    }
    // the command and what it starts may not control the task, only stop it; said before it starts
    backend.agent_follows(&opened.token).await;
    let mut cmd = tokio::process::Command::new(&command[0]);
    // its own group: stopping the task stops everything it started (an agent and its MCP server); on Windows
    // procgroup::stop kills the tree by parent instead
    #[cfg(unix)]
    cmd.process_group(0);
    // the login stays with whoever runs `task run`: the agent only works for its task (it can't approve its own
    // confirmations with a login); strip `IPHONE_CONTROL_MODE`, `IPHONE_CONTROL_ALLOW_SECRET_HANDLES`, and every
    // `ICTL_SECRET_*` host secret variable so the agent child can never bypass daemon gating via shell `env`.
    cmd.args(&command[1..])
        .env(protocol::TASK_TOKEN_ENV, &opened.token)
        .env(ictl_protocol::env::TASK_ID, &opened.id)
        .envs(backend.env());
    strip_task_child_env(&mut cmd, std::env::vars_os().map(|(k, _)| k));
    let spawned = cmd.kill_on_drop(true).spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let why = ictl_l10n::trf!("启动不了 {}：{e}", "Can't start {}: {e}", command[0]);
            // ended as failed while the lease is still held (dropping it first would make it abandoned)
            backend.finish(&opened.token, false, &why).await;
            drop(lease);
            bail!("{why}");
        }
    };
    let recorder = match (backend, record) {
        (Backend::Local(socket), Some(cfg)) => Some(start_task_recorder(socket, cfg, &opened.id)),
        _ => None,
    };
    let pid = child.id().map(|p| p as i32);
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(windows)]
    let mut term = protocol::ConsoleEnd::new()?;
    let mut outcome: Option<String> = None;
    let mut ended = false;
    // the command ended the task itself and is on its way out: stopped only if it is still there after this
    let mut grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut outstayed = false;
    let status = loop {
        tokio::select! {
            s = child.wait() => break s?,
            e = lease.next(), if !ended => {
                if let Some(e) = &e && e.event != "done" {
                    continue;
                }
                ended = true;
                outcome = e.and_then(|e| e.data["outcome"].as_str().map(str::to_owned));
                if finished_inside(outcome.as_deref()) {
                    grace = Some(Box::pin(tokio::time::sleep(FINISH_GRACE)));
                } else {
                    // stopped or interrupted elsewhere, or the daemon (viewer) went away: the command can't go on
                    stop_group(pid);
                }
            }
            () = async { grace.as_mut().expect("guarded").await }, if grace.is_some() => {
                grace = None;
                outstayed = true;
                stop_group(pid);
            }
            _ = tokio::signal::ctrl_c() => stop_here(backend, &opened.id, pid).await,
            _ = term.recv() => stop_here(backend, &opened.id, pid).await,
        }
    };
    // the command is gone, but what it started may not be (an MCP server that ignores SIGTERM): stopped right away,
    // while the group still holds its number (the leader was just reaped: once the group is empty the number may go
    // to another process), and waited for before exiting, as exiting would take the delayed SIGKILL of `stop_group`
    // with it. Its grace runs alongside telling the daemon, which unlocks the phone
    let leftovers = pid
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| crate::procgroup::any_left(p))
        .map(|p| tokio::spawn(async move { crate::procgroup::stop_and_wait(&[p]).await }));
    if !ended {
        // the command may have ended the task itself (`task finish`); then this changes nothing
        backend.finish(&opened.token, status.success(), "").await;
    }
    let outcome = match outcome {
        Some(o) => o,
        None => backend.state(&opened.id).await.unwrap_or_default(),
    };
    eprintln!("{}", ictl_l10n::trf!("任务 {} 结束：{outcome}", "Task {} ended: {outcome}", opened.id));
    if let Some(h) = leftovers {
        let _ = h.await;
    }
    // Explicitly stop and await the background recorder BEFORE `std::process::exit`, which skips `Drop` and aborts
    // tokio tasks without flushing `HevcFmp4Writer`!
    if let Some(rec) = recorder {
        finish_task_recorder(rec).await;
    }
    drop(lease);
    // a command stopped on Windows has an exit code all the same, taskkill's
    let code = status.code().filter(|_| !(cfg!(windows) && outstayed));
    std::process::exit(exit_code(code, &outcome));
}

/// How long a command that ended its task (`task finish`) has to exit before it is stopped
const FINISH_GRACE: Duration = Duration::from_secs(5);

/// The task ended from inside the command: only a process with the task's token can finish it, and this one only
/// finishes it after the command exited. Any other end (stopped, interrupted) came from elsewhere
fn finished_inside(outcome: Option<&str>) -> bool {
    matches!(outcome, Some("completed" | "failed" | "rejected"))
}

/// The command's own exit code; when it was stopped (a signal, no code), the task's result: 0 if it completed
fn exit_code(code: Option<i32>, outcome: &str) -> i32 {
    code.unwrap_or(if outcome == "completed" { 0 } else { 1 })
}

/// Ctrl-C or SIGTERM: the user stops the task (the lease then reports it, and the command is stopped)
async fn stop_here(backend: &Backend<'_>, id: &str, pid: Option<i32>) {
    if !backend.stop(id).await {
        stop_group(pid);
    }
}

/// The command's process group ([`crate::procgroup::stop`])
fn stop_group(pid: Option<i32>) {
    if let Some(pid) = pid.and_then(|p| u32::try_from(p).ok()) {
        crate::procgroup::stop(pid);
    }
}

fn active_task_refusal(id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        ictl_l10n::trf!(
            "任务 {id} 仍在进行中；请等待它结束后再回放/导出，或先用 iphone-control task events {id} 实时查看事件",
            "Task {id} is still active; wait for it to finish before replaying/exporting, or follow live with `iphone-control task events {id}`"
        )
    )
}

fn validate_task_id_arg(id: &str) -> anyhow::Result<()> {
    if !is_valid_task_id(id) {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "无效的任务 ID：{id}（仅允许字母、数字、- 与 _）",
                "Invalid task ID: {id} (only ASCII letters, digits, '-' and '_' are allowed)"
            )
        );
    }
    Ok(())
}

/// Returns `true` when `arg` has a `.jsonl` extension (explicit local task-log file path).
fn has_jsonl_extension(arg: &str) -> bool {
    Path::new(arg).extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
}

async fn load_local_replay(socket: &Path, data_dir: &Path, id: &str) -> anyhow::Result<TaskReplayReport> {
    if has_jsonl_extension(id) {
        let path = Path::new(id);
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                return TaskReplayReport::from_jsonl_file(path)
                    .with_context(|| format!("failed to parse task log {}", path.display()));
            }
            Ok(_) => {
                bail!(
                    "{}",
                    ictl_l10n::trf!("指定路径不是普通文件：{}", "Path is not a regular file: {}", path.display())
                );
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                bail!("{}", ictl_l10n::trf!("找不到任务日志文件：{}", "Task log file not found: {}", path.display()));
            }
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        }
    }
    validate_task_id_arg(id)?;
    let daemon_err = match protocol::task_list(socket).await {
        Ok(list) => {
            if let Some(info) = list.into_iter().find(|t| t.id == id) {
                if info.active() {
                    return Err(active_task_refusal(id));
                }
                match drain_local_events(socket, id).await {
                    Ok(events) => return Ok(TaskReplayReport::from_events(&events, info.ended)?),
                    Err(e) => Some(e.to_string()),
                }
            } else {
                None
            }
        }
        Err(e) => Some(e),
    };

    // Offline / rotated-out fallback: read `<data_dir>/tasks/<id>.jsonl` directly.
    let offline = data_dir.join("tasks").join(format!("{id}.jsonl"));
    match std::fs::symlink_metadata(&offline) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "拒绝读取符号链接任务日志：{}",
                    "Refusing to read symlinked task log: {}",
                    offline.display()
                )
            );
        }
        Ok(meta) if meta.is_file() => {
            return TaskReplayReport::from_jsonl_file(&offline)
                .with_context(|| format!("failed to parse offline task log {}", offline.display()));
        }
        _ => {}
    }

    if let Some(err) = daemon_err {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "找不到任务 {id}（守护进程：{err}；离线日志 {} 不存在）",
                "Task {id} not found (daemon: {err}; offline log {} does not exist)",
                offline.display()
            )
        );
    }
    bail!(
        "{}",
        ictl_l10n::trf!(
            "没有找到任务 {id}（离线日志 {} 也不存在）",
            "No such task: {id} (offline log {} not found either)",
            offline.display()
        )
    );
}

async fn drain_local_events(socket: &Path, id: &str) -> anyhow::Result<Vec<protocol::TaskEvent>> {
    let mut stream = protocol::task_events(socket, id).await.map_err(anyhow::Error::msg)?;
    let mut events = Vec::new();
    let mut finished = false;
    tokio::time::timeout(REPLAY_STREAM_TIMEOUT, async {
        while let Some(ev) = stream.next_event().await.map_err(|e| {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::trf!("读取任务事件流失败：{e}", "Reading the task event stream failed: {e}")
            )
        })? {
            if events.len() >= MAX_REPLAY_EVENTS {
                bail!(
                    "{}",
                    ictl_l10n::trf!(
                        "任务事件流超过安全上限（{MAX_REPLAY_EVENTS} 条）",
                        "Task event stream exceeded safety limit ({MAX_REPLAY_EVENTS} events)"
                    )
                );
            }
            finished = ev.event == "done";
            events.push(ev);
            if finished {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("{}", ictl_l10n::tr!("读取任务事件流超时", "Timed out reading task event stream"))
    })??;
    // a stream that ends without `done` is not the whole task: the report built from it would look complete and
    // silently miss everything after the break (the caller falls back to the task's log on disk instead)
    if !finished {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "任务 {id} 的事件流在结束事件之前断了（只收到 {} 条）",
                "The event stream of task {id} broke before its end event (only {} events)",
                events.len()
            )
        );
    }
    Ok(events)
}

async fn load_remote_replay(r: &remote::Remote, id: &str) -> anyhow::Result<TaskReplayReport> {
    validate_task_id_arg(id)?;
    let list = r.list().await?;
    let ended_hint = if let Some(info) = list.into_iter().find(|t| t.id == id) {
        if info.active() {
            return Err(active_task_refusal(id));
        }
        info.ended
    } else {
        None
    };
    let mut stream = r.events(id).await?;
    let mut events = Vec::new();
    let mut finished = false;
    tokio::time::timeout(REPLAY_STREAM_TIMEOUT, async {
        while let Some(ev) = stream.next().await? {
            if events.len() >= MAX_REPLAY_EVENTS {
                bail!(
                    "{}",
                    ictl_l10n::trf!(
                        "远端任务事件流超过安全上限（{MAX_REPLAY_EVENTS} 条）",
                        "Remote task event stream exceeded safety limit ({MAX_REPLAY_EVENTS} events)"
                    )
                );
            }
            finished = ev.event == "done";
            events.push(ev);
            if finished {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("{}", ictl_l10n::tr!("读取远端任务事件流超时", "Timed out reading remote task event stream"))
    })??;
    // as locally: a stream that ends without `done` is not the whole task, and a report from it would look complete
    if !finished {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "远端任务 {id} 的事件流在结束事件之前断了（只收到 {} 条）",
                "The remote event stream of task {id} broke before its end event (only {} events)",
                events.len()
            )
        );
    }
    Ok(TaskReplayReport::from_events(&events, ended_hint)?)
}

fn print_replay(report: &TaskReplayReport, json: bool) -> anyhow::Result<()> {
    let text = if json { format!("{}\n", serde_json::to_string_pretty(report)?) } else { report.render_text() };
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        res => Ok(res?),
    }
}

fn default_export_path(task_id: &str, raw_arg: &str) -> PathBuf {
    let candidate = if is_valid_task_id(task_id) {
        task_id.to_owned()
    } else {
        Path::new(raw_arg)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "task".to_owned())
    };
    PathBuf::from(format!("task-{candidate}-report.html"))
}

fn write_export_html(dest: &Path, html: &str, raw: bool) -> anyhow::Result<()> {
    let (dir, name) = crate::diagnose::validate_output_path(dest)?;
    ictl_fs::write_atomic_with(&dir, &name, 0o600, |mut f| f.write_all(html.as_bytes()))
        .with_context(|| format!("failed to write {}", dest.display()))?;
    if raw {
        println!(
            "{}",
            ictl_l10n::trf!(
                "已导出未脱敏 HTML 审计报告（--raw，分享前请核对）：{}",
                "Exported UNREDACTED HTML audit report (--raw; review before sharing): {}",
                dest.display()
            )
        );
    } else {
        println!(
            "{}",
            ictl_l10n::trf!("已导出脱敏 HTML 审计报告：{}", "Exported redacted HTML audit report: {}", dest.display())
        );
    }
    Ok(())
}

/// Strips privileged host credentials, mode overrides, and `ICTL_SECRET_*` secret-handle variables from a `task run`
/// child process so the spawned AI agent cannot read daemon secrets through a shell (`env` / `printenv`).
fn strip_task_child_env(cmd: &mut tokio::process::Command, env_keys: impl IntoIterator<Item = std::ffi::OsString>) {
    cmd.env_remove(remote::LOGIN_ENV)
        .env_remove(ictl_protocol::env::MODE)
        .env_remove(ictl_protocol::env::ALLOW_SECRET_HANDLES);
    for k in env_keys {
        if ictl_protocol::env::is_secret_env_key(&k.to_string_lossy()) {
            cmd.env_remove(&k);
        }
    }
}

/// What a local task child's environment gets besides its token:
/// - `ICTL_SOCKET` only when `socket` differs from `default_socket` OR when the parent environment already carries a
///   different `ICTL_SOCKET` (so normal default-instance tasks don't inject `ICTL_SOCKET` and break
///   `iphone-control --instance X` inside the child, while explicit custom `--socket` tasks still reach the same daemon).
/// - `IPHONE_CONTROL_INSTANCE=default` when the parent isn't a named instance, so an instance named in the shared
///   settings file can't hijack the child (while `--instance X` on the child's CLI still overrides it cleanly).
fn local_child_env(
    socket: &Path,
    default_socket: &Path,
    parent_socket: Option<&str>,
    parent_instance: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    let needs_socket = !ictl_fs::same_path(socket, default_socket)
        || parent_socket.filter(|s| !s.is_empty()).is_some_and(|s| !ictl_fs::same_path(Path::new(s), socket));
    if needs_socket {
        env.push((ictl_protocol::env::SOCKET, socket.to_string_lossy().into_owned()));
    }
    if parent_instance.map(str::is_empty).unwrap_or(true) {
        env.push((ictl_protocol::env::INSTANCE, ictl_protocol::instance::DEFAULT.to_owned()));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_finished_its_task_is_given_time_to_exit() {
        for o in ["completed", "failed", "rejected"] {
            assert!(finished_inside(Some(o)), "{o}");
        }
        for o in [Some("cancelled"), Some("interrupted"), Some("abandoned"), None] {
            assert!(!finished_inside(o), "{o:?}: stop it now");
        }
    }

    #[test]
    fn the_exit_code_is_the_command_s_or_the_task_s_result() {
        assert_eq!(exit_code(Some(0), "failed"), 0, "its own code wins");
        assert_eq!(exit_code(Some(3), "completed"), 3);
        assert_eq!(exit_code(None, "completed"), 0, "stopped after it completed the task");
        assert_eq!(exit_code(None, "cancelled"), 1);
        assert_eq!(exit_code(None, ""), 1);
    }

    fn sample_jsonl(id: &str) -> String {
        format!(
            concat!(
                r#"{{"t":1000,"seq":1,"event":"task","data":{{"id":"{id}","title":"Check user@example.com","owner":"cli","udid":"00008130-001A2B3C4D5E6F78","started":1000,"apps":[]}}}}"#,
                "\n",
                r#"{{"t":1200,"seq":2,"event":"step","data":{{"id":1,"tool":"iphone_screenshot","args":{{}},"status":"running"}}}}"#,
                "\n",
                r#"{{"t":1400,"seq":3,"event":"step","data":{{"id":1,"status":"ok","ms":200,"result":"ok","timings_ms":{{"admit":2,"lock_wait":3,"observe":190,"dispatch":0,"settle":0,"total":200}}}}}}"#,
                "\n",
                r#"{{"t":1500,"seq":4,"event":"done","data":{{"ok":true,"stopped":false,"outcome":"completed","summary":"Done","ended":1500}}}}"#,
                "\n"
            ),
            id = id
        )
    }

    #[tokio::test]
    async fn offline_replay_and_export_work_enforce_traversal_and_atomic_0600() {
        let tmp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let tasks_dir = tmp.path().join("tasks");
        std::fs::create_dir_all(&tasks_dir).unwrap();
        let id = "aabbcc112233";
        let log_path = tasks_dir.join(format!("{id}.jsonl"));
        std::fs::write(&log_path, sample_jsonl(id)).unwrap();
        let missing_sock = tmp.path().join("no-daemon.sock");

        // 1. Offline fallback via `<data_dir>/tasks/<id>.jsonl`.
        let rep = load_local_replay(&missing_sock, tmp.path(), id).await.unwrap();
        assert_eq!(rep.task.id, id);
        assert_eq!(rep.wall_ms, Some(500));
        assert!(rep.has_timings);

        // 2. Direct `.jsonl` file path works too.
        let rep2 = load_local_replay(&missing_sock, tmp.path(), log_path.to_str().unwrap()).await.unwrap();
        assert_eq!(rep2, rep);

        // 3. Path traversal IDs are rejected before touching filesystem; missing explicit `.jsonl` reports file-not-found.
        for bad in ["../escape", "a/b", r"a\b", "..", ""] {
            assert!(load_local_replay(&missing_sock, tmp.path(), bad).await.is_err(), "must reject {bad}");
        }
        let missing_jsonl = tmp.path().join("does-not-exist.jsonl");
        let missing_err = load_local_replay(&missing_sock, tmp.path(), missing_jsonl.to_str().unwrap())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            missing_err.contains("找不到任务日志文件") || missing_err.contains("Task log file not found"),
            "missing .jsonl path should report file-not-found rather than invalid ID: {missing_err}"
        );

        // 3b. Kills M23: symlinked `<data_dir>/tasks/<id>.jsonl` MUST be refused.
        #[cfg(unix)]
        {
            let sym_id = "symlink00001";
            let sym_path = tasks_dir.join(format!("{sym_id}.jsonl"));
            std::os::unix::fs::symlink(&log_path, &sym_path).unwrap();
            let sym_err = load_local_replay(&missing_sock, tmp.path(), sym_id).await.unwrap_err().to_string();
            assert!(
                sym_err.contains("符号链接") || sym_err.contains("symlink"),
                "offline symlink task log must be refused: {sym_err}"
            );
        }

        // 4. Export writes atomically with 0o600 on Unix, redacts by default, and supports `--raw`.
        let out_redacted = tmp.path().join("out-redacted.html");
        run(
            &missing_sock,
            tmp.path(),
            None,
            None,
            TaskAction::Export(TaskExportArgs { id: id.into(), output: Some(out_redacted.clone()), raw: false }),
        )
        .await
        .unwrap();
        let html = std::fs::read_to_string(&out_redacted).unwrap();
        assert!(!html.contains("00008130-001A2B3C4D5E6F78"));
        assert!(!html.contains("user@example.com"));
        assert!(html.contains("banner-safe"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out_redacted).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let out_raw = tmp.path().join("out-raw.html");
        run(
            &missing_sock,
            tmp.path(),
            None,
            None,
            TaskAction::Export(TaskExportArgs { id: id.into(), output: Some(out_raw.clone()), raw: true }),
        )
        .await
        .unwrap();
        let raw_html = std::fs::read_to_string(&out_raw).unwrap();
        assert!(raw_html.contains("00008130-001A2B3C4D5E6F78"));
        assert!(raw_html.contains("banner-warn"));

        // 5. Existing directory (and Unix symlink) output target is refused upfront, even before loading the task.
        let dir_err = run(
            &missing_sock,
            tmp.path(),
            None,
            None,
            TaskAction::Export(TaskExportArgs {
                id: "nonexistent99".into(),
                output: Some(tmp.path().to_path_buf()),
                raw: false,
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            dir_err.contains("目录") || dir_err.contains("directory"),
            "export must reject directory output upfront before loading task: {dir_err}"
        );
        #[cfg(unix)]
        {
            let out_link = tmp.path().join("out-link.html");
            std::os::unix::fs::symlink(&out_redacted, &out_link).unwrap();
            let link_err = run(
                &missing_sock,
                tmp.path(),
                None,
                None,
                TaskAction::Export(TaskExportArgs { id: "nonexistent99".into(), output: Some(out_link), raw: false }),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                link_err.contains("符号链接") || link_err.contains("symlink"),
                "export must reject symlink output upfront before loading task: {link_err}"
            );
        }
    }

    #[tokio::test]
    async fn active_task_is_rejected_by_local_replay_and_export() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = ictl_fs::short_temp_dir("tr");
        let sock = dir.join("d.sock");
        let listener = protocol::ipc::Listener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (conn, _) = listener.accept().await.unwrap();
                let (r, mut w) = conn.into_split();
                let mut line = String::new();
                BufReader::new(r).read_line(&mut line).await.unwrap();
                let tasks = vec![protocol::TaskInfo {
                    id: "running00001".into(),
                    title: "Working".into(),
                    owner: "claude".into(),
                    udid: "U1".into(),
                    state: "running".into(),
                    started: 1000,
                    ended: None,
                    steps: 1,
                    apps: vec![],
                    mode: protocol::ControlMode::Drive,
                }];
                let resp = Response::text(serde_json::to_string(&tasks).unwrap());
                w.write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes()).await.unwrap();
            }
        });

        let err1 = load_local_replay(&sock, &dir, "running00001").await.unwrap_err().to_string();
        assert!(err1.contains("task events running00001"), "{err1}");
        let err2 = run(
            &sock,
            &dir,
            None,
            None,
            TaskAction::Export(TaskExportArgs {
                id: "running00001".into(),
                output: Some(dir.join("out.html")),
                raw: false,
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err2.contains("task events running00001"), "{err2}");
        server.await.unwrap();
    }

    #[test]
    fn replay_and_export_skip_sigpipe_and_startup_maintenance_lock() {
        let replay = TaskAction::Replay(TaskReplayArgs { id: "abc123".into(), json: false });
        let export = TaskAction::Export(TaskExportArgs { id: "abc123".into(), output: None, raw: false });
        assert!(!prints_and_exits(&replay));
        assert!(!prints_and_exits(&export));
        assert!(!crate::takes_startup_maintenance_lock(Some(&crate::Command::Task(crate::TaskArgs {
            url: None,
            ca: None,
            action: replay,
        }))));
        assert!(!crate::takes_startup_maintenance_lock(Some(&crate::Command::Task(crate::TaskArgs {
            url: None,
            ca: None,
            action: export,
        }))));
    }

    #[tokio::test]
    async fn task_run_record_rejects_remote_url_and_invalid_output_paths() {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let sock = dir.path().join("unused.sock");

        // 1. Remote `--url` with `--record` or `--record-out` fails BEFORE requiring viewer token or connecting.
        for (record, record_out) in [(true, None), (false, Some(dir.path().join("out.mp4")))] {
            let err = run(
                &sock,
                dir.path(),
                Some("https://127.0.0.1:8200".into()),
                None,
                TaskAction::Run(TaskRunArgs {
                    title: None,
                    owner: "test".into(),
                    apps: vec![],
                    mode: crate::CliControlMode::Drive,
                    record,
                    record_out,
                    command: vec!["true".into()],
                }),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("--record") && err.contains("--url"), "unexpected error: {err}");
        }

        // 2. Local `--record-out` pointing to an existing directory fails BEFORE opening a task on daemon.
        let existing_dir = dir.path().join("existing_dir");
        std::fs::create_dir(&existing_dir).unwrap();
        let err_dir = run(
            &sock,
            dir.path(),
            None,
            None,
            TaskAction::Run(TaskRunArgs {
                title: None,
                owner: "test".into(),
                apps: vec![],
                mode: crate::CliControlMode::Drive,
                record: false,
                record_out: Some(existing_dir),
                command: vec!["true".into()],
            }),
        )
        .await
        .unwrap_err();
        let err_dir_msg = format!("{err_dir:#}");
        assert!(
            !err_dir_msg.contains("unused.sock"),
            "must reject directory before connecting to daemon socket: {err_dir_msg}"
        );
        assert!(
            err_dir_msg.contains("existing_dir")
                && (err_dir_msg.contains("目录") || err_dir_msg.to_ascii_lowercase().contains("directory")),
            "expected directory validation error, got: {err_dir_msg}"
        );

        // 3. Local `--record-out` pointing to a symlink fails BEFORE opening a task on daemon without touching target.
        #[cfg(unix)]
        {
            let target = dir.path().join("victim.mp4");
            std::fs::write(&target, b"preserve").unwrap();
            let link = dir.path().join("record_link.mp4");
            ictl_fs::unixfs::symlink(&target, &link).unwrap();
            let err_link = run(
                &sock,
                dir.path(),
                None,
                None,
                TaskAction::Run(TaskRunArgs {
                    title: None,
                    owner: "test".into(),
                    apps: vec![],
                    mode: crate::CliControlMode::Drive,
                    record: false,
                    record_out: Some(link),
                    command: vec!["true".into()],
                }),
            )
            .await
            .unwrap_err();
            let err_link_msg = format!("{err_link:#}");
            assert!(
                !err_link_msg.contains("unused.sock"),
                "must reject symlink before connecting to daemon socket: {err_link_msg}"
            );
            assert!(
                err_link_msg.contains("符号链接") || err_link_msg.to_ascii_lowercase().contains("symlink"),
                "expected symlink validation error, got: {err_link_msg}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
        }
    }

    #[test]
    fn strip_task_child_env_removes_secret_handles_and_opt_in_flag() {
        let secret_upper = format!("{}DEMO", ictl_protocol::env::SECRET_ENV_PREFIX);
        let secret_lower = "ictl_secret_lower".to_owned();
        let mut cmd = tokio::process::Command::new("true");
        strip_task_child_env(
            &mut cmd,
            [
                std::ffi::OsString::from(&secret_upper),
                std::ffi::OsString::from(&secret_lower),
                std::ffi::OsString::from("PATH"),
            ],
        );
        let removed: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(removed.contains(&remote::LOGIN_ENV.to_owned()), "{removed:?}");
        assert!(removed.contains(&ictl_protocol::env::MODE.to_owned()), "{removed:?}");
        assert!(removed.contains(&ictl_protocol::env::ALLOW_SECRET_HANDLES.to_owned()), "{removed:?}");
        assert!(removed.contains(&secret_upper), "{removed:?}");
        assert!(removed.contains(&secret_lower), "{removed:?}");
        assert!(!removed.contains(&"PATH".to_owned()), "{removed:?}");
    }
    /// A local task child keeps the custom socket its task opened on and stays on `default`, while a default-socket
    /// task omits `ICTL_SOCKET` so running `--instance X` inside the child never hits a managed-key conflict.
    #[test]
    fn a_local_task_child_keeps_the_socket_and_the_instance_selection() {
        let default_sock = ictl_protocol::default_socket();
        let custom_sock = Path::new("/home/u/other/ctl.sock");

        if std::env::var_os("ICTL_TEST_LOCAL_CHILD_ENV").is_some() {
            let env = Backend::Local(&default_sock).env();
            assert!(
                !env.iter().any(|(k, _)| *k == ictl_protocol::env::SOCKET),
                "default socket must not inject ICTL_SOCKET via Backend::Local::env(): {env:?}"
            );
            assert!(
                env.iter().any(|(k, v)| *k == ictl_protocol::env::INSTANCE && v == ictl_protocol::instance::DEFAULT),
                "default instance must be pinned in child env: {env:?}"
            );
            return;
        }

        // 1. Default socket with no conflicting parent ICTL_SOCKET: omits ICTL_SOCKET, sets INSTANCE=default,
        //    so `--instance ipad` resolves cleanly without an environment conflict.
        let default_env = local_child_env(&default_sock, &default_sock, None, None);
        assert!(
            !default_env.iter().any(|(k, _)| *k == ictl_protocol::env::SOCKET),
            "default socket must not inject ICTL_SOCKET into task child: {default_env:?}"
        );
        assert!(
            default_env
                .iter()
                .any(|(k, v)| *k == ictl_protocol::env::INSTANCE && v == ictl_protocol::instance::DEFAULT),
            "{default_env:?}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let base = ictl_fs::normalize_path(tmp.path());
        let reg = ictl_protocol::instance::Registered {
            name: "ipad".into(),
            managed: ictl_protocol::instance::Managed {
                socket: base.join("ipad.sock"),
                data_dir: base.join("ipad-data"),
                udid: "00008020-00BB00BB00BB00BB".into(),
                port: 8203,
                id: "3f2a".into(),
            },
            settings: Vec::new(),
        };
        std::fs::write(tmp.path().join("ipad.env"), ictl_protocol::instance::render(&reg).unwrap()).unwrap();
        let lookup = |k: &str| default_env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        let resolved_ipad = ictl_protocol::instance::resolve(
            &ictl_protocol::instance::Invocation { instance: Some("ipad".into()), ..Default::default() },
            &[],
            &lookup,
            &|| Ok(tmp.path().to_path_buf()),
        )
        .expect("--instance ipad inside default-socket task child must not conflict");
        assert_eq!(resolved_ipad.name.as_deref(), Some("ipad"));
        let resolved_default = ictl_protocol::instance::resolve(
            &ictl_protocol::instance::Invocation::default(),
            &[(ictl_protocol::env::INSTANCE.to_owned(), "ipad".to_owned())],
            &lookup,
            &|| Ok(tmp.path().to_path_buf()),
        )
        .expect("default child stays on default even if shared env names ipad");
        assert_eq!(resolved_default.name, None);

        // 2. Default socket when parent env carries a DIFFERENT ICTL_SOCKET: overrides ICTL_SOCKET back to default.
        let override_env = local_child_env(&default_sock, &default_sock, Some("/home/u/stale/ctl.sock"), None);
        assert!(
            override_env.iter().any(|(k, v)| *k == ictl_protocol::env::SOCKET && Path::new(v) == default_sock),
            "must override stale parent ICTL_SOCKET: {override_env:?}"
        );

        // 3. Explicit custom socket: Backend::Local::env() propagates ICTL_SOCKET + INSTANCE=default.
        let custom_env = Backend::Local(custom_sock).env();
        assert!(
            custom_env.iter().any(|(k, v)| *k == ictl_protocol::env::SOCKET && v == "/home/u/other/ctl.sock"),
            "{custom_env:?}"
        );
        let named = local_child_env(custom_sock, &default_sock, None, Some("ipad"));
        assert!(
            !named.iter().any(|(k, _)| *k == ictl_protocol::env::INSTANCE),
            "a named parent's registration stays in force: {named:?}"
        );

        // 4. Clean-env subprocess verifies real Backend::Local(&default_sock).env() wiring end-to-end.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "task::tests::a_local_task_child_keeps_the_socket_and_the_instance_selection"])
            .env("ICTL_TEST_LOCAL_CHILD_ENV", "1")
            .env_remove(ictl_protocol::env::SOCKET)
            .env_remove(ictl_protocol::env::INSTANCE)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A task event stream (local or remote) that breaks partway or ends without `done` is an error, not the end of
    /// the task: `task events` exits non-zero, and replay/export don't take the half stream for a complete report.
    #[tokio::test]
    async fn a_broken_event_stream_is_an_error_not_the_end_of_the_task() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let tmp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = tmp.path().join("daemon.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let header = serde_json::json!({"t": 1, "seq": 1, "event": "task", "data": {"id": "t1"}}).to_string();
        let done = serde_json::json!(
            {"t": 3, "seq": 2, "event": "done", "data": {"ok": true, "stopped": false, "outcome": "completed"}}
        )
        .to_string();
        let hello = serde_json::to_string(&protocol::Response::text("streaming")).unwrap() + "\n";

        let server = tokio::spawn(async move {
            // 1. drain_local_events: half line
            // 2. drain_local_events: clean close without `done`
            // 3. drain_local_events: complete stream with `done`
            // 4. local `task events`: half line
            // 5. local `task events`: clean close without `done`
            // 6. local `task events`: complete stream with `done`
            let tails = [
                format!("{header}\n{{\"t\":2,\"ev"),
                format!("{header}\n"),
                format!("{header}\n{done}\n"),
                format!("{header}\n{{\"t\":2,\"ev"),
                format!("{header}\n"),
                format!("{header}\n{done}\n"),
            ];
            for tail in tails {
                let Ok((mut peer, _)) = listener.accept().await else { break };
                let mut line = String::new();
                if tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let _ = peer.write_all(format!("{hello}{tail}").as_bytes()).await;
                drop(peer);
            }
        });

        let err = drain_local_events(&socket, "t1").await.unwrap_err().to_string();
        assert!(err.contains("失败") || err.contains("failed"), "a half line: {err}");
        let err = drain_local_events(&socket, "t1").await.unwrap_err().to_string();
        assert!(err.contains("结束事件") || err.contains("end event"), "no done event: {err}");
        let events = drain_local_events(&socket, "t1").await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].event, "done");
        let err =
            run(&socket, tmp.path(), None, None, TaskAction::Events(TaskIdArgs { id: "t1".into() })).await.unwrap_err();
        assert!(format!("{err:#}").contains("t1"), "{err:#}");
        let err =
            run(&socket, tmp.path(), None, None, TaskAction::Events(TaskIdArgs { id: "t1".into() })).await.unwrap_err();
        assert!(format!("{err:#}").contains("t1"), "clean close without done must fail: {err:#}");
        run(&socket, tmp.path(), None, None, TaskAction::Events(TaskIdArgs { id: "t1".into() })).await.unwrap();
        server.await.unwrap();

        // Remote `task events --url`: cut chunked transfer, clean close without `done`, and complete stream with `done`.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", http.local_addr().unwrap());
        let remote_srv = tokio::spawn(async move {
            let accept_req = async |l: &tokio::net::TcpListener| {
                let (mut s, _) = l.accept().await.unwrap();
                let mut head = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut head).await;
                s
            };
            // 1. Cut chunked SSE (no terminating 0 chunk)
            let mut s = accept_req(&http).await;
            let body = b"event: task\ndata: {\"id\":\"t1\"}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            drop(s);

            // 2. Clean close after `task`, before `done`
            let mut s = accept_req(&http).await;
            let body = b"event: task\ndata: {\"id\":\"t1\"}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            drop(s);

            // 3. Complete stream ending in `done`
            let mut s = accept_req(&http).await;
            let body = b"event: task\ndata: {\"id\":\"t1\"}\n\nevent: done\ndata: {\"ok\":true,\"stopped\":false,\"outcome\":\"completed\"}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            drop(s);

            // 4. `load_remote_replay`: list -> completed task, then events cleanly closed without `done`
            let list_body = serde_json::json!({
                "tasks": [{
                    "id": "t1", "title": "Remote", "owner": "cli", "udid": "U",
                    "state": "completed", "started": 1000, "ended": 2000, "steps": 1, "apps": [], "mode": "drive"
                }]
            })
            .to_string();
            for ev_body in [
                b"event: task\ndata: {\"id\":\"t1\",\"title\":\"Remote\",\"owner\":\"cli\",\"udid\":\"U\",\"started\":1000,\"apps\":[]}\n\n".as_slice(),
                b"event: task\ndata: {\"id\":\"t1\",\"title\":\"Remote\",\"owner\":\"cli\",\"udid\":\"U\",\"started\":1000,\"apps\":[]}\n\nevent: done\ndata: {\"ok\":true,\"stopped\":false,\"outcome\":\"completed\",\"ended\":2000}\n\n".as_slice(),
            ] {
                let mut s = accept_req(&http).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                    list_body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                s.write_all(list_body.as_bytes()).await.unwrap();
                drop(s);

                let mut s = accept_req(&http).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                    ev_body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                s.write_all(ev_body).await.unwrap();
                drop(s);
            }
        });
        let r = remote::Remote::new(&url, None, Some("tok".into())).unwrap();
        let err = stream_remote_events(&r, "t1").await.unwrap_err();
        assert!(format!("{err:#}").contains("t1"), "cut remote stream must fail: {err:#}");
        let err = stream_remote_events(&r, "t1").await.unwrap_err();
        assert!(format!("{err:#}").contains("t1"), "remote stream without done must fail: {err:#}");
        stream_remote_events(&r, "t1").await.unwrap();

        let err = load_remote_replay(&r, "t1").await.unwrap_err().to_string();
        assert!(err.contains("结束事件") || err.contains("end event"), "remote replay without done must fail: {err}");
        let rep = load_remote_replay(&r, "t1").await.unwrap();
        assert_eq!(rep.task.id, "t1");
        assert_eq!(rep.task.state, "completed");
        remote_srv.await.unwrap();
    }
}
