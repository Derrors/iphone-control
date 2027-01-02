//! Unix-socket client, request key constants, task scoping, and streaming helpers.

use serde::{Deserialize, Serialize};

#[cfg(doc)]
use crate::Data;
use crate::{
    ActionFailure, Delivery, FailureStage, Request, RequestEnvelope, RequestFlag, RequestMeta, Response, TaskEvent,
    TaskInfo, env,
};

/// Next to the control socket while the daemon is stopping, and left there when it has stopped (the next one removes
/// it when it is up): a client that can't connect just then waits for the daemon to be back ([`connect`])
pub fn stopping_marker(socket: &std::path::Path) -> std::path::PathBuf {
    socket.with_extension("stopping")
}

/// A daemon that stopped this recently is taken to be restarting
const RESTART_RECENT: std::time::Duration = std::time::Duration::from_secs(20);
/// How long a client waits for a restarting daemon
const RESTART_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Connects to the daemon. While it restarts (`systemctl restart`, an update) the socket is briefly gone or refuses:
/// then this waits for it, up to `RESTART_WAIT`. Nothing was sent yet, so trying again does nothing twice. A daemon
/// that isn't running (stopped a while ago, or never started) is reported at once
pub async fn connect(socket: &std::path::Path) -> std::io::Result<crate::ipc::Stream> {
    let started = std::time::Instant::now();
    loop {
        match crate::ipc::Stream::connect(socket).await {
            Err(e)
                if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
                    && started.elapsed() < RESTART_WAIT
                    && restarting(socket) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            r => return r,
        }
    }
}

fn restarting(socket: &std::path::Path) -> bool {
    std::fs::metadata(stopping_marker(socket))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < RESTART_RECENT))
}

fn stream_request_line(req: &Request, expect_udid: Option<&str>, low_bandwidth: bool) -> std::io::Result<String> {
    let meta = RequestMeta {
        expect_udid: expect_udid.map(str::to_owned),
        lang: Some(ictl_l10n::lang()),
        low_bandwidth,
        ..Default::default()
    };
    Ok(RequestEnvelope::encode_line(req, None, &meta)?)
}

/// Maximum size in bytes of a single NDJSON reply line read from the daemon control socket (S6-line).
///
/// Sized above the largest legitimate daemon reply (`Request::AppLogs`: up to 8 MiB raw text -> ~10-12 MiB
/// JSON-escaped; point-resolution/crop JPEG screenshots < 1 MiB) while strictly bounding client memory.
pub const MAX_REPLY_LINE: usize = 16 * 1024 * 1024;

/// Reads a single `\n`-terminated line (or EOF) from `reader` into `buf`, rejecting any line exceeding `max_bytes`
/// with `io::ErrorKind::InvalidData` without silently truncating or buffering unbounded bytes. Preserves any bytes
/// buffered after `\n` for subsequent streaming reads. On a short read, the partial line stays in `buf`.
async fn read_line_bounded_into<R: tokio::io::AsyncBufRead + Unpin>(
    buf: &mut Vec<u8>,
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("daemon reply line exceeded {max_bytes} byte limit"),
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let n = available.len();
        if buf.len().saturating_add(n) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("daemon reply line exceeded {max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    let line = std::mem::take(buf);
    Ok(Some(String::from_utf8(line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?))
}

/// Like [`read_line_bounded_into`] with a fresh buffer (the line is fully read before the caller can drop the read)
async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    read_line_bounded_into(&mut buf, reader, max_bytes).await
}

async fn read_stream_reply<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    timeout_msg: &'static str,
) -> std::io::Result<Result<(), String>> {
    let first = tokio::time::timeout(std::time::Duration::from_secs(30), read_line_bounded(reader, MAX_REPLY_LINE))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, timeout_msg))??
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the daemon closed the connection"))?;
    Ok(match serde_json::from_str::<Response>(&first).map_err(std::io::Error::other)? {
        Response::Error { message, .. } => Err(message),
        _ => Ok(()),
    })
}

async fn open_buffered_stream(
    socket: &std::path::Path,
    req: &Request,
    expect_udid: Option<&str>,
    timeout_msg: &'static str,
) -> std::io::Result<Result<tokio::io::BufReader<crate::ipc::Stream>, String>> {
    use tokio::io::{AsyncWriteExt, BufReader};
    let mut stream = BufReader::new(connect(socket).await?);
    let line = stream_request_line(req, expect_udid, false)?;
    stream.get_mut().write_all(line.as_bytes()).await?;
    Ok(read_stream_reply(&mut stream, timeout_msg).await?.map(|()| stream))
}

/// Opens a [`Request::MjpegStream`] for `expect_udid` (the device the page shows): `Ok(Ok(stream))` reads WDA's MJPEG
/// answer from its first byte (buffered past the daemon's line); closing it ends the stream. `Ok(Err(why))` when the
/// daemon can't, `Err` when it can't be reached
pub async fn open_mjpeg_stream(
    socket: &std::path::Path,
    expect_udid: Option<&str>,
) -> std::io::Result<Result<tokio::io::BufReader<crate::ipc::Stream>, String>> {
    open_buffered_stream(socket, &Request::MjpegStream, expect_udid, "MJPEG stream: no answer").await
}

