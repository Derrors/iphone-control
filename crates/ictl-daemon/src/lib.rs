//! 守护进程：唯一持有设备的进程。替代 toolkit 的 supervisor.sh + 重签定时器 + notify.sh。
//!
//! - 状态机（[`machine::DeviceState`]，docs/architecture.md §3）每 10 秒巡检一次（`supervise`），并经 `usbmuxd` `Listen` 事件流在 USB 插拔时立即唤醒（`watch`）
//! - usbmuxd 用系统的（macOS 自带，Linux 是 usbmuxd 包，插上手机时由 udev 拉起）
//! - 控制接口：Unix socket，每行一个 JSON（[`protocol`]），MCP 和 CLI 都通过它访问设备
//! - 并发模型见 [`core`]
//! - AI 任务（谁能在任务进行中操作手机）见 [`ictl_tasks`]

mod admission;
mod adopt;
pub(crate) mod afc;
pub(crate) mod annotate;
mod bg;
mod claim;
pub mod config;
pub mod core;
pub mod detached;
pub mod devices;
mod devtools;
pub mod doctor;
pub mod error;
pub mod eventlog;
mod forward;
mod hidmark;
pub mod lease;
pub mod machine;
mod mjpeg;
pub(crate) mod mode;
pub mod notify;
mod registry;
mod screen;
mod setup;
mod supervise;
mod switch;
mod tools;
mod watch;
mod watchdog;
mod wda_pkg;
mod web;
mod wifi;
/// Wi-Fi control needs iOS 17 or later (the CoreDevice tunnel), for `setup` to ask only then
pub use wifi::WIFI_MIN_IOS;

pub use ictl_protocol as protocol;
pub use ictl_protocol::{instance, maintenance};

use std::sync::Arc;
use std::time::Instant;

use anyhow::bail;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

pub use config::Config;
pub use core::{Daemon, Snapshot};

/// 一行请求的长度上限（正常不到 1KB；输入的文字也远小于这个）
const MAX_REQUEST_LINE: u64 = 1024 * 1024;

/// 运行守护进程直到收到 SIGTERM / SIGINT
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    cfg.check_instance()?;
    // a named instance's lifecycle lock (in the data root, where --purge doesn't reach), held for as long as it runs;
    // then its registration read again: `instance remove` holds the lock while it removes it
    let _named = match &cfg.instance {
        Some(name) => Some(instance_lock(&cfg.root, name, INSTANCE_WAIT).await?),
        None => None,
    };
    cfg.check_still_registered()?;
    cfg.prepare_dirs()?;
    let socket = cfg.socket.clone();
    ensure_socket_parent(&socket)?;
    // one daemon per socket, for as long as it runs: two started at once both found no one answering and bound in
    // turn, the second taking the socket from the first
    let _instance = single_instance(&socket, INSTANCE_WAIT).await?;
    // 已有守护进程在用这个 socket 就退出：两个守护进程会争 usbmuxd、WDA 和 HID
    if ictl_protocol::ipc::Stream::connect(&socket).await.is_ok() {
        bail!(
            "{}",
            ictl_l10n::trf!("已经有守护进程在运行（{}）", "A daemon is already running ({})", socket.display())
        );
    }
    #[cfg(unix)]
    if let Ok(metadata) = std::fs::symlink_metadata(&socket) {
        use std::os::unix::fs::FileTypeExt;
        if !metadata.file_type().is_socket() {
            bail!(
                "{}",
                ictl_l10n::trf!("套接字路径不是套接字：{}", "Socket path is not a socket: {}", socket.display())
            );
        }
        std::fs::remove_file(&socket)?;
    }
    #[cfg(windows)]
    let _ = std::fs::remove_file(&socket);
    // created 0600 from the start (the umask for the bind alone): set afterwards, others could connect in between
    #[cfg(unix)]
    let old = unsafe { libc::umask(0o077) };
    let bound = ictl_protocol::ipc::Listener::bind(&socket);
    #[cfg(unix)]
    unsafe {
        libc::umask(old)
    };
    let listener = bound?;
    {
        use ictl_fs::unixfs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    }
    // up again: clients that waited for the restart connect now ([`protocol::connect`])
    let _ = std::fs::remove_file(protocol::stopping_marker(&socket));
    // 处理设备的 future 不必是 Send（rustc 对泛型 async 的 Send 推断有局限，见 docs/architecture.md），全部跑在一个 LocalSet 里
    let local = tokio::task::LocalSet::new();
    let r = local.run_until(serve(cfg, listener)).await;
    let _ = std::fs::remove_file(&socket);
    r
}

/// How long a starting daemon waits for the one before it to let go of the socket (it may still be stopping)
const INSTANCE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The instance `name`'s lifecycle lock ([`instance::try_lock`]), waited for up to `wait` (another daemon of it may be
/// stopping, or `instance remove` at work)
async fn instance_lock(
    root: &std::path::Path,
    name: &str,
    wait: std::time::Duration,
) -> anyhow::Result<ictl_fs::FileLock> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(lock) = instance::try_lock(root, name)? {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "实例 {name} 已经有守护进程在运行（或正在被移除）",
                    "The instance {name} has a daemon running already (or is being removed)"
                )
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Ensures the socket's parent directory exists; creates it privately (`0700` on Unix, protected ACL on Windows)
/// when missing, while leaving an already-existing shared directory such as `/tmp` untouched.
fn ensure_socket_parent(socket: &std::path::Path) -> std::io::Result<()> {
    if let Some(dir) = socket.parent()
        && !dir.as_os_str().is_empty()
        && !dir.exists()
    {
        ictl_fs::ensure_private_dir(dir)?;
    }
    Ok(())
}