/// Opens a [`Request::WdaForward`] to WDA's port on `udid`, which the daemon must be controlling: `Ok(Ok(..))` with
/// the connection (bytes both ways from here on; buffered, as the answer line was read off it), `Ok(Err(why))` when the
/// daemon won't, `Err` when it can't be reached
pub async fn open_wda_forward(
    socket: &std::path::Path,
    udid: &str,
) -> std::io::Result<Result<tokio::io::BufReader<crate::ipc::Stream>, String>> {
    open_buffered_stream(socket, &Request::WdaForward { udid: udid.to_owned() }, None, "WDA forward: no answer").await
}

/// Opens a [`Request::ScreenStream`]: `Ok(Ok(..))` with the reading half (buffered: it may already hold the first
/// messages) and the writing half, `Ok(Err(why))` when the daemon can't stream, `Err` when it can't be reached
pub async fn open_screen_stream(
    socket: &std::path::Path,
    expect_udid: Option<&str>,
    low_bandwidth: bool,
) -> std::io::Result<Result<(tokio::io::BufReader<crate::ipc::OwnedReadHalf>, crate::ipc::OwnedWriteHalf), String>> {
    use tokio::io::{AsyncWriteExt, BufReader};
    let stream = connect(socket).await?;
    let (r, mut w) = stream.into_split();
    let line = stream_request_line(&Request::ScreenStream, expect_udid, low_bandwidth)?;
    w.write_all(line.as_bytes()).await?;
    let mut r = BufReader::with_capacity(256 * 1024, r);
    Ok(read_stream_reply(&mut r, "screen stream: no answer").await?.map(|()| (r, w)))
}

/// 请求里带上这个键（值为 true）：客户端发完请求不半关闭连接，守护进程据此把「读到 EOF」当成调用方已经走了，
/// 还在排队等设备的请求就不再执行。旧版本的客户端发完就半关闭、不带这个键，守护进程对它们照旧处理完。
/// 放在请求对象里而不是改协议格式：旧版本守护进程会忽略这个多出来的键
pub const CANCEL_ON_CLOSE: &str = "cancel_on_close";

/// 请求里带上这个键（值为 UDID）：守护进程正在控制的不是这台就不执行。`iphone_batch` 用它防止中途换了设备
/// （自动选设备时拔掉正在控制的那台，会改控另一台）后，剩下的步骤落到另一台上
pub const EXPECT_UDID: &str = "expect_udid";
/// The live view whose geometry was used to calculate a coordinate.
pub const EXPECT_VIEW: &str = "expect_view";
/// Expected foreground app bundle ID checked under the daemon's device lock before executing a guarded batch step.
pub const EXPECT_APP: &str = "expect_app";
/// Expected daemon `screen_gen` verified under the device lock right before dispatching.
pub const EXPECT_SCREEN_GEN: &str = "expect_screen_gen";

/// An endpoint-guarded request uses a distinct operation. An older daemon that starts
/// between batch steps rejects it rather than silently ignoring a new request field.
pub const ON_ENDPOINT: &str = "on_endpoint";
/// A `screen_gen`-guarded request uses a distinct operation so older daemons reject it rather than silently ignoring
/// `expect_screen_gen`.
pub const SCREEN_GUARDED: &str = "screen_guarded";
/// An explicit non-default `TapElement.method` (`hid` / `ax`) uses a distinct operation so older daemons reject it
/// at parse time instead of ignoring `"method"` and issuing a plain coordinate tap (even when combined with `within`
/// or `expect_screen_gen`).
pub const TAP_METHOD_GUARDED: &str = "tap_method";
/// A non-default [`crate::ControlMode`] (`dry_run` / `guide` / `read_only`) uses the highest-priority distinct
/// operation so older daemons reject the entire request at parse time rather than silently falling back to `drive`.
pub const MODE_GUARDED: &str = "mode_guarded";
/// Metadata key for [`crate::ControlMode`] inside [`RequestMeta`].
pub const CONTROL_MODE: &str = "control_mode";
/// Optional HTTP request header carrying a caller-requested [`crate::ControlMode`] to the viewer's `/mcp` endpoint.
pub const CONTROL_MODE_HEADER: &str = "x-ictl-mode";