/// The lock beside `socket` (`ctl.lock`) a daemon holds for as long as it runs, if none does now: whoever holds it
/// knows no daemon serves that socket (`instance remove` deletes an instance only while holding it). Never waits
pub fn try_lifecycle_lock(socket: &std::path::Path) -> std::io::Result<Option<ictl_fs::FileLock>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    let file = match ictl_fs::unixfs::open_no_follow(&mut options, 0, &socket.with_extension("lock")) {
        Ok(f) => f,
        // never started: nothing runs there; the lock made now keeps one from starting meanwhile
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure_socket_parent(socket)?;
            ictl_fs::open_lock_file(&socket.with_extension("lock"), 0o600)?
        }
        Err(e) => return Err(e),
    };
    match ictl_fs::FileLock::try_lock_exclusive_file(file) {
        Ok(lock) => Ok(Some(lock)),
        Err((_, e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err((_, e)) => Err(e),
    }
}

/// The lock beside the socket (`ctl.lock`), held while the daemon runs; waits up to `wait` for another daemon that is
/// stopping, and gives up at once when one answers on the socket
async fn single_instance(socket: &std::path::Path, wait: std::time::Duration) -> anyhow::Result<ictl_fs::FileLock> {
    let path = socket.with_extension("lock");
    let mut file = ictl_fs::open_lock_file(&path, 0o600)?;
    let deadline = Instant::now() + wait;
    loop {
        match ictl_fs::FileLock::try_lock_exclusive_file(file) {
            Ok(lock) => return Ok(lock),
            Err((f, e)) if e.kind() == std::io::ErrorKind::WouldBlock => file = f,
            Err((_, e)) => return Err(anyhow::Error::new(e).context(path.display().to_string())),
        }
        let running =
            || ictl_l10n::trf!("已经有守护进程在运行（{}）", "A daemon is already running ({})", socket.display());
        if ictl_protocol::ipc::Stream::connect(socket).await.is_ok() || Instant::now() >= deadline {
            bail!("{}", running());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Initial delay before retrying a woken supervision round that couldn't acquire the device/latch
const RETRY_ROUND: std::time::Duration = std::time::Duration::from_millis(200);
/// Upper bound on retry backoff for consecutive skipped woken supervision rounds
const RETRY_ROUND_MAX: std::time::Duration = std::time::Duration::from_secs(1);
/// Idle timeout waiting for the next JSON request line on a non-streaming control connection
const CONN_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Write timeout flushing a single JSON response line on a control connection
const CONN_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Write timeout flushing a single JSON line on a streaming task connection (`TaskOpen`/`TaskEvents`)
const TASK_STREAM_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Clients served at once on the control socket; more wait in its queue
const MAX_CONNECTIONS: usize = 256;
/// Bounded grace window for in-flight control connections to finish writing their reply on SIGTERM/SIGINT
const SHUTDOWN_CONN_DRAIN: std::time::Duration = std::time::Duration::from_secs(3);

fn retry_round_delay(misses: u32) -> std::time::Duration {
    let shift = misses.saturating_sub(1).min(3);
    RETRY_ROUND.saturating_mul(1u32 << shift).min(RETRY_ROUND_MAX)
}

async fn serve(cfg: Config, listener: ictl_protocol::ipc::Listener) -> anyhow::Result<()> {
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(windows)]
    let mut term = protocol::ConsoleEnd::new()?;
    let state_path = cfg.state_file();
    let daemon = Daemon::try_new(cfg).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            ictl_l10n::trf!(
                "读取状态文件 {} 失败，拒绝启动以免覆盖已有状态：{e}",
                "Failed to read state file {}, refusing to start to avoid overwriting existing state: {e}",
                state_path.display()
            )
        )
    })?;
    daemon.log.log(ictl_l10n::log_tr!("守护进程启动", "Daemon started"));
    log_removed_env_notices(&daemon.log, &protocol::env::active_removed());
    let run_state = Arc::new(watchdog::RunState::new(daemon.cfg.run_state_file()));
    if let Some(incident) = run_state.on_startup(daemon.cfg.notify.any()) {
        report_abnormal_restart(&daemon, incident).await;
    }
    watchdog::spawn(daemon.heartbeat.clone(), daemon.log.clone(), run_state.clone());
    let watcher = watch::spawn(daemon.wake.clone(), daemon.mux_session.clone());
    // the daily Apple ID session check, led by one instance for all (`supervise::session`)
    let sessions = tokio::task::spawn_local(daemon.clone().lead_session_checks());
    // a task's question nobody answered: told like the daemon's other events (Bark, Telegram)
    daemon.bg.spawn_local_abort(tell_unanswered(Arc::downgrade(&daemon), daemon.tasks.unanswered()));

    let mut tick = tokio::time::interval(core::TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let shutdown = daemon.bg.token();
    // 每个连接一个任务；请求在任务里等设备锁，主循环本身从不阻塞，停止信号随时能处理
    let mut conns = JoinSet::new();
    // the round running, and whether it was asked for (`Daemon::wake`)
    let mut ticking: Option<(JoinHandle<bool>, bool)> = None;
    // a round asked for while one was still running: it starts once that one is done. One asked for that couldn't
    // run (a request held the device) is asked for again shortly (`retry`): a phone made ready in the background
    // waited 10 s for the next round when switching back to it
    let mut woken = false;
    let mut retry: Option<tokio::time::Instant> = None;
    let mut retry_misses: u32 = 0;
    loop {
        if woken && ticking.is_none() {
            woken = false;
            // this round is the one asked for: should it not run either, it asks again when it ends
            retry = None;
            ticking = Some((tokio::task::spawn_local(daemon.clone().tick()), true));
        }
        tokio::select! {
            biased;
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            // the round that runs ended: an asked-for one that couldn't take the device is asked for again
            r = async { (&mut ticking.as_mut().expect("guarded").0).await }, if ticking.is_some() => {
                let asked = ticking.take().is_some_and(|(_, asked)| asked);
                if let Err(ref e) = r
                    && e.is_panic()
                {
                    tracing::warn!("supervision tick panicked: {e}");
                }
                match r.unwrap_or(true) {
                    // a round that ran did what the one waiting to be retried would have
                    true => {
                        retry = None;
                        retry_misses = 0;
                    }
                    false if asked => {
                        retry_misses = retry_misses.saturating_add(1);
                        retry = Some(tokio::time::Instant::now() + retry_round_delay(retry_misses));
                    }
                    false => {}
                }
            }
            // the rounds before new clients: a stream of short connections mustn't starve the supervision (and the
            // watchdog's heartbeat it carries)
            _ = tick.tick() => {
                // 上一轮还没跑完（例如在重启 usbmuxd）就不叠加
                if ticking.is_none() {
                    ticking = Some((tokio::task::spawn_local(daemon.clone().tick()), false));
                }
            }
            () = daemon.wake.notified() => {
                woken = true;
                retry_misses = 0;
            }
            () = tokio::time::sleep_until(retry.unwrap_or_else(tokio::time::Instant::now)), if retry.is_some() => {
                retry = None;
                woken = true;
            }
            Some(res) = conns.join_next(), if !conns.is_empty() => {
                bg::log_join_error("control connection", res);
            }
            // at most MAX_CONNECTIONS clients at once: more wait in the socket's queue
            r = listener.accept(), if conns.len() < MAX_CONNECTIONS => match r {
                Ok((stream, _)) => {
                    conns.spawn_local(serve_conn(daemon.clone(), stream, shutdown.clone()));
                }
                Err(e) => {
                    tracing::warn!("{}", ictl_l10n::log_trf!("控制接口 accept 失败：{e}", "Accepting on the control socket failed: {e}"));
                    // 比如文件描述符用完：立刻重试只会空转
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            },
        }
    }
    // stopping: new clients are refused at once (instead of waiting in the queue for a reply that never comes), and
    // told by the marker that this is a restart, so they try again shortly ([`protocol::connect`])
    let _ = std::fs::write(protocol::stopping_marker(&daemon.cfg.socket), b"");
    drop(listener);
    let _ = std::fs::remove_file(&daemon.cfg.socket);
    // 先取消事件监听、周期检查和巡检，再关闭准入/取消后台任务/撤销流并给正在执行中的控制连接留一个短暂排空窗口，
    // 让已经收到请求的短连接尽量把 JSON 响应写完，再兜底中止剩余连接并停 HID 媒体流、runner、usbmuxd。
    // 自动解锁被打断时停用标记会留着（ictl-unlock），不会因此输错第二次
    watcher.abort();
    let _ = watcher.await;
    // a check under way keeps the leader's lock in its own thread until it ends
    sessions.abort();
    let _ = sessions.await;
    if let Some((t, _)) = ticking {
        t.abort();
        let _ = t.await;
    }
    let _ = daemon.gate.close_for_shutdown();
    daemon.bg.cancel();
    daemon.gate.revoke_streams();
    let _ = tokio::time::timeout(SHUTDOWN_CONN_DRAIN, async {
        while let Some(res) = conns.join_next().await {
            bg::log_join_error("control connection", res);
        }
    })
    .await;
    conns.abort_all();
    while let Some(res) = conns.join_next().await {
        bg::log_join_error("control connection", res);
    }
    daemon.shutdown().await;
    run_state.mark_clean_shutdown();
    Ok(())
}

async fn report_abnormal_restart(daemon: &Daemon, incident: watchdog::AbnormalRestart) {
    let pid = incident.previous_pid;
    let recent = incident.recent;
    let note = match incident.suppressed_by_cooldown {
        Some(n) => ictl_l10n::log_trf!(
            "；通知在冷却期内已跳过（累计抑制 {n} 次）",
            "; notification suppressed during cooldown ({n} suppressed so far)"
        ),
        None => String::new(),
    };
    let line = match incident.reason {
        notify::RestartReason::Watchdog { silent_secs } => ictl_l10n::log_trf!(
            "检测到上次守护进程（pid {pid}）因卡死 {silent_secs} 秒由看门狗退出并已重启（近 1 小时异常重启 {recent} 次）{note}",
            "Detected previous daemon (pid {pid}) exited by watchdog after {silent_secs} s with no progress and restarted ({recent} abnormal restart(s) in the last hour){note}"
        ),
        notify::RestartReason::Unexpected => ictl_l10n::log_trf!(
            "检测到上次守护进程（pid {pid}）未正常关闭（崩溃、被终止或断电）并已重启（近 1 小时异常重启 {recent} 次）{note}",
            "Detected previous daemon (pid {pid}) exited unexpectedly (crash, killed, or power loss) and restarted ({recent} abnormal restart(s) in the last hour){note}"
        ),
    };
    daemon.log.log(&line);
    if let Some(event) = incident.notify {
        let mut g = daemon.inner.lock().await;
        daemon.notify(&mut g, event);
    }
}

/// Notifies each question a task left unanswered ([`ictl_tasks::Tasks::unanswered`]) until the daemon goes
async fn tell_unanswered(
    daemon: std::sync::Weak<Daemon>,
    mut unanswered: tokio::sync::mpsc::UnboundedReceiver<ictl_tasks::Unanswered>,
) {
    while let Some(u) = unanswered.recv().await {
        let Some(d) = daemon.upgrade() else { return };
        let mut g = d.inner.lock().await;
        d.notify(&mut g, notify::Event::TaskWaiting { title: u.title, action: u.action });
    }
}

async fn serve_conn(daemon: Arc<Daemon>, stream: ictl_protocol::ipc::Stream, shutdown: CancellationToken) {
    serve_conn_with_timeouts(daemon, stream, shutdown, CONN_IDLE_TIMEOUT, CONN_WRITE_TIMEOUT).await;
}

async fn serve_conn_with_timeouts(
    daemon: Arc<Daemon>,
    stream: ictl_protocol::ipc::Stream,
    shutdown: CancellationToken,
    idle_timeout: std::time::Duration,
    write_timeout: std::time::Duration,
) {
    // the process on the other end: a task's agent may not control its task (`ictl_tasks::Tasks::handle`)
    #[cfg(unix)]
    let peer = stream.peer_cred().ok().and_then(|c| c.pid()).and_then(|p| u32::try_from(p).ok());
    #[cfg(windows)]
    let peer = stream.peer_pid();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    loop {
        let mut line = Vec::new();
        let read = {
            let mut limited = (&mut reader).take(MAX_REQUEST_LINE + 1);
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                r = tokio::time::timeout(idle_timeout, limited.read_until(b'\n', &mut line)) => match r {
                    Ok(r) => r,
                    Err(_) => break,
                },
            }
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let queued_at = Instant::now();
        let resp = if line.len() as u64 > MAX_REQUEST_LINE {
            protocol::Response::error(ictl_l10n::tr!("请求太长", "request too long"))
        } else {
            let parsed = parse_request(&line).map(|(r, cancel, mut ctx, lang)| {
                ctx.peer = peer;
                (r, cancel, ctx, lang)
            });
            // Status snapshots remain available throughout maintenance (including health probes).
            let needs_device = parsed.as_ref().is_ok_and(|(r, ..)| !matches!(r, protocol::Request::Daemon));
            let lease = needs_device.then(|| daemon.cfg.maintenance_shared()).transpose();
            match (parsed, lease) {
                (_, Err(e)) => protocol::Response::error(e.to_string()),
                // Streams until either side closes: the connection is the stream's from here on. The lease is only
                // checked when it opens (no stream starts during an update) and not held while it runs: a page
                // watching for hours would otherwise keep the updater from ever finding the host idle. An update
                // stops the daemon, which ends the stream; the viewer reconnects to the new one
                (Ok((protocol::Request::ScreenStream, _, ctx, lang)), Ok(lease)) => {
                    drop(lease);
                    ictl_l10n::scope(lang, daemon.screen_stream(reader, w, ctx.expect_udid, ctx.low_bandwidth)).await;
                    return;
                }
                // `wda-bridge`: one connection to WDA's port (`forward`)
                (Ok((protocol::Request::WdaForward { udid }, _, ctx, lang)), Ok(lease)) => {
                    drop(lease);
                    if ctx.task.is_some() {
                        let r = protocol::Response::error(ictl_l10n::tr!(
                            "AI 任务不能开 WDA 桥接",
                            "An AI task can't open a WDA bridge"
                        ));
                        let mut line = serde_json::to_string(&r).unwrap_or_default();
                        line.push('\n');
                        let _ = tokio::time::timeout(write_timeout, w.write_all(line.as_bytes())).await;
                        return;
                    }
                    ictl_l10n::scope(lang, daemon.wda_forward(reader, w, &udid)).await;
                    return;
                }
                // the same for WDA's MJPEG picture (iOS 17-26)
                (Ok((protocol::Request::MjpegStream, _, ctx, lang)), Ok(lease)) => {
                    drop(lease);
                    ictl_l10n::scope(lang, mjpeg::stream(&daemon, reader, w, ctx.expect_udid)).await;
                    return;
                }
                // also streams; an opened task's connection is its lease, so it isn't held against updates either
                (
                    Ok((
                        req @ (protocol::Request::TaskOpen { .. } | protocol::Request::TaskEvents { .. }),
                        _,
                        ctx,
                        lang,
                    )),
                    Ok(lease),
                ) => {
                    drop(lease);
                    ictl_l10n::scope(lang, task_stream(&daemon, reader, w, req, ctx.control_mode, peer, shutdown))
                        .await;
                    return;
                }
                // realtime screen annotations stream (`2E`): decoupled from maintenance lease like screen/task streams
                (Ok((protocol::Request::AnnotationEvents, _, _, lang)), Ok(lease)) => {
                    drop(lease);
                    ictl_l10n::scope(lang, annotation_stream(&daemon, reader, w, shutdown)).await;
                    return;
                }
                (Ok((req, false, ctx, lang)), Ok(_lease)) => {
                    let handling = daemon.handle(req, queued_at, ctx);
                    ictl_l10n::scope(lang, handling).await
                }
                (Ok((req, true, mut ctx, lang)), Ok(_lease)) => {
                    // 调用方断开（取消、超时）就告诉 handle：还在排队的话不再执行
                    let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
                    let mut gone_tx = Some(gone_tx);
                    ctx.gone = Some(gone_rx);
                    let handling = ictl_l10n::scope(lang, daemon.handle(req, queued_at, ctx));
                    tokio::pin!(handling);
                    let resp = loop {
                        tokio::select! {
                            r = &mut handling => break r,
                            () = wait_closed(&mut reader), if gone_tx.is_some() => {
                                let _ = gone_tx.take().map(|t| t.send(()));
                            }
                        }
                    };
                    if gone_tx.is_none() {
                        break;
                    }
                    resp
                }
                (Err(e), _) => {
                    protocol::Response::error(ictl_l10n::trf!("请求格式错误：{e}", "malformed request: {e}"))
                }
            }
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_default();
        out.push('\n');
        let wrote = tokio::time::timeout(write_timeout, w.write_all(out.as_bytes())).await;
        if !matches!(wrote, Ok(Ok(()))) || line.len() as u64 > MAX_REQUEST_LINE {
            break;
        }
    }
}

/// 解析一行请求，经 [`protocol::RequestEnvelope`] 统一解出请求体与扁平元数据。
/// No language (an older client) means Chinese, which is what those clients expect and parse
fn parse_request(line: &[u8]) -> serde_json::Result<(protocol::Request, bool, core::CallCtx, ictl_l10n::Lang)> {
    let env = protocol::RequestEnvelope::from_slice(line)?;
    if env.endpoint.is_some() && !core::checks_endpoint(&env.request) {
        return Err(<serde_json::Error as serde::de::Error>::custom("this request does not support on_endpoint"));
    }
    // checked with the device lock held; a request that never takes it would go on unchecked
    if env.meta.expect_app.is_some() && !core::checks_endpoint(&env.request) {
        return Err(<serde_json::Error as serde::de::Error>::custom("this request does not support expect_app"));
    }
    if let Some(expected_gen) = env.meta.expect_screen_gen {
        if expected_gen == 0 {
            return Err(<serde_json::Error as serde::de::Error>::custom("expect_screen_gen must be >= 1"));
        }
        if !core::checks_screen_gen(&env.request) {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "this request does not support expect_screen_gen",
            ));
        }
    }
    let lang = env.meta.resolved_lang();
    Ok((
        env.request,
        env.meta.cancel_on_close,
        core::CallCtx {
            gone: None,
            expect_udid: env.meta.expect_udid,
            expect_endpoint: env.endpoint,
            expect_view: env.meta.expect_view,
            expect_app: env.meta.expect_app,
            expect_screen_gen: env.meta.expect_screen_gen,
            control_mode: env.meta.control_mode,
            task: env.meta.task,
            task_step: env.meta.task_step,
            peer: None,
            background: env.meta.background,
            watched: env.meta.watched,
            low_bandwidth: env.meta.low_bandwidth,
        },
        lang,
    ))
}

/// A task being opened, counted while it is ([`core::Snapshot::task_opening`])
struct Opening<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Opening<'a> {
    fn new(n: &'a std::sync::atomic::AtomicUsize) -> Self {
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(n)
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

enum StreamSend {
    Sent,
    Disconnected,
    Shutdown,
}

async fn send_task_line<T: serde::Serialize>(
    w: &mut ictl_protocol::ipc::OwnedWriteHalf,
    v: &T,
    timeout: std::time::Duration,
    shutdown: &CancellationToken,
) -> StreamSend {
    if shutdown.is_cancelled() {
        return StreamSend::Shutdown;
    }
    let mut line = serde_json::to_string(v).unwrap_or_default();
    line.push('\n');
    tokio::select! {
        biased;
        () = shutdown.cancelled() => StreamSend::Shutdown,
        r = tokio::time::timeout(timeout, w.write_all(line.as_bytes())) => match r {
            Ok(Ok(())) => StreamSend::Sent,
            Ok(Err(_)) | Err(_) => StreamSend::Disconnected,
        },
    }
}

/// Serves [`protocol::Request::TaskOpen`] (the connection is the task's lease) or [`protocol::Request::TaskEvents`]:
/// one answer line, then the task's events, one JSON line each, until it ends or the client goes away
async fn task_stream(
    daemon: &Arc<Daemon>,
    reader: BufReader<ictl_protocol::ipc::OwnedReadHalf>,
    w: ictl_protocol::ipc::OwnedWriteHalf,
    req: protocol::Request,
    control_mode: Option<protocol::ControlMode>,
    peer: Option<u32>,
    shutdown: CancellationToken,
) {
    task_stream_with_timeout(daemon, reader, w, req, control_mode, peer, shutdown, TASK_STREAM_WRITE_TIMEOUT).await;
}

#[allow(clippy::too_many_arguments)]
async fn task_stream_with_timeout(
    daemon: &Arc<Daemon>,
    mut reader: BufReader<ictl_protocol::ipc::OwnedReadHalf>,
    mut w: ictl_protocol::ipc::OwnedWriteHalf,
    req: protocol::Request,
    control_mode: Option<protocol::ControlMode>,
    peer: Option<u32>,
    shutdown: CancellationToken,
    write_timeout: std::time::Duration,
) {
    // a task is opened with the selection latch held, from the check to the registration: a switch can't come in
    // between and leave it bound to the device of before (docs/dev/multi-instance-plan.md 4.1)
    let latch = matches!(req, protocol::Request::TaskOpen { .. }).then(|| daemon.lock_select_latch());
    // counted before the update intent is looked at, until the task is listed (or refused): an update that wrote
    // the intent waits for none being counted, then finds every task there is
    let opening = matches!(req, protocol::Request::TaskOpen { .. }).then(|| Opening::new(&daemon.task_opening));
    let held = match latch {
        Some(l) => Some(l.await),
        None => None,
    };
    // the bridges to WDA end before a task is registered: what goes through them is out of its reach
    let bridges_closed = held.is_none() || daemon.forwards.end_all().await;
    let found = match req {
        protocol::Request::TaskOpen { .. } if !bridges_closed => Err(ictl_l10n::tr!(
            "WDA 桥接没有关掉，没有开任务；停掉 wda-bridge 再试",
            "A WDA bridge didn't close, so no task was opened; stop wda-bridge and try again"
        )
        .into()),
        protocol::Request::TaskOpen { .. } if daemon.gate.check_open().is_err() => Err(admission::switching().into()),
        protocol::Request::TaskOpen { .. } if daemon.cfg.update_intent().exists() => Err(ictl_l10n::tr!(
            "正在准备升级，现在不开新任务；升级完再试",
            "An update is being prepared, so no new task is opened now; try again after it"
        )
        .into()),
        protocol::Request::TaskOpen { title, owner, apps, mode, udid } => {
            let mode = crate::mode::effective_mode(mode, control_mode);
            let latch = held.as_ref().expect("TaskOpen holds select_latch");
            let want = udid.as_deref().map(str::trim).filter(|u| !u.is_empty());
            // a page may start the task for the phone it shows; a switch that won the race must be refused,
            // not silently bind the task to another device. When no device is controlled at all, fall through
            // to the normal NoControlledDevice error instead of reporting an empty target UDID.
            let check_device = |current: Option<&str>| -> crate::error::Result<()> {
                if let (Some(want), Some(have)) = (want, current)
                    && !have.eq_ignore_ascii_case(want)
                {
                    return Err(ictl_l10n::trf!(
                        "设备已切换成 {have}，不是选中时看的 {want}；任务没有开始，刷新页面再开",
                        "The phone is now {have}, not the one you selected ({want}); the task didn't start — refresh and start again"
                    )
                    .into());
                }
                Ok(())
            };
            match check_device(daemon.controlled_udid().as_deref()) {
                Err(m) => Err(m),
                Ok(()) => match daemon.resolve_scope(latch, &apps).await {
                    Err(m) => Err(m),
                    Ok(apps) => {
                        let current = daemon.controlled_udid();
                        match check_device(current.as_deref()) {
                            Err(m) => Err(m),
                            Ok(()) => daemon
                                .tasks
                                .open_with_mode(&title, &owner, current.as_deref(), apps, peer, mode)
                                .map(|(t, token)| {
                                    daemon.log.log(&ictl_l10n::log_trf!(
                                        "开始任务 {}（{owner}，模式 {}）：{title}",
                                        "Task {} started ({owner}, mode {}): {title}",
                                        t.id(),
                                        mode
                                    ));
                                    let opened = protocol::TaskOpened { id: t.id().to_owned(), token };
                                    (t, Some(opened))
                                })
                                .map_err(crate::error::Error::from),
                        }
                    }
                },
            }
        }
        protocol::Request::TaskEvents { id } => daemon
            .tasks
            .get(&id)
            .map(|t| (t, None))
            .ok_or_else(|| ictl_l10n::tr!("没有这个任务", "No such task").into()),
        _ => Err("not a task stream".into()),
    };
    // registered (or refused): the latch isn't held while the task runs
    drop(held);
    drop(opening);
    let (task, opened) = match found {
        Ok(f) => f,
        Err(m) => {
            let _ = send_task_line(&mut w, &protocol::Response::error(m), write_timeout, &shutdown).await;
            return;
        }
    };
    let lease = opened.is_some();
    let first = match &opened {
        Some(o) => serde_json::to_string(o).unwrap_or_default(),
        None => "streaming".into(),
    };
    let sub = task.subscribe().await;
    let mut ok = match send_task_line(&mut w, &protocol::Response::text(first), write_timeout, &shutdown).await {
        StreamSend::Sent => true,
        StreamSend::Disconnected => false,
        StreamSend::Shutdown => return,
    };
    if ok {
        for (_, e) in &sub.events {
            match send_task_line(&mut w, e, write_timeout, &shutdown).await {
                StreamSend::Sent => {}
                StreamSend::Disconnected => {
                    ok = false;
                    break;
                }
                StreamSend::Shutdown => return,
            }
        }
    }
    // Highest sequence number already covered by the initial snapshot (or sent live): deduplicates any overlap with
    // `rx` and lets a lagged reader catch up by sequence number even after the task log hit its cap.
    let mut last_seq = sub.snap_seq;
    let mut rx = sub.rx;
    if ok && !sub.ended {
        loop {
            tokio::select! {
                biased;
                // Daemon is stopping: exit cleanly without marking the task abandoned, so restart recovery records
                // it as `interrupted` by daemon restart rather than opener disconnect.
                () = shutdown.cancelled() => return,
                e = rx.recv() => match e {
                    Ok((seq, e)) => {
                        if seq <= last_seq {
                            continue;
                        }
                        last_seq = seq;
                        let done = e.event == "done";
                        match send_task_line(&mut w, &e, write_timeout, &shutdown).await {
                            StreamSend::Sent => {}
                            StreamSend::Disconnected => break,
                            StreamSend::Shutdown => return,
                        }
                        if done {
                            return;
                        }
                    }
                    // fell behind and missed some, maybe `done` (then nothing more would come, and the connection would
                    // stay open for good): re-read the log asynchronously and replay everything past `last_seq`
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let again = task.subscribe().await;
                        for (seq, e) in &again.events {
                            if *seq <= last_seq {
                                continue;
                            }
                            last_seq = *seq;
                            match send_task_line(&mut w, e, write_timeout, &shutdown).await {
                                StreamSend::Sent => {}
                                StreamSend::Disconnected => {
                                    ok = false;
                                    break;
                                }
                                StreamSend::Shutdown => return,
                            }
                        }
                        last_seq = last_seq.max(again.snap_seq);
                        rx = again.rx;
                        if !ok {
                            break;
                        }
                        if again.ended {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                () = wait_closed(&mut reader) => break,
            }
        }
    }
    // the opener went away before the task ended (never abandon if the daemon itself is shutting down)
    if lease && task.is_active() && !shutdown.is_cancelled() {
        task.abandon();
        daemon.log.log(&ictl_l10n::log_trf!(
            "任务 {} 的发起方断开，任务中断",
            "The opener of task {} went away; the task was interrupted",
            task.id()
        ));
    }
}

/// Serves [`protocol::Request::AnnotationEvents`]: sends a single `Response::Text("streaming")` line, replays any
/// unexpired active annotations in the hub snapshot, and then forwards live [`protocol::AnnotationEvent`] lines in
/// `< 5 ms` until the client disconnects or the daemon shuts down.
async fn annotation_stream(
    daemon: &Arc<Daemon>,
    mut reader: BufReader<ictl_protocol::ipc::OwnedReadHalf>,
    mut w: ictl_protocol::ipc::OwnedWriteHalf,
    shutdown: CancellationToken,
) {
    let write_timeout = TASK_STREAM_WRITE_TIMEOUT;
    let (snapshot, mut rx) = daemon.annotations.subscribe();
    if !matches!(
        send_task_line(&mut w, &protocol::Response::text("streaming"), write_timeout, &shutdown).await,
        StreamSend::Sent
    ) {
        return;
    }
    let mut last_id = 0u64;
    for ev in &snapshot {
        last_id = last_id.max(ev.id);
        if !matches!(send_task_line(&mut w, ev, write_timeout, &shutdown).await, StreamSend::Sent) {
            return;
        }
    }
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            r = rx.recv() => match r {
                Ok(ev) => {
                    if ev.id <= last_id {
                        continue;
                    }
                    last_id = ev.id;
                    if !matches!(send_task_line(&mut w, &ev, write_timeout, &shutdown).await, StreamSend::Sent) {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let (again, next_rx) = daemon.annotations.subscribe();
                    for ev in &again {
                        if ev.id <= last_id {
                            continue;
                        }
                        last_id = ev.id;
                        if !matches!(send_task_line(&mut w, ev, write_timeout, &shutdown).await, StreamSend::Sent) {
                            return;
                        }
                    }
                    rx = next_rx;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            () = wait_closed(&mut reader) => return,
        }
    }
}

/// Log gentle startup notices when removed environment variables are still set to non-empty values.
fn log_removed_env_notices(log: &eventlog::EventLog, removed: &[&protocol::env::RemovedVar]) {
    for v in removed {
        let msg = ictl_l10n::in_own_lang(|| {
            ictl_l10n::trf!(
                "忽略已移除的配置项 {}（{}），可从 ~/.config/iphone-control/env 或环境中移除",
                "Ignoring removed setting {} ({}); you can remove it from ~/.config/iphone-control/env or your environment",
                v.name,
                v.reason()
            )
        });
        log.log(&msg);
    }
}

/// 等到调用方关掉连接（读到 EOF 或出错）。带 cancel_on_close 的客户端一个连接只发一个请求，之后不会再写
async fn wait_closed<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) {
    let mut buf = [0u8; 64];
    while let Ok(n) = reader.read(&mut buf).await
        && n > 0
    {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole way through the socket: a task opened by a client holds the phone until its connection closes
    /// `PinCurrent` reaches the daemon whole over its socket: its device isn't `expect_udid`, which every request's
    /// options take off before the request is read (docs/dev/multi-instance-plan.md 4.4)
    #[tokio::test]
    async fn pin_current_keeps_its_device_over_the_socket() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("pin-socket");
                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });
                let req = protocol::Request::PinCurrent {
                    udid: "00008150-000C".into(),
                    expect_token: d.selection_token(),
                };
                let line = serde_json::to_string(&req).unwrap();
                assert!(line.contains(r#""udid":"00008150-000C""#) && !line.contains("expect_udid"), "{line}");
                let r = protocol::call(&socket, &req, None).await.unwrap();
                // read whole: refused for the device (none controlled here), not for a field gone missing
                assert!(
                    matches!(&r, protocol::Response::Error { message, .. } if message.contains("00008150-000C") && !message.contains("missing field")),
                    "{r:?}"
                );
            })
            .await;
    }

    /// While an update is being prepared (its intent written) no task is opened; the count of tasks being opened is
    /// back to none either way, and once the intent goes a task opens again (docs/dev/multi-instance-plan.md 5.3)
    #[tokio::test]
    async fn no_task_opens_while_an_update_is_prepared() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("update-intent");
                d.fake_controlled("00008150-000B");
                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });
                std::fs::write(d.cfg.update_intent(), b"9.9.9").unwrap();
                let Err(e) = protocol::open_task(&socket, "看看设置", "test", &[]).await else { panic!("opened") };
                assert!(e.contains("升级") || e.contains("update"), "{e}");
                assert_eq!(d.task_opening.load(std::sync::atomic::Ordering::SeqCst), 0);
                std::fs::remove_file(d.cfg.update_intent()).unwrap();
                let (_opened, _events) = protocol::open_task(&socket, "看看设置", "test", &[]).await.unwrap();
                assert_eq!(d.task_opening.load(std::sync::atomic::Ordering::SeqCst), 0, "listed: no longer counted");
                drop(_events);
            })
            .await;
    }

    #[tokio::test]
    async fn an_opened_task_holds_the_phone_until_its_lease_goes() {
        use protocol::{Request, Response};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("lease");
                d.fake_controlled("00008150-000A");
                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });
                let (opened, mut events) = protocol::open_task(&socket, "看看设置", "test", &[]).await.unwrap();
                assert_eq!(events.next().await.unwrap().event, "task");
                assert!(protocol::open_task(&socket, "又一个", "test", &[]).await.is_err(), "one at a time");

                let tap = Request::Tap { x: 1.0, y: 2.0, count: 1 };
                let r = protocol::call(&socket, &tap, None).await.unwrap();
                assert!(matches!(&r, Response::Error { message, .. } if message.contains(&opened.id)), "{r:?}");
                // the task's own request gets past the task (and then finds no phone in this test)
                let r = protocol::as_task(Some(opened.token.clone()), None, protocol::call(&socket, &tap, None))
                    .await
                    .unwrap();
                assert!(matches!(&r, Response::Error { message, .. } if !message.contains(&opened.id)), "{r:?}");
                let step = Request::TaskStep {
                    tool: "iphone_tap".into(),
                    args: serde_json::json!({"x": 1, "y": 2}),
                    steer: false,
                };
                let r = protocol::as_task(Some(opened.token.clone()), None, protocol::call(&socket, &step, None))
                    .await
                    .unwrap();
                assert_eq!(r, Response::text("2"), "step 1 was the tap above, recorded on its own");

                let mut follower = protocol::task_events(&socket, &opened.id).await.unwrap();
                drop(events);
                let mut last = None;
                while let Some(e) = follower.next().await {
                    last = Some(e);
                }
                let last = last.unwrap();
                assert_eq!((last.event.as_str(), last.data["outcome"].as_str()), ("done", Some("abandoned")));
                let list = protocol::task_list(&socket).await.unwrap();
                assert_eq!(list.last().unwrap().state, "abandoned");
                let r = protocol::call(&socket, &tap, None).await.unwrap();
                assert!(matches!(&r, Response::Error { message, .. } if !message.contains(&opened.id)), "free again");

                // a scope is resolved when the task opens: bundle IDs as they are, names need the phone's app list
                // (the tap above published a snapshot without the pretend device)
                d.fake_controlled("00008150-000A");
                let prefs = vec!["com.apple.Preferences".to_owned()];
                let (scoped, _lease) = protocol::open_task(&socket, "改设置", "test", &prefs).await.unwrap();
                let list = protocol::task_list(&socket).await.unwrap();
                let info = list.iter().find(|t| t.id == scoped.id).unwrap();
                assert_eq!(info.apps, prefs);
                drop(_lease);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let named = vec!["没有这个 App".to_owned()];
                assert!(protocol::open_task(&socket, "改设置", "test", &named).await.is_err());
            })
            .await;
    }

    /// A follower that falls behind (its socket full while thousands of events go by) still gets every event and
    /// `done`: before, the missed `done` left it open for good
    #[tokio::test]
    async fn a_follower_that_fell_behind_catches_up_and_ends() {
        use tokio::io::AsyncBufReadExt;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("lagged");
                let (t, _) = d.tasks.open("x", "test", Some("phone"), Vec::new(), None).unwrap();
                let (ours, theirs) = ictl_protocol::ipc::Stream::pair().unwrap();
                let (r, w) = ours.into_split();
                let (daemon, id) = (d.clone(), t.id().to_owned());
                let follow = tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    task_stream(
                        &daemon,
                        BufReader::new(r),
                        w,
                        protocol::Request::TaskEvents { id },
                        None,
                        None,
                        shutdown,
                    )
                    .await
                });
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                // more than the channel holds, while nobody reads the socket
                for _ in 0..3000 {
                    t.control_as_user("pause").unwrap();
                    t.control_as_user("resume").unwrap();
                }
                t.end(ictl_tasks::End::Cancelled, "stopped");
                let mut lines = tokio::io::BufReader::new(theirs).lines();
                let mut got = Vec::new();
                while let Ok(Ok(Some(l))) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await
                {
                    got.push(l);
                }
                tokio::time::timeout(std::time::Duration::from_secs(5), follow)
                    .await
                    .expect("the stream ended")
                    .unwrap();
                let sub = t.subscribe().await;
                assert_eq!(got.len(), 1 + sub.events.len(), "the answer line, then every event once");
                assert!(got.last().unwrap().contains("\"done\""), "{}", got.last().unwrap());
            })
            .await;
    }

    /// Even when a task's log hits its cap and a slow follower lags past the broadcast buffer after already receiving
    /// live events beyond the persisted prefix, the follower still receives `done` (never skipped by length) and ends.
    #[tokio::test]
    async fn a_capped_lagged_follower_still_receives_done_and_ends() {
        use tokio::io::AsyncBufReadExt;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("lagged-capped");
                let (t, _) = d.tasks.open("x", "test", Some("phone"), Vec::new(), None).unwrap();
                t.set_log_limits(20, 16 * 1024 * 1024);
                let (ours, theirs) = ictl_protocol::ipc::Stream::pair().unwrap();
                let (r, w) = ours.into_split();
                let (daemon, id) = (d.clone(), t.id().to_owned());
                let follow = tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    task_stream(
                        &daemon,
                        BufReader::new(r),
                        w,
                        protocol::Request::TaskEvents { id },
                        None,
                        None,
                        shutdown,
                    )
                    .await
                });
                let mut lines = tokio::io::BufReader::new(theirs).lines();
                // Read the initial answer + `task` event + enough live events to move `last_seq` well past the cap.
                let mut got = Vec::new();
                got.push(lines.next_line().await.unwrap().unwrap());
                got.push(lines.next_line().await.unwrap().unwrap());
                for _ in 0..15 {
                    t.control_as_user("pause").unwrap();
                    t.control_as_user("resume").unwrap();
                }
                // 15 * 4 = 60 live events (> cap 20): read them so last_seq > 20 before lagging.
                for _ in 0..60 {
                    let l = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    got.push(l);
                }
                // Now stop reading while emitting > broadcast capacity (4096) events and ending the task.
                for _ in 0..1500 {
                    t.control_as_user("pause").unwrap();
                    t.control_as_user("resume").unwrap();
                }
                t.end(ictl_tasks::End::Cancelled, "stopped");
                while let Ok(Ok(Some(l))) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await
                {
                    got.push(l);
                }
                tokio::time::timeout(std::time::Duration::from_secs(5), follow)
                    .await
                    .expect("the stream ended")
                    .unwrap();
                let done_count = got.iter().filter(|l| l.contains("\"event\":\"done\"")).count();
                assert_eq!(done_count, 1, "done must arrive exactly once even after cap + lag");
                assert!(got.last().unwrap().contains("\"done\""), "{}", got.last().unwrap());
                // Persisted log stayed capped to 20 ordinary events + terminal `done`.
                let sub = t.subscribe().await;
                assert!(sub.ended);
                assert_eq!(sub.events.len(), 21, "20 events up to cap + mandatory done");
                assert_eq!(sub.events.last().unwrap().1.event, "done");
                // Restart recovery reads the capped file and sees `cancelled`, not `interrupted`.
                let reloaded = ictl_tasks::Tasks::load(Some(d.path().join("tasks")));
                let info = reloaded.infos().into_iter().find(|i| i.id == t.id()).unwrap();
                assert_eq!(info.state, "cancelled");
                reloaded.shutdown();
                drop(reloaded);
            })
            .await;
    }

    /// One daemon per socket: a second is refused while the first holds the lock, and gets it once that one is gone
    #[tokio::test]
    async fn only_one_daemon_holds_a_socket() {
        let tmp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = tmp.path().join("ctl.sock");
        let first = single_instance(&socket, std::time::Duration::ZERO).await.unwrap();
        let e = single_instance(&socket, std::time::Duration::from_millis(300)).await.unwrap_err();
        assert!(e.to_string().contains("running") || e.to_string().contains("运行"), "{e}");
        drop(first);
        assert!(single_instance(&socket, std::time::Duration::ZERO).await.is_ok(), "free again");
    }

    #[test]
    fn a_guarded_action_keeps_its_endpoint_and_cannot_wrap_a_stream_or_omit_the_id() {
        let (_, _, ctx, _) = parse_request(
            br#"{"op":"on_endpoint","endpoint":"boot:5","request":{"op":"tap","x":1,"y":1},"expect_udid":"AB"}"#,
        )
        .unwrap();
        assert_eq!(ctx.expect_endpoint.as_deref(), Some("boot:5"));
        assert_eq!(ctx.expect_udid.as_deref(), Some("AB"));
        assert!(parse_request(br#"{"op":"on_endpoint","request":{"op":"tap","x":1,"y":1}}"#).is_err());
        assert!(
            parse_request(br#"{"op":"on_endpoint","endpoint":"boot:5","request":{"op":"screen_stream"}}"#).is_err()
        );
    }

    #[test]
    fn an_expected_app_is_refused_where_nothing_would_check_it() {
        let (_, _, ctx, _) =
            parse_request(br#"{"op":"tap","x":1,"y":1,"expect_app":"com.apple.Preferences"}"#).unwrap();
        assert_eq!(ctx.expect_app.as_deref(), Some("com.apple.Preferences"));
        for op in
            [r#""op":"doctor""#, r#""op":"uninstall_app","app":"x""#, r#""op":"daemon""#, r#""op":"screen_stream""#]
        {
            assert!(parse_request(format!("{{{op}}}").as_bytes()).is_ok(), "{op}");
            let guarded = format!(r#"{{{op},"expect_app":"com.apple.Preferences"}}"#);
            assert!(parse_request(guarded.as_bytes()).is_err(), "{op}");
        }
    }

    #[test]
    fn expect_screen_gen_is_validated_and_refused_on_unsupported_ops() {
        // Supported: Device lane + Web/Install/Apart lanes via ScreenGuarded or flat wire key.
        let (_, _, ctx, _) = parse_request(
            br#"{"op":"screen_guarded","endpoint":"boot:5","screen_gen":4,"request":{"op":"tap","x":1,"y":2}}"#,
        )
        .unwrap();
        assert_eq!(ctx.expect_endpoint.as_deref(), Some("boot:5"));
        assert_eq!(ctx.expect_screen_gen, Some(4));

        for supported in [
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"status"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"uninstall_app","app":"com.example.app"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"install_app","path":"/tmp/a.ipa"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"web_eval","target":"","expression":"1+1","timeout_ms":1000}}"#,
            r#"{"op":"tap","x":1,"y":2,"expect_screen_gen":3}"#,
        ] {
            let (_, _, ctx, _) = parse_request(supported.as_bytes()).unwrap_or_else(|e| panic!("{supported}: {e}"));
            assert!(ctx.expect_screen_gen.is_some(), "{supported}");
        }

        // Zero screen_gen and unsupported lanes (Snapshot/Select/Setup/Doctor/Resign/Streams/UnlockReset) must fail.
        for bad in [
            r#"{"op":"screen_guarded","screen_gen":0,"request":{"op":"tap","x":1,"y":2}}"#,
            r#"{"op":"tap","x":1,"y":2,"expect_screen_gen":0}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"daemon"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"doctor"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"select_device","device":"auto"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"screen_stream"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"mjpeg_stream"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"unlock_reset"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"task_list"}}"#,
            r#"{"op":"screen_guarded","screen_gen":2,"request":{"op":"resign","force":false}}"#,
        ] {
            assert!(parse_request(bad.as_bytes()).is_err(), "must reject {bad}");
        }
    }

    /// `Resign` names its device with the top-level `expect_udid` every request has (taken off before the request is
    /// read, so a field of its own would always be empty): another device being controlled refuses it before anything
    /// is registered or signed (docs/dev/multi-instance-plan.md 4.5)
    #[tokio::test]
    async fn a_resign_for_another_device_is_refused_before_signing() {
        let d = core::tests::test_daemon("resign-expect");
        let usb = ictl_device::UsbDevice { udid: "00008130-00000000000000AA".into(), device_id: 1 };
        d.inner.lock().await.conn.set_device_for_test(Some(ictl_device::Device::from_usb(&usb)));
        let (req, _, ctx, _) =
            parse_request(br#"{"op":"resign","force":true,"expect_udid":"00008020-00000000000000BB"}"#).unwrap();
        assert_eq!(req, protocol::Request::Resign { force: true });
        let r = d.handle(req, std::time::Instant::now(), ctx).await;
        assert!(
            matches!(&r, protocol::Response::Error { message, .. } if message.contains("00008020-00000000000000BB")),
            "{r:?}"
        );
        assert!(!d.is_resigning(), "never started");
        d.log.flush();
        let log = std::fs::read_to_string(d.path().join("logs/daemon.log")).unwrap_or_default();
        assert!(!log.contains("开始重签") && !log.contains("Re-signing started"), "{log}");
    }

    #[test]
    fn request_options_are_taken_out_before_parsing() {
        use ictl_l10n::Lang;
        let (req, cancel, expect, lang) = parse_request(
            br#"{"op":"tap","x":1.0,"y":2.0,"cancel_on_close":true,"expect_udid":"U1","expect_view":"V1","lang":"en"}"#,
        )
        .unwrap();
        assert_eq!(req, protocol::Request::Tap { x: 1.0, y: 2.0, count: 1 });
        assert!(cancel);
        assert_eq!(expect.expect_udid.as_deref(), Some("U1"));
        assert_eq!(expect.expect_view.as_deref(), Some("V1"));
        assert_eq!(lang, Lang::En);
        // 旧版本客户端：没有这几个键；没说语言就是中文（它们按中文的固定写法认结果）
        let (_, cancel, expect, lang) = parse_request(br#"{"op":"status"}"#).unwrap();
        assert!(!cancel && expect.expect_udid.is_none() && expect.task.is_none() && expect.task_step.is_none());
        let (_, _, ctx, _) = parse_request(br#"{"op":"tap","x":1.0,"y":2.0,"task":"T","task_step":3}"#).unwrap();
        assert_eq!((ctx.task.as_deref(), ctx.task_step), (Some("T"), Some(3)));
        assert!(!ctx.watched && !ctx.background);
        let (req, _, ctx, _) = parse_request(br#"{"op":"press_button","button":"home","watched":true}"#).unwrap();
        assert_eq!(req, protocol::Request::PressButton { button: "home".into() });
        assert!(ctx.watched && !ctx.background && !ctx.low_bandwidth);
        let (req, _, ctx, _) = parse_request(br#"{"op":"screen_stream","low_bandwidth":true}"#).unwrap();
        assert_eq!(req, protocol::Request::ScreenStream);
        assert!(ctx.low_bandwidth);
        assert_eq!(lang, Lang::Zh);
        let (_, _, _, lang) = parse_request(br#"{"op":"status","lang":"klingon"}"#).unwrap();
        assert_eq!(lang, Lang::Zh);
        let (_, _, _, lang) = parse_request(br#"{"op":"status","lang":null}"#).unwrap();
        assert_eq!(lang, Lang::Zh);
        assert!(parse_request(b"{").is_err());
        // Wrong-type metadata must be rejected rather than silently dropped (e.g. escaping task scope).
        assert!(parse_request(br#"{"op":"status","task":123}"#).is_err());
        assert!(parse_request(br#"{"op":"status","task_step":"abc"}"#).is_err());
        assert!(parse_request(br#"{"op":"bogus","endpoint":"boot:5","request":{"op":"tap","x":1,"y":1}}"#).is_err());
    }

    #[test]
    fn parse_request_decodes_all_ipc_golden_fixtures() {
        use ictl_l10n::Lang;
        #[derive(serde::Deserialize)]
        struct GoldenFile {
            client_wire: Vec<GoldenCase>,
            legacy_and_external_wire: Vec<GoldenCase>,
        }
        #[derive(serde::Deserialize)]
        struct GoldenCase {
            name: String,
            wire: String,
        }
        let golden: GoldenFile =
            serde_json::from_str(include_str!("../../ictl-protocol/testdata/ipc_envelope_golden.json")).unwrap();
        assert_eq!(golden.client_wire.len(), 22);
        assert_eq!(golden.legacy_and_external_wire.len(), 10);

        let mut by_name = std::collections::HashMap::new();
        for c in golden.client_wire.iter().chain(golden.legacy_and_external_wire.iter()) {
            let parsed = parse_request(c.wire.as_bytes())
                .unwrap_or_else(|e| panic!("golden `{}` failed to parse: {e}\nwire={}", c.name, c.wire));
            by_name.insert(c.name.as_str(), parsed);
        }

        // Spot-check key invariants across client_wire, legacy, and verbatim `tests/device/tasks.py` fixtures.
        let (req, cancel, ctx, lang) = &by_name["exchange_on_endpoint_tap_full_zh"];
        assert_eq!(*req, protocol::Request::Tap { x: 1.0, y: 2.0, count: 1 });
        assert!(*cancel);
        assert_eq!(ctx.expect_endpoint.as_deref(), Some("boot:5"));
        assert_eq!(ctx.expect_udid.as_deref(), Some("00008130-00000000000000AA"));
        assert_eq!(ctx.expect_view.as_deref(), Some("v:1"));
        assert_eq!(ctx.task.as_deref(), Some("tok-3"));
        assert_eq!(ctx.task_step, Some(42));
        assert!(ctx.watched && !ctx.background && !ctx.low_bandwidth);
        assert_eq!(*lang, Lang::Zh);

        let (req, cancel, ctx, lang) = &by_name["open_screen_stream_low_bandwidth_en"];
        assert_eq!(*req, protocol::Request::ScreenStream);
        assert!(!*cancel && ctx.low_bandwidth && !ctx.watched && !ctx.background);
        assert_eq!(ctx.expect_udid.as_deref(), Some("00008130-00000000000000AA"));
        assert_eq!(*lang, Lang::En);

        let (req, cancel, ctx, lang) = &by_name["legacy_status_no_lang"];
        assert_eq!(*req, protocol::Request::Status);
        assert!(!*cancel && ctx.expect_udid.is_none() && ctx.task.is_none());
        assert_eq!(*lang, Lang::Zh);

        let (req, cancel, ctx, lang) = &by_name["tasks_py_task_finish_with_task"];
        assert_eq!(*req, protocol::Request::TaskFinish { ok: true, summary: "device test".into() });
        assert!(!*cancel);
        assert_eq!(ctx.task.as_deref(), Some("tok-py"));
        assert_eq!(*lang, Lang::Zh);

        let (req, cancel, ctx, lang) = &by_name["tasks_py_task_open"];
        assert_eq!(
            *req,
            protocol::Request::TaskOpen {
                title: "演示".into(),
                owner: "device-test".into(),
                apps: vec!["com.apple.Preferences".into()],
                mode: protocol::ControlMode::Drive,
                udid: None,
            }
        );
        assert!(!*cancel && ctx.task.is_none() && *lang == Lang::Zh);
    }

    /// End-to-end abnormal restart reporting: detects unexpected exit and watchdog exit across daemon restarts,
    /// writes every incident to `daemon.log`, dispatches a notification once per cooldown, and suppresses storm repeats.
    #[tokio::test]
    async fn abnormal_restart_reports_to_log_and_throttles_notifications_across_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let make_daemon = || crate::core::tests::ShutdownGuard::new(Daemon::new(Config::for_test(&dir)));
        let d1 = make_daemon();
        let state_file = d1.cfg.run_state_file();
        let base = 1_000_000u64;

        // First start is clean and writes the live marker.
        let rs1 = watchdog::RunState::new(state_file.clone());
        assert!(rs1.on_startup_at(base, 1001, true).is_none());

        // Daemon 1 vanishes without clean shutdown -> Daemon 2 starts and reports + notifies once.
        let rs2 = watchdog::RunState::new(state_file.clone());
        let inc1 = rs2.on_startup_at(base + 10, 1002, true).expect("unexpected exit detected");
        report_abnormal_restart(&d1, inc1).await;
        assert!(d1.inner.lock().await.upkeep.dedup.was_sent("daemon"));

        // Daemon 2 also crashes 5 s later -> Daemon 3 logs suppression and does not emit a second notification.
        let d2 = make_daemon();
        let rs3 = watchdog::RunState::new(state_file.clone());
        let inc2 = rs3.on_startup_at(base + 15, 1003, true).expect("storm crash detected");
        assert_eq!(inc2.suppressed_by_cooldown, Some(1));
        assert!(inc2.notify.is_none());
        report_abnormal_restart(&d2, inc2).await;
        assert!(!d2.inner.lock().await.upkeep.dedup.was_sent("daemon"));

        // Watchdog triggers after cooldown expires -> Daemon 4 logs watchdog cause and dispatches summary alert.
        let after_cd = base + 10 + watchdog::ALERT_COOLDOWN.as_secs();
        assert!(rs3.mark_watchdog_exit_at(1003, 605, after_cd - 2));
        let d3 = make_daemon();
        let rs4 = watchdog::RunState::new(state_file);
        let inc3 = rs4.on_startup_at(after_cd, 1004, true).expect("watchdog exit detected");
        assert_eq!(inc3.reason, notify::RestartReason::Watchdog { silent_secs: 605 });
        assert_eq!(
            inc3.notify,
            Some(notify::Event::DaemonRestarted {
                reason: notify::RestartReason::Watchdog { silent_secs: 605 },
                recent: 3,
                suppressed: 1,
            })
        );
        report_abnormal_restart(&d3, inc3).await;
        assert!(d3.inner.lock().await.upkeep.dedup.was_sent("daemon"));
        d1.log.flush();
        d2.log.flush();
        d3.log.flush();

        let log_text = std::fs::read_to_string(dir.join("logs/daemon.log")).unwrap();
        assert!(log_text.contains("1001") && log_text.contains("605"), "{log_text}");
        assert!(log_text.contains("抑制 1") || log_text.contains("1 suppressed"), "{log_text}");
        let notify_lines = log_text.lines().filter(|l| l.contains("通知：") || l.contains("Notification:")).count();
        assert_eq!(notify_lines, 2, "only the first crash and the post-cooldown watchdog summary notify:\n{log_text}");
    }

    #[test]
    fn daemon_startup_logs_removed_env_notices_without_failing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let log_path = dir.join("daemon.log");
        let log = eventlog::EventLog::new(dir);
        log_removed_env_notices(&log, &[]);
        assert!(!log_path.exists());
        let first = &protocol::env::REMOVED[0];
        log_removed_env_notices(&log, &[first]);
        log.flush();
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains(first.name), "{content}");
        assert!(content.contains(first.reason_zh) || content.contains(first.reason_en), "{content}");
        log.shutdown();
    }

    #[test]
    fn retry_round_delay_backs_off_and_caps() {
        use std::time::Duration;
        assert_eq!(retry_round_delay(1), Duration::from_millis(200));
        assert_eq!(retry_round_delay(2), Duration::from_millis(400));
        assert_eq!(retry_round_delay(3), Duration::from_millis(800));
        assert_eq!(retry_round_delay(4), Duration::from_secs(1));
        assert_eq!(retry_round_delay(20), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn control_socket_closes_idle_and_stalled_connections() {
        use std::time::Duration;
        tokio::task::LocalSet::new()
            .run_until(async {
                let d = core::tests::test_daemon("conn-timeouts");
                let shutdown = d.bg.token();

                // 1. An idle peer that never sends a request is closed once idle_timeout expires.
                let (server, _idle_peer) = ictl_protocol::ipc::Stream::pair().unwrap();
                tokio::time::timeout(
                    Duration::from_secs(2),
                    serve_conn_with_timeouts(
                        d.clone(),
                        server,
                        shutdown.clone(),
                        Duration::from_millis(40),
                        Duration::from_secs(1),
                    ),
                )
                .await
                .expect("idle control connection must close after idle_timeout");

                // 2. A peer that sends requests but never reads responses hits write_timeout once the socket buffer fills.
                let (server, mut stalled_peer) = ictl_protocol::ipc::Stream::pair().unwrap();
                let d2 = d.clone();
                let serve_task = tokio::task::spawn_local(serve_conn_with_timeouts(
                    d2,
                    server,
                    shutdown,
                    Duration::from_secs(2),
                    Duration::from_millis(40),
                ));
                // Flood small `daemon` requests without reading responses so the server's write side fills the Unix socket
                // buffer and blocks until write_timeout aborts the connection.
                let batch = "{\"op\":\"daemon\"}\n".repeat(4096);
                // a Windows pipe stays open while what was written to it is unread: this write then never ends
                let _ = tokio::time::timeout(Duration::from_secs(2), stalled_peer.write_all(batch.as_bytes())).await;
                tokio::time::timeout(Duration::from_secs(3), serve_task)
                    .await
                    .expect("stalled control connection must close after write_timeout")
                    .unwrap();
            })
            .await;
    }

    /// B1-6: when a task stream client stops reading and blocks the Unix socket send buffer, daemon shutdown exits
    /// the stream promptly without falsely marking the lease task abandoned.
    #[cfg(unix)]
    #[tokio::test]
    async fn task_stream_exits_on_shutdown_without_abandoning_when_write_is_blocked() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-stream-shutdown");
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: "00008130-00STRM000000001".into(),
                        device_id: 1,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.conn.connected = vec![ep];
                    d.publish(&g);
                }
                let (server, stalled_peer) = tokio::net::UnixStream::pair().unwrap();
                let buf: libc::c_int = 4096;
                unsafe {
                    let _ = libc::setsockopt(
                        server.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_SNDBUF,
                        (&raw const buf).cast(),
                        std::mem::size_of_val(&buf) as libc::socklen_t,
                    );
                    let _ = libc::setsockopt(
                        stalled_peer.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_RCVBUF,
                        (&raw const buf).cast(),
                        std::mem::size_of_val(&buf) as libc::socklen_t,
                    );
                }
                let (r, w) = server.into_split();
                let shutdown = d.bg.token();

                let d2 = d.clone();
                let stream_task = tokio::task::spawn_local(async move {
                    let req = protocol::Request::TaskOpen {
                        title: "blocked".into(),
                        owner: "test".into(),
                        apps: vec![],
                        mode: protocol::ControlMode::Drive,
                        udid: None,
                    };
                    task_stream_with_timeout(
                        &d2,
                        BufReader::new(r),
                        w,
                        req,
                        None,
                        None,
                        shutdown,
                        Duration::from_secs(10),
                    )
                    .await;
                });

                // Wait until the task is opened, then flood emitted step events until `w.write_all` blocks.
                let open_deadline = Instant::now() + Duration::from_secs(2);
                let task = loop {
                    if let Some(t) = d.tasks.active() {
                        break t;
                    }
                    assert!(Instant::now() < open_deadline, "TaskOpen never registered active task");
                    tokio::task::yield_now().await;
                };
                let token = ictl_tasks::Tasks::token_of(&task).to_owned();
                let big = "x".repeat(4000);
                for _ in 0..200 {
                    let _resp = d
                        .tasks
                        .handle(
                            &protocol::Request::TaskStep {
                                tool: "iphone_tap".into(),
                                args: serde_json::json!({ "pad": big }),
                                steer: false,
                            },
                            Some(&token),
                            None,
                            &mut None,
                        )
                        .await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(!stream_task.is_finished(), "writer should be blocked on unread peer buffer");

                d.bg.cancel();
                tokio::time::timeout(Duration::from_millis(500), stream_task)
                    .await
                    .expect("blocked task_stream must exit promptly on shutdown")
                    .unwrap();
                assert!(task.is_active(), "shutdown must not mark the task abandoned");
                drop(stalled_peer);
            })
            .await;
    }

    /// B1-6: when a task stream peer stops reading without daemon shutdown, the write timeout closes the stream and
    /// abandons the lease task.
    #[cfg(unix)]
    #[tokio::test]
    async fn task_stream_times_out_and_abandons_when_peer_stops_reading() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-stream-timeout");
                {
                    let mut g = d.inner.lock().await;
                    let ep = ictl_device::Endpoint {
                        udid: "00008130-00STRM000000002".into(),
                        device_id: 2,
                        link: ictl_device::Link::Usb,
                        network_address: None,
                    };
                    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
                    g.conn.connected = vec![ep];
                    d.publish(&g);
                }
                let (server, stalled_peer) = tokio::net::UnixStream::pair().unwrap();
                let buf: libc::c_int = 4096;
                unsafe {
                    let _ = libc::setsockopt(
                        server.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_SNDBUF,
                        (&raw const buf).cast(),
                        std::mem::size_of_val(&buf) as libc::socklen_t,
                    );
                    let _ = libc::setsockopt(
                        stalled_peer.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_RCVBUF,
                        (&raw const buf).cast(),
                        std::mem::size_of_val(&buf) as libc::socklen_t,
                    );
                }
                let (r, w) = server.into_split();
                let shutdown = d.bg.token();

                let d2 = d.clone();
                let stream_task = tokio::task::spawn_local(async move {
                    let req = protocol::Request::TaskOpen {
                        title: "stalled".into(),
                        owner: "test".into(),
                        apps: vec![],
                        mode: protocol::ControlMode::Drive,
                        udid: None,
                    };
                    task_stream_with_timeout(
                        &d2,
                        BufReader::new(r),
                        w,
                        req,
                        None,
                        None,
                        shutdown,
                        Duration::from_millis(60),
                    )
                    .await;
                });

                let open_deadline = Instant::now() + Duration::from_secs(2);
                let task = loop {
                    if let Some(t) = d.tasks.active() {
                        break t;
                    }
                    assert!(Instant::now() < open_deadline, "TaskOpen never registered active task");
                    tokio::task::yield_now().await;
                };
                let token = ictl_tasks::Tasks::token_of(&task).to_owned();
                let big = "y".repeat(4000);
                for _ in 0..200 {
                    let _resp = d
                        .tasks
                        .handle(
                            &protocol::Request::TaskStep {
                                tool: "iphone_tap".into(),
                                args: serde_json::json!({ "pad": big }),
                                steer: false,
                            },
                            Some(&token),
                            None,
                            &mut None,
                        )
                        .await;
                }

                tokio::time::timeout(Duration::from_secs(2), stream_task)
                    .await
                    .expect("blocked task_stream must close after write_timeout")
                    .unwrap();
                assert!(!task.is_active(), "stalled opener disconnect must abandon the lease task");
                drop(stalled_peer);
            })
            .await;
    }

    /// Kills M7: opening an unscoped task (`apps = []`) over `task_stream` acquires `select_latch` without locking
    /// `inner` (so an in-flight device operation holding `inner` never delays unscoped `TaskOpen`), while opening a
    /// scoped task (`apps` non-empty) waits for `inner` under `select_latch` to resolve the scope.
    #[tokio::test]
    async fn unscoped_task_open_skips_inner_while_scoped_task_open_waits_for_inner() {
        use std::time::Duration;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-open-inner");
                d.fake_controlled("00008130-00000000000000AA");
                let listener = ictl_protocol::ipc::Listener::bind(&d.cfg.socket).unwrap();
                let socket = d.cfg.socket.clone();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });

                // 1. Unscoped TaskOpen must succeed promptly even while `inner` is held by another operation.
                let held_inner = d.inner.lock().await;
                let (opened, events) = tokio::time::timeout(
                    Duration::from_millis(300),
                    protocol::open_task(&socket, "unscoped", "test", &[]),
                )
                .await
                .expect("unscoped TaskOpen must not block on held inner")
                .unwrap();
                assert!(!opened.id.is_empty());
                assert!(!d.is_select_latch_held(), "select_latch must be released after TaskOpen");
                drop(events);
                // Wait until the opener disconnect cleans up the active task.
                for _ in 0..20 {
                    if d.tasks.active().is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(d.tasks.active().is_none());

                // 2. Scoped TaskOpen MUST wait for `inner` under `select_latch`, then complete once `inner` drops.
                let sock2 = socket.clone();
                let scoped = tokio::task::spawn_local(async move {
                    let apps = vec!["com.apple.Preferences".to_owned()];
                    protocol::open_task(&sock2, "scoped", "test", &apps).await
                });
                // Give the server task a moment to acquire `select_latch` and block on `inner`.
                let deadline = Instant::now() + Duration::from_secs(1);
                while !d.is_select_latch_held() {
                    assert!(Instant::now() < deadline, "scoped TaskOpen should acquire select_latch");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(!scoped.is_finished(), "scoped TaskOpen must wait on held inner to resolve scope");
                drop(held_inner);
                let (opened2, events2) =
                    tokio::time::timeout(Duration::from_secs(1), scoped).await.unwrap().unwrap().unwrap();
                assert!(!opened2.id.is_empty());
                drop(events2);
            })
            .await;
    }

    /// B1-7(2) (kills E1): while `drain_for_handoff` is parked in a 15 s drain, `select_latch` is released so a
    /// real `TaskOpen` over the control socket returns immediately (within 300 ms, NOT blocked 15 s) with the exact
    /// `admission::switching()` message.
    #[tokio::test]
    async fn task_open_is_not_blocked_while_handoff_drains() {
        use ictl_device::{Device, Endpoint, Link};
        use std::time::Duration;

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-open-handoff-drain");
                const UDID: &str = "00008130-00000000000000AA";
                let usb = Endpoint { udid: UDID.into(), device_id: 2, link: Link::Usb, network_address: None };
                let wifi = Endpoint {
                    udid: UDID.into(),
                    device_id: 1,
                    link: Link::Wifi,
                    network_address: Some("127.0.0.1:62078".parse().unwrap()),
                };
                let mut lock = d.lock_select_inner().await;
                let lease::Claim::Got(l) = lease::try_claim(&d.cfg.devices_dir(), UDID, d.holder(&lock)).unwrap()
                else {
                    panic!("expected fresh lease");
                };
                d.took(&mut lock, l);
                lock.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
                lock.persisted.set_wifi(UDID, true);
                lock.conn.connected = vec![usb.clone()];
                d.publish(&lock);
                let in_flight = d.gate.admit(None).unwrap();
                let stream = d.gate.admit(None).unwrap();
                drop(lock);

                let listener = ictl_protocol::ipc::Listener::bind(&d.cfg.socket).unwrap();
                let socket = d.cfg.socket.clone();
                let d_srv = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = d_srv.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(d_srv.clone(), s, shutdown.clone()));
                    }
                });

                let d_handoff = d.clone();
                let usb_task = usb.clone();
                let handoff = tokio::task::spawn_local(async move {
                    let lock = d_handoff.lock_select_inner().await;
                    d_handoff.drain_for_handoff_with_timeout(lock, &usb_task, Duration::from_secs(15)).await.is_some()
                });

                tokio::time::timeout(Duration::from_secs(2), stream.revoked()).await.expect("handoff began draining");
                drop(stream);
                assert!(!d.is_select_latch_held(), "select_latch must be free during 15 s handoff drain");

                let open_res = tokio::time::timeout(
                    Duration::from_millis(300),
                    ictl_l10n::scope(ictl_l10n::Lang::Zh, protocol::open_task(&socket, "during handoff", "test", &[])),
                )
                .await
                .expect("TaskOpen must not block 15 s during handoff drain");
                let err = match open_res {
                    Err(e) => e,
                    Ok(_) => panic!("TaskOpen must be rejected while handoff drain holds Gate closed"),
                };
                assert_eq!(
                    err, "正在切换设备，这个操作没有执行；切换完成后再试",
                    "TaskOpen must return the exact switching() message"
                );
                assert_eq!(err, ictl_l10n::with_lang(ictl_l10n::Lang::Zh, admission::switching));
                assert!(!d.is_select_latch_held(), "rejected TaskOpen must release select_latch");
                assert_eq!(d.task_opening.load(std::sync::atomic::Ordering::SeqCst), 0);

                drop(in_flight);
                let ok = tokio::time::timeout(Duration::from_secs(2), handoff).await.unwrap().unwrap();
                assert!(ok, "handoff finishes cleanly once in_flight completes");
                assert!(d.gate.check_open().is_ok());
            })
            .await;
    }

    #[cfg(unix)]
    #[test]
    fn socket_parent_and_lifecycle_lock_dirs_are_private_and_refuse_dangling_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join("nested/run");
        ensure_socket_parent(&run_dir.join("ctl.sock")).unwrap();
        assert_eq!(std::fs::symlink_metadata(&run_dir).unwrap().mode() & 0o777, 0o700);

        let life_dir = tmp.path().join("nested/life");
        let _lock = try_lifecycle_lock(&life_dir.join("ctl.sock")).unwrap().expect("free lock");
        assert_eq!(std::fs::symlink_metadata(&life_dir).unwrap().mode() & 0o777, 0o700);

        // An already-existing directory (such as shared `/tmp`) is left untouched rather than chmodded or refused.
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_socket_parent(&shared.join("ctl.sock")).unwrap();
        let _shared_lock = try_lifecycle_lock(&shared.join("ctl.sock")).unwrap().expect("free lock");
        assert_eq!(std::fs::symlink_metadata(&shared).unwrap().mode() & 0o777, 0o755);

        // A dangling symlink at the socket parent must be refused instead of creating or following through it.
        let dangling = tmp.path().join("dangling-sock-dir");
        symlink(tmp.path().join("does-not-exist"), &dangling).unwrap();
        assert_eq!(
            ensure_socket_parent(&dangling.join("ctl.sock")).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            try_lifecycle_lock(&dangling.join("ctl.sock")).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(windows)]
    #[test]
    fn socket_parent_and_lifecycle_lock_dirs_close_permissive_parent_acl() {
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
        let assert_private = |dir: &std::path::Path| {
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

        let run_dir = tmp.path().join("nested/run");
        ensure_socket_parent(&run_dir.join("ctl.sock")).unwrap();
        assert_private(&run_dir);

        let life_dir = tmp.path().join("nested/life");
        let _lock = try_lifecycle_lock(&life_dir.join("ctl.sock")).unwrap().expect("free lock");
        assert_private(&life_dir);
    }

    /// Must-Fix 3: `mode_guarded` wrapping `TaskOpen` over the control socket propagates `mode` into the opened task
    /// (and conflicting `mode_guarded` vs `TaskOpen.mode` fails closed at deserialization).
    #[tokio::test]
    async fn mode_guarded_task_open_preserves_control_mode_over_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("mode-guarded-task-open");
                d.fake_controlled("00008150-000D");
                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });

                // 1. Conflicting `mode_guarded` (`guide`) vs inner `TaskOpen.mode` (`dry_run`) fails closed.
                let mut bad_conn = ictl_protocol::ipc::Stream::connect(&socket).await.unwrap();
                bad_conn
                    .write_all(
                        br#"{"op":"mode_guarded","mode":"guide","request":{"op":"task_open","title":"bad","owner":"test","mode":"dry_run"}}"#,
                    )
                    .await
                    .unwrap();
                bad_conn.write_all(b"\n").await.unwrap();
                let mut bad_line = String::new();
                tokio::io::BufReader::new(bad_conn).read_line(&mut bad_line).await.unwrap();
                let bad_resp: protocol::Response = serde_json::from_str(&bad_line).unwrap();
                assert!(matches!(bad_resp, protocol::Response::Error { .. }), "{bad_resp:?}");
                assert!(d.tasks.active().is_none(), "conflicting TaskOpen must not register a task");

                // 2. Valid `mode_guarded` (`guide`) wrapping `TaskOpen` (default inner mode) opens a `Guide` task.
                let conn = ictl_protocol::ipc::Stream::connect(&socket).await.unwrap();
                let (r, mut w) = conn.into_split();
                w.write_all(
                    br#"{"op":"mode_guarded","mode":"guide","request":{"op":"task_open","title":"guided","owner":"test"}}"#,
                )
                .await
                .unwrap();
                w.write_all(b"\n").await.unwrap();
                let mut reader = tokio::io::BufReader::new(r);
                let mut opened_line = String::new();
                reader.read_line(&mut opened_line).await.unwrap();
                let opened_resp: protocol::Response = serde_json::from_str(&opened_line).unwrap();
                assert!(matches!(opened_resp, protocol::Response::Text { .. }), "{opened_resp:?}");

                let list = protocol::task_list(&socket).await.unwrap();
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].mode, protocol::ControlMode::Guide);

                drop(w);
                drop(reader);
            })
            .await;
    }

    /// Selecting device B and sending `TaskOpen` for device A must be rejected without creating any task;
    /// a case-insensitive match for B succeeds.
    #[tokio::test]
    async fn task_open_rejects_mismatched_device_and_allows_case_insensitive_match() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-open-device-bind");
                const DEVICE_A: &str = "00008130-00AAAA000000001";
                const DEVICE_B: &str = "00008130-00BBBB000000002";
                d.fake_controlled(DEVICE_B);

                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });

                // 1. Opening for A while daemon controls B must be refused and create no task.
                let err = ictl_l10n::scope(
                    ictl_l10n::Lang::En,
                    protocol::open_task_with_mode(
                        &socket,
                        "wrong phone task",
                        "claude",
                        &[],
                        protocol::ControlMode::Drive,
                        Some(DEVICE_A),
                    ),
                )
                .await
                .err()
                .expect("TaskOpen for device A while controlling B must fail");
                assert!(err.contains(DEVICE_B) && err.contains(DEVICE_A), "unexpected error: {err}");
                assert!(d.tasks.active().is_none(), "rejected TaskOpen must not leave an active task");
                assert!(d.tasks.infos().is_empty(), "rejected TaskOpen must not create any task record");
                assert!(!d.is_select_latch_held(), "select_latch must be released after rejection");

                // 2. Matching B with different ASCII letter case must succeed and bind to B.
                let (opened, lease) = protocol::open_task_with_mode(
                    &socket,
                    "right phone task",
                    "claude",
                    &[],
                    protocol::ControlMode::Drive,
                    Some(&DEVICE_B.to_ascii_lowercase()),
                )
                .await
                .expect("case-insensitive UDID match must open task");
                let list = protocol::task_list(&socket).await.unwrap();
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].id, opened.id);
                assert!(list[0].udid.eq_ignore_ascii_case(DEVICE_B));
                drop(lease);
            })
            .await;
    }

    /// When no device is controlled, `TaskOpen` carrying a `udid` must return the normal no-controlled-device
    /// error instead of reporting an empty current UDID.
    #[tokio::test]
    async fn task_open_with_udid_and_no_controlled_device_returns_no_device_error() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = core::tests::test_daemon("task-open-no-device");
                assert!(d.controlled_udid().is_none());

                let socket = d.path().join("ctl.sock");
                let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
                let daemon = d.clone();
                tokio::task::spawn_local(async move {
                    let shutdown = daemon.bg.token();
                    while let Ok((s, _)) = listener.accept().await {
                        tokio::task::spawn_local(serve_conn(daemon.clone(), s, shutdown.clone()));
                    }
                });

                let err_en = ictl_l10n::scope(
                    ictl_l10n::Lang::En,
                    protocol::open_task_with_mode(
                        &socket,
                        "no device task",
                        "claude",
                        &[],
                        protocol::ControlMode::Drive,
                        Some("00008130-00AAAA000000001"),
                    ),
                )
                .await
                .err()
                .expect("TaskOpen without a controlled device must fail");
                assert_eq!(err_en, "No device is being controlled, so a task can't be opened");

                let err_zh = ictl_l10n::scope(
                    ictl_l10n::Lang::Zh,
                    protocol::open_task_with_mode(
                        &socket,
                        "no device task",
                        "claude",
                        &[],
                        protocol::ControlMode::Drive,
                        Some("00008130-00AAAA000000001"),
                    ),
                )
                .await
                .err()
                .expect("TaskOpen without a controlled device must fail");
                assert_eq!(err_zh, "现在没有在控制的设备，开不了任务");
                assert!(d.tasks.infos().is_empty(), "failed TaskOpen must not create any task record");
            })
            .await;
    }
}