/// Request key carrying a task's token (docs/task-control.md): the request is part of that task. While a task is
/// active the daemon only lets requests with its token act on the phone (and holds them while the task is paused or
/// taken over); a token of a task that ended refuses everything. Set it with [`join_task`] or [`as_task`]
pub const TASK: &str = "task";
/// Request key with the step (from [`Request::TaskStep`]) a request belongs to; see [`as_task`]
pub const TASK_STEP: &str = "task_step";
/// The environment variable that hands a task's token to `iphone-control mcp` (and anything else using this crate)
pub const TASK_TOKEN_ENV: &str = env::TASK_TOKEN;
/// The HTTP header that does the same for MCP over HTTP (the viewer's `/mcp`), per request
pub const TASK_TOKEN_HEADER: &str = "iphone-control-task-token";
/// Response header emitted by the viewer's pre-dispatch gates (such as `login_gate` `503`/`429`) when a request was
/// rejected before reaching any MCP handler or the daemon, allowing `mcp --url` to classify those replies as
/// [`Delivery::NotSent`] without misclassifying reverse-proxy `503`/`429` responses after upstream dispatch.
pub const NOT_SENT_HEADER: &str = "x-iphone-control-not-sent";

static PROCESS_TASK: std::sync::OnceLock<String> = std::sync::OnceLock::new();

tokio::task_local! {
    static CALL_TASK: (Option<String>, Option<u64>);
}

/// Every request this process sends from now on belongs to the task with `token` (the MCP server of an agent
/// started for a task). Only the first call counts
pub fn join_task(token: &str) {
    let _ = PROCESS_TASK.set(token.to_owned());
}

/// The task this process joined ([`join_task`]), if any
pub fn process_task() -> Option<&'static str> {
    PROCESS_TASK.get().map(String::as_str)
}

/// Runs `f` with its requests sent as part of a task: `token` overrides the process's ([`join_task`]), `step` says
/// which step they belong to
pub async fn as_task<F: std::future::Future>(token: Option<String>, step: Option<u64>, f: F) -> F::Output {
    let token = token.or_else(|| current_task().0);
    CALL_TASK.scope((token, step), f).await
}

/// Whether the requests sent from here belong to a task ([`as_task`] or [`join_task`])
pub fn in_task() -> bool {
    current_task().0.is_some()
}

fn current_task() -> (Option<String>, Option<u64>) {
    let (token, step) = CALL_TASK.try_with(Clone::clone).unwrap_or_default();
    (token.or_else(|| process_task().map(str::to_owned)), step)
}

/// Request key carrying the client's language (`zh` / `en`). The daemon answers in it; requests without it
/// (older clients) get Chinese, as before. Older daemons ignore the extra key
pub const LANG: &str = "lang";
/// Request key: a poll the caller repeats anyway (the control page's status and alert checks). The daemon skips it
/// when an action waits for the phone, and drops it when one comes while it runs, answering [`Data::Busy`]: such a
/// check took the phone for up to a second (WDA's alert lookup on the home screen) while a tap waited behind it
pub const BACKGROUND: &str = "background";
/// Request key: someone watches the screen (the control page), so the daemon doesn't look before acting for what they
/// see anyway. Pressing Home skips the alert lookup that comes first (0.8 s of a 1.3 s press on the home screen) and
/// looks only when the press didn't get to the home screen; a swipe through WDA doesn't wait for the list to stop (up
/// to 2.5 s of reading the element tree again and again, 3.1 s for a swipe on an iPad mini 5)
pub const WATCHED: &str = "watched";
/// Request key of a [`Request::ScreenStream`]: the page is in low-bandwidth mode, so the phone's video is capped at a
/// lower bitrate while it watches (for every page watching that phone: there is one stream). Older daemons ignore it
pub const LOW_BANDWIDTH: &str = "low_bandwidth";

/// 发一个请求、读一个响应（客户端用）。`timeout` 为 None 时一直等（例如 `sign` 要等签名装完）。
/// 返回之前被丢掉（超时、调用方取消）时连接随之关闭，守护进程会放弃还在排队的这个请求
pub async fn call(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
) -> std::io::Result<Response> {
    call_expecting(socket, req, timeout, None).await
}

/// A [`BACKGROUND`] request (answered with [`Data::Busy`] instead of keeping an action waiting), scoped to
/// `expect_udid` ([`EXPECT_UDID`]) so a background probe cannot silently return status from another device after a
/// switch.
pub async fn call_background_expecting(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
) -> std::io::Result<Response> {
    exchange_on(socket, req, timeout, expect_udid, None, Some(RequestFlag::Background)).await.map_err(|e| e.source)
}

/// 同 [`call`]；`expect_udid` 见 [`EXPECT_UDID`]
pub async fn call_expecting(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
) -> std::io::Result<Response> {
    exchange_on(socket, req, timeout, expect_udid, None, None).await.map_err(|e| e.source)
}

/// [`call_expecting`] for someone watching the screen ([`WATCHED`])
pub async fn call_watched(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
) -> std::io::Result<Response> {
    exchange_on(socket, req, timeout, expect_udid, None, Some(RequestFlag::Watched)).await.map_err(|e| e.source)
}

/// Send a coordinate action only if this device and its measured geometry still match. Only the control page sends
/// these, so they say someone watches the screen ([`WATCHED`])
pub async fn call_in_view(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    udid: &str,
    view: &str,
) -> std::io::Result<Response> {
    exchange_on(socket, req, timeout, Some(udid), Some(view), Some(RequestFlag::Watched)).await.map_err(|e| e.source)
}

/// Transport failure with the phase of this single exchange. Once writing begins, a missing
/// reply cannot tell the caller whether the daemon acted.
#[derive(Debug)]
pub struct ExchangeError {
    pub source: std::io::Error,
    pub failure: ActionFailure,
}

/// Like the convenience call functions above, retaining transport phase for action results.
pub async fn exchange_on(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
    expect_view: Option<&str>,
    flag: Option<RequestFlag>,
) -> Result<Response, ExchangeError> {
    exchange_on_endpoint(socket, req, timeout, expect_udid, expect_view, flag, None).await
}

/// Execute on the same attachment as a previous daemon snapshot, including across a daemon restart.
pub async fn exchange_on_endpoint(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
    expect_view: Option<&str>,
    flag: Option<RequestFlag>,
    endpoint: Option<&str>,
) -> Result<Response, ExchangeError> {
    exchange_on_endpoint_with_app(socket, req, timeout, expect_udid, expect_view, None, flag, endpoint).await
}

/// Like [`exchange_on_endpoint`], also attaching [`EXPECT_APP`] so the daemon verifies the foreground app under its
/// device lock right before executing the request.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_on_endpoint_with_app(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
    expect_view: Option<&str>,
    expect_app: Option<&str>,
    flag: Option<RequestFlag>,
    endpoint: Option<&str>,
) -> Result<Response, ExchangeError> {
    exchange_on_endpoint_guarded(socket, req, timeout, expect_udid, expect_view, expect_app, None, flag, endpoint).await
}

/// Like [`exchange_on_endpoint_with_app`], also attaching [`EXPECT_SCREEN_GEN`] via the [`SCREEN_GUARDED`] wire
/// envelope so the daemon verifies the screen observation generation under its device lock right before executing.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_on_endpoint_guarded(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
    expect_view: Option<&str>,
    expect_app: Option<&str>,
    expect_screen_gen: Option<u64>,
    flag: Option<RequestFlag>,
    endpoint: Option<&str>,
) -> Result<Response, ExchangeError> {
    exchange_on_endpoint_mode_guarded(
        socket,
        req,
        timeout,
        expect_udid,
        expect_view,
        expect_app,
        expect_screen_gen,
        None,
        flag,
        endpoint,
    )
    .await
}

/// Like [`exchange_on_endpoint_guarded`], also attaching a progressive safety [`crate::ControlMode`] via the
/// highest-priority [`MODE_GUARDED`] wire envelope whenever `control_mode` is non-`Drive`.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_on_endpoint_mode_guarded(
    socket: &std::path::Path,
    req: &Request,
    timeout: Option<std::time::Duration>,
    expect_udid: Option<&str>,
    expect_view: Option<&str>,
    expect_app: Option<&str>,
    expect_screen_gen: Option<u64>,
    control_mode: Option<crate::ControlMode>,
    flag: Option<RequestFlag>,
    endpoint: Option<&str>,
) -> Result<Response, ExchangeError> {
    use tokio::io::{AsyncWriteExt, BufReader};
    let mut stage = FailureStage::Connect;
    let exchange = async {
        let stream = connect(socket).await?;
        let (r, mut w) = stream.into_split();
        stage = FailureStage::Preflight;
        let (task, task_step) = current_task();
        let meta = RequestMeta {
            cancel_on_close: true,
            expect_udid: expect_udid.map(str::to_owned),
            expect_view: expect_view.map(str::to_owned),
            expect_app: expect_app.map(str::to_owned),
            expect_screen_gen,
            control_mode: control_mode.filter(|m| !m.is_drive()),
            lang: Some(ictl_l10n::lang()),
            task,
            task_step,
            ..Default::default()
        }
        .with_flag(flag);
        let line = RequestEnvelope::encode_line(req, endpoint, &meta)?;
        stage = FailureStage::Send;
        w.write_all(line.as_bytes()).await?;
        stage = FailureStage::Reply;
        let mut reader = BufReader::new(r);
        let resp = read_line_bounded(&mut reader, MAX_REPLY_LINE).await?.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the daemon closed the connection")
        })?;
        serde_json::from_str(&resp).map_err(std::io::Error::other)
    };
    let result = match timeout {
        None => exchange.await,
        Some(t) => tokio::time::timeout(t, exchange)
            .await
            .unwrap_or_else(|_| Err(std::io::Error::new(std::io::ErrorKind::TimedOut, no_answer_text(t)))),
    };
    result.map_err(|source| {
        let delivery = match stage {
            FailureStage::Connect | FailureStage::Preflight => Delivery::NotSent,
            _ => Delivery::Unknown,
        };
        ExchangeError { source, failure: ActionFailure::new(delivery, stage) }
    })
}

/// Localized message when the daemon fails to answer a control request within `timeout`.
pub fn no_answer_text(timeout: std::time::Duration) -> String {
    ictl_l10n::trf!(
        "守护进程 {} 秒内没有应答（可能正忙，例如正在启动 WDA 或重签）",
        "The daemon didn't answer within {} seconds (it may be busy, for example starting WDA or re-signing)",
        timeout.as_secs()
    )
}

/// What [`open_task`] got back
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskOpened {
    pub id: String,
    pub token: String,
}

/// A task's events as the daemon streams them ([`Request::TaskOpen`], [`Request::TaskEvents`]). For an opened task
/// this is also its lease: dropping it ends the task as abandoned unless it ended before
pub struct TaskStream {
    reader: tokio::io::BufReader<crate::ipc::OwnedReadHalf>,
    /// Partial bytes of a line whose read was dropped before completion (e.g. a heartbeat `select`);
    /// the next `next()` call resumes from here instead of a mid-line offset.
    pending: Vec<u8>,
    _w: crate::ipc::OwnedWriteHalf,
}

impl TaskStream {
    /// The next event; `None` when the task ended (after its `done`), the daemon went away, or the stream broke.
    /// If this future is dropped mid-read, the partial line stays in `self.pending` for the next call.
    pub async fn next(&mut self) -> Option<TaskEvent> {
        self.next_event().await.ok().flatten()
    }

    /// The next event as framed by the daemon: `Ok(None)` only when the daemon closed the stream at a line boundary.
    /// Partial bytes read before a cancelled poll stay in `self.pending` for the next call. A line that isn't an
    /// event, one over [`MAX_REPLY_LINE`], a partial trailing line and any transport error are errors, so a broken
    /// stream is never taken for its end (a report made of what arrived would be incomplete without saying so).
    pub async fn next_event(&mut self) -> std::io::Result<Option<TaskEvent>> {
        let Some(line) = read_line_bounded_into(&mut self.pending, &mut self.reader, MAX_REPLY_LINE).await? else {
            return Ok(None);
        };
        serde_json::from_str(&line)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("not a task event: {e}")))
    }
}

/// Bound waiting for the daemon's initial handshake reply line when opening a streaming task connection.
const OPEN_STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn open_stream(socket: &std::path::Path, req: &Request) -> std::io::Result<(Response, TaskStream)> {
    open_stream_with_timeout(socket, req, OPEN_STREAM_TIMEOUT).await
}

pub(crate) async fn open_stream_with_timeout(
    socket: &std::path::Path,
    req: &Request,
    timeout: std::time::Duration,
) -> std::io::Result<(Response, TaskStream)> {
    use tokio::io::{AsyncWriteExt, BufReader};
    let stream = connect(socket).await?;
    let (r, mut w) = stream.into_split();
    let (task, task_step) = current_task();
    let meta = RequestMeta { lang: Some(ictl_l10n::lang()), task, task_step, ..Default::default() };
    let line = RequestEnvelope::encode_line(req, None, &meta)?;
    let mut reader = BufReader::new(r);
    let first = tokio::time::timeout(timeout, async {
        w.write_all(line.as_bytes()).await?;
        read_line_bounded(&mut reader, MAX_REPLY_LINE).await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out waiting for daemon stream reply"))??
    .ok_or_else(|| std::io::Error::other("the daemon closed the connection"))?;
    let resp = serde_json::from_str(&first).map_err(std::io::Error::other)?;
    Ok((resp, TaskStream { reader, pending: Vec::new(), _w: w }))
}

/// Opens a task bound to the device the daemon controls now ([`Request::TaskOpen`]). `Err` is a message
/// `apps`: the task's scope (see [`Request::TaskOpen`]), empty for none
pub async fn open_task(
    socket: &std::path::Path,
    title: &str,
    owner: &str,
    apps: &[String],
) -> Result<(TaskOpened, TaskStream), String> {
    open_task_with_mode(socket, title, owner, apps, crate::ControlMode::Drive, None).await
}

/// Like [`open_task`], with an explicit progressive safety [`crate::ControlMode`]. Non-`Drive` modes are automatically
/// wrapped in [`MODE_GUARDED`] so older daemons fail closed instead of opening a `drive` task.
/// `udid`: when `Some`, the daemon must currently control this device or the open is refused.
pub async fn open_task_with_mode(
    socket: &std::path::Path,
    title: &str,
    owner: &str,
    apps: &[String],
    mode: crate::ControlMode,
    udid: Option<&str>,
) -> Result<(TaskOpened, TaskStream), String> {
    let req = Request::TaskOpen {
        title: title.to_owned(),
        owner: owner.to_owned(),
        apps: apps.to_vec(),
        mode,
        udid: udid.map(str::to_owned),
    };
    match open_stream(socket, &req).await.map_err(|e| e.to_string())? {
        (Response::Text { text, .. }, s) => Ok((serde_json::from_str(&text).map_err(|e| e.to_string())?, s)),
        (Response::Error { message, .. }, _) => Err(message),
        (Response::Image { caption, .. }, _) => Err(caption),
    }
}

/// Realtime screen annotation events streamed by the daemon ([`Request::AnnotationEvents`]).
pub struct AnnotationStream {
    reader: tokio::io::BufReader<crate::ipc::OwnedReadHalf>,
    _w: crate::ipc::OwnedWriteHalf,
}

impl AnnotationStream {
    /// Reads the next [`crate::AnnotationEvent`]; returns `None` when the daemon closes the stream.
    pub async fn next(&mut self) -> Option<crate::AnnotationEvent> {
        loop {
            let line = read_line_bounded(&mut self.reader, MAX_REPLY_LINE).await.ok()??;
            if let Ok(e) = serde_json::from_str(&line) {
                return Some(e);
            }
        }
    }
}

/// Subscribes to realtime viewer screen annotations ([`Request::AnnotationEvents`]).
pub async fn annotation_events(socket: &std::path::Path) -> Result<AnnotationStream, String> {
    match open_stream(socket, &Request::AnnotationEvents).await.map_err(|e| e.to_string())? {
        (Response::Text { .. }, s) => Ok(AnnotationStream { reader: s.reader, _w: s._w }),
        (Response::Error { message, .. }, _) => Err(message),
        (Response::Image { caption, .. }, _) => Err(caption),
    }
}

/// Follows a task's events ([`Request::TaskEvents`]). `Err` is a message
pub async fn task_events(socket: &std::path::Path, id: &str) -> Result<TaskStream, String> {
    match open_stream(socket, &Request::TaskEvents { id: id.to_owned() }).await.map_err(|e| e.to_string())? {
        (Response::Text { .. }, s) => Ok(s),
        (Response::Error { message, .. }, _) => Err(message),
        (Response::Image { caption, .. }, _) => Err(caption),
    }
}

/// The id of the active task with `token` ([`Request::TaskCheck`]):
/// - `Ok(Ok(task_id))` when the daemon confirms the task is active;
/// - `Ok(Err(message))` when the daemon explicitly rejects the token (ended or unknown task);
/// - `Err(io::Error)` on transport or framing failure (the daemon could not be reached or closed without replying).
pub async fn task_check(socket: &std::path::Path, token: &str) -> std::io::Result<Result<String, String>> {
    let call = call(socket, &Request::TaskCheck, Some(std::time::Duration::from_secs(10)));
    Ok(match as_task(Some(token.to_owned()), None, call).await? {
        Response::Text { text, .. } => Ok(text),
        Response::Error { message, .. } => Err(message),
        Response::Image { caption, .. } => Err(caption),
    })
}

/// Default timeout for [`daemon_snapshot`] queries (3 minutes, matching CLI / viewer / updater).
pub const SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Decodes a [`Response`] to [`Request::Daemon`] into a typed [`crate::DaemonSnapshot`].
/// Returns `Ok(Ok(snapshot))` on success, `Ok(Err(message))` if the daemon replied with an error or
/// unexpected response, and `Err(io::Error)` (`InvalidData`) on JSON decode failure.
pub fn decode_snapshot(resp: Response) -> std::io::Result<Result<crate::DaemonSnapshot, String>> {
    match resp {
        Response::Text { text, .. } => {
            serde_json::from_str(&text).map(Ok).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }
        Response::Error { message, .. } => Ok(Err(message)),
        Response::Image { .. } => {
            Ok(Err(ictl_l10n::tr!("守护进程返回了意外的响应", "The daemon sent an unexpected response").into()))
        }
    }
}

/// Fetches and decodes the typed [`crate::DaemonSnapshot`] from `socket` (`Request::Daemon`).
/// Returns `Ok(Ok(snapshot))` on success, `Ok(Err(message))` if the daemon replied with an error or
/// unexpected response, and `Err(io::Error)` on transport or JSON decode failure.
pub async fn snapshot(
    socket: &std::path::Path,
    timeout: Option<std::time::Duration>,
) -> std::io::Result<Result<crate::DaemonSnapshot, String>> {
    decode_snapshot(call(socket, &Request::Daemon, timeout).await?)
}

/// Fetches and decodes the typed [`crate::DaemonSnapshot`] from `socket` with a caller-specified timeout,
/// flattening daemon-reported errors into `io::Error::other`.
pub async fn daemon_snapshot_timeout(
    socket: &std::path::Path,
    timeout: std::time::Duration,
) -> std::io::Result<crate::DaemonSnapshot> {
    snapshot(socket, Some(timeout)).await?.map_err(std::io::Error::other)
}

/// Fetches and decodes the typed [`crate::DaemonSnapshot`] from `socket` with [`SNAPSHOT_TIMEOUT`] (3 minutes).
pub async fn daemon_snapshot(socket: &std::path::Path) -> std::io::Result<crate::DaemonSnapshot> {
    daemon_snapshot_timeout(socket, SNAPSHOT_TIMEOUT).await
}

/// Recent tasks ([`Request::TaskList`])
pub async fn task_list(socket: &std::path::Path) -> Result<Vec<TaskInfo>, String> {
    match call(socket, &Request::TaskList, Some(std::time::Duration::from_secs(10))).await.map_err(|e| e.to_string())? {
        Response::Text { text, .. } => serde_json::from_str(&text).map_err(|e| e.to_string()),
        Response::Error { message, .. } => Err(message),
        Response::Image { caption, .. } => Err(caption),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn open_stream_helpers_preserve_buffered_bytes_and_surface_errors() {
        let dir = ictl_fs::short_temp_dir("ps");
        let sock = dir.join("s.sock");
        let listener = crate::ipc::Listener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            // 1. ScreenStream: send streaming reply + immediate frame payload in a single write.
            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = BufReader::new(conn);
            let mut req_line = String::new();
            conn.read_line(&mut req_line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req["op"], "screen_stream");
            assert_eq!(req[EXPECT_UDID], "PHONE-1");
            assert_eq!(req[LOW_BANDWIDTH], true);
            let mut reply = serde_json::to_string(&Response::text("streaming")).unwrap();
            reply.push('\n');
            reply.push_str("FRAME1");
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();
            drop(conn);

            // 2. MjpegStream: return daemon error.
            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = BufReader::new(conn);
            req_line.clear();
            conn.read_line(&mut req_line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req["op"], "mjpeg_stream");
            assert_eq!(req[EXPECT_UDID], "PHONE-2");
            let mut reply = serde_json::to_string(&Response::error("no mjpeg")).unwrap();
            reply.push('\n');
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();
            drop(conn);

            // 3. WdaForward: send streaming reply + immediate payload bytes.
            let (conn, _) = listener.accept().await.unwrap();
            let mut conn = BufReader::new(conn);
            req_line.clear();
            conn.read_line(&mut req_line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req["op"], "wda_forward");
            assert_eq!(req["udid"], "PHONE-3");
            assert!(req.get(EXPECT_UDID).is_none());
            let mut reply = serde_json::to_string(&Response::text("ok")).unwrap();
            reply.push('\n');
            reply.push_str("HTTP/1.1 200 OK");
            conn.get_mut().write_all(reply.as_bytes()).await.unwrap();
        });

        let (mut sr, _sw) = open_screen_stream(&sock, Some("PHONE-1"), true).await.unwrap().unwrap();
        let mut payload = Vec::new();
        sr.read_to_end(&mut payload).await.unwrap();
        assert_eq!(payload, b"FRAME1", "screen stream must preserve bytes buffered past the first reply line");

        let err = open_mjpeg_stream(&sock, Some("PHONE-2")).await.unwrap().unwrap_err();
        assert_eq!(err, "no mjpeg");

        let mut fwd = open_wda_forward(&sock, "PHONE-3").await.unwrap().unwrap();
        let mut fwd_bytes = Vec::new();
        fwd.read_to_end(&mut fwd_bytes).await.unwrap();
        assert_eq!(fwd_bytes, b"HTTP/1.1 200 OK");

        server.await.unwrap();
    }

    /// S6-line: a single reply line exceeding `MAX_REPLY_LINE` (16 MiB) is rejected with an explicit `InvalidData`
    /// error carrying `Delivery::Unknown` + `FailureStage::Reply` (never silently truncated and never `NotSent`);
    /// legitimate replies within the 16 MiB limit succeed, and stream handshake / `TaskStream` lines share the cap.
    #[tokio::test]
    async fn reply_line_over_16mib_returns_unknown_reply_stage_and_never_truncates() {
        assert_eq!(MAX_REPLY_LINE, 16 * 1024 * 1024);

        // 1. Direct helper boundary check: exact `max_bytes` succeeds, `max_bytes + 1` fails with InvalidData.
        let mut exact = BufReader::new(&b"1234\nTAIL"[..]);
        assert_eq!(read_line_bounded(&mut exact, 5).await.unwrap().as_deref(), Some("1234\n"));
        let mut tail = Vec::new();
        exact.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"TAIL", "bounded line reader must preserve bytes after newline");

        let mut over = BufReader::new(&b"12345\n"[..]);
        let err = read_line_bounded(&mut over, 5).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut no_nl_over = BufReader::new(&b"123456"[..]);
        let err = read_line_bounded(&mut no_nl_over, 5).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        // 2. End-to-end `exchange_on_endpoint` against a mock daemon sending > 16 MiB single-line reply.
        let dir = ictl_fs::short_temp_dir("pl");
        let sock = dir.join("s.sock");
        let listener = crate::ipc::Listener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            // Request 1: oversized (> 16 MiB) reply line.
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req_line = String::new();
            BufReader::new(&mut conn).read_line(&mut req_line).await.unwrap();
            let chunk = vec![b'x'; 256 * 1024];
            let _ = conn.write_all(b"{\"text\":\"").await;
            for _ in 0..65 {
                if conn.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = conn.write_all(b"\"}\n").await;
            drop(conn);

            // Request 2: oversized initial stream handshake reply on `open_stream_with_timeout`.
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req_line = String::new();
            BufReader::new(&mut conn).read_line(&mut req_line).await.unwrap();
            let _ = conn.write_all(b"{\"text\":\"").await;
            for _ in 0..65 {
                if conn.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = conn.write_all(b"\"}\n").await;
            drop(conn);
        });

        let err = exchange_on_endpoint(
            &sock,
            &Request::Status,
            Some(std::time::Duration::from_secs(10)),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.source.kind(), std::io::ErrorKind::InvalidData, "unexpected error: {err:?}");
        assert_eq!(err.failure.delivery, Delivery::Unknown, "oversize reply must report Delivery::Unknown");
        assert_eq!(err.failure.stage, FailureStage::Reply, "oversize reply must report FailureStage::Reply");

        let stream_err = open_stream_with_timeout(
            &sock,
            &Request::TaskEvents { id: "t1".into() },
            std::time::Duration::from_secs(10),
        )
        .await
        .err()
        .expect("oversize stream handshake reply must fail");
        assert_eq!(stream_err.kind(), std::io::ErrorKind::InvalidData);

        server.await.unwrap();
    }

    #[test]
    fn decode_snapshot_maps_text_error_image_and_invalid_json() {
        let valid = decode_snapshot(Response::text(r#"{"state":{"state":"ready"}}"#)).unwrap().unwrap();
        assert_eq!(valid.state, crate::DeviceState::Ready);

        let err_msg = decode_snapshot(Response::error("busy")).unwrap().unwrap_err();
        assert_eq!(err_msg, "busy");

        let unexpected = decode_snapshot(Response::Image {
            jpeg_base64: String::new(),
            caption: String::new(),
            geometry: None,
            device: None,
            screen_gen: None,
        })
        .unwrap()
        .unwrap_err();
        assert!(!unexpected.is_empty());

        let bad_json = decode_snapshot(Response::text("{not json")).unwrap_err();
        assert_eq!(bad_json.kind(), std::io::ErrorKind::InvalidData);
    }

    /// `TaskStream::next_event` keeps the stream's framing after the handshake: a partial trailing line and an
    /// oversized line are errors rather than the end, and only a clean close at a line boundary is `Ok(None)`
    #[tokio::test]
    async fn task_stream_next_event_reports_a_broken_stream_instead_of_its_end() {
        let dir = ictl_fs::short_temp_dir("ts");
        let sock = dir.join("s.sock");
        let listener = crate::ipc::Listener::bind(&sock).unwrap();
        let header = serde_json::json!({"t": 1, "seq": 1, "event": "task", "data": {"id": "t1"}}).to_string();
        let step = serde_json::json!({"t": 2, "seq": 2, "event": "step", "data": {"id": 1, "tool": "iphone_status"}})
            .to_string();

        let server = tokio::spawn(async move {
            let hello = serde_json::to_string(&Response::text("streaming")).unwrap() + "\n";
            // 1. The header and one step, then half a line and a closed connection.
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req_line = String::new();
            BufReader::new(&mut conn).read_line(&mut req_line).await.unwrap();
            conn.write_all(format!("{hello}{header}\n").as_bytes()).await.unwrap();
            conn.write_all(format!("{step}\n{{\"t\":3,\"seq\":3,\"ev").as_bytes()).await.unwrap();
            drop(conn);

            // 2. The same, closed cleanly at a line boundary (still no `done` event).
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req_line = String::new();
            BufReader::new(&mut conn).read_line(&mut req_line).await.unwrap();
            conn.write_all(format!("{hello}{header}\n{step}\n").as_bytes()).await.unwrap();
            drop(conn);

            // 3. The header, then a line over the reply line limit.
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req_line = String::new();
            BufReader::new(&mut conn).read_line(&mut req_line).await.unwrap();
            conn.write_all(format!("{hello}{header}\n").as_bytes()).await.unwrap();
            let chunk = vec![b'x'; 256 * 1024];
            let _ = conn.write_all(b"{\"t\":3,\"seq\":3,\"event\":\"step\",\"data\":\"").await;
            for _ in 0..65 {
                if conn.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = conn.write_all(b"\"}\n").await;
            drop(conn);
        });

        let mut stream = task_events(&sock, "t1").await.unwrap();
        assert_eq!(stream.next_event().await.unwrap().unwrap().event, "task");
        assert_eq!(stream.next_event().await.unwrap().unwrap().event, "step");
        let err = stream.next_event().await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "a partial trailing line: {err}");

        let mut stream = task_events(&sock, "t1").await.unwrap();
        assert_eq!(stream.next_event().await.unwrap().unwrap().event, "task");
        assert_eq!(stream.next_event().await.unwrap().unwrap().event, "step");
        assert!(stream.next_event().await.unwrap().is_none(), "a clean close at a line boundary ends the stream");

        let mut stream = task_events(&sock, "t1").await.unwrap();
        assert_eq!(stream.next_event().await.unwrap().unwrap().event, "task");
        let err = stream.next_event().await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "an oversized line: {err}");
        // close the stream so the mock daemon's oversized write ends
        drop(stream);

        server.await.unwrap();
    }
}
