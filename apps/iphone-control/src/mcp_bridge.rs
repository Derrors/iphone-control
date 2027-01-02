//! `iphone-control mcp --url`: the MCP server of another machine's viewer, for clients that only start a command
//! (docs/task-control.md 7.7).
//!
//! Stdio on this side, the viewer's `/mcp` (Streamable HTTP) on the other: each JSON-RPC message read from stdin is
//! posted there, and what comes back (a JSON body, or server-sent events) is written to stdout, one message a line.
//! Requests go out at once and side by side (a tool call may wait for the user a long time); notifications and the
//! answers to the server's own requests go in order, so `notifications/initialized` reaches the server before the
//! next request. The session id and protocol version from `initialize` go along with every message after it, and
//! the session is ended when stdin closes.
//!
//! The address comes from `--url` or `IPHONE_CONTROL_URL`, which `task run --url` gives its command: an agent set
//! up with plain `iphone-control mcp` then works for its task on the other machine without changing anything. With
//! a task's token (`IPHONE_CONTROL_TASK_TOKEN`) only that goes along, so the agent can't control its task;
//! otherwise the login from `IPHONE_CONTROL_VIEWER_TOKEN`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use ictl_protocol as protocol;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;

use crate::remote::{self, Remote};

/// `iphone-control mcp --url <viewer>` on stdin and stdout, forwarding an explicit progressive safety
/// [`protocol::ControlMode`] via [`protocol::CONTROL_MODE_HEADER`] and failing closed if the remote viewer does not
/// advertise [`ictl_mcp::MODE_GUARD_HEADER`].
pub async fn run_with_mode(url: &str, ca: Option<&Path>, control_mode: protocol::ControlMode) -> anyhow::Result<()> {
    let task = std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.trim().is_empty());
    // working for a task: only its token, never the login (which could control the task)
    let login = match task {
        Some(_) => None,
        None => Some(Remote::login_from_env()?),
    };
    let remote = Remote::new(url, ca, login)?;
    bridge_with_limits(
        remote,
        task,
        control_mode,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        MCP_MAX_EVENT,
        MCP_MAX_INPUT_LINE,
    )
    .await
}

/// What `initialize` set up, for the messages after it
#[derive(Default)]
struct Session {
    id: Option<String>,
    version: Option<String>,
    /// Cached original `initialize` JSON-RPC request so the bridge can transparently re-handshake if the remote viewer
    /// restarts or evicts an idle session (HTTP 404).
    init_request: Option<Value>,
    /// Whether the client already sent `notifications/initialized`.
    initialized: bool,
    /// Whether the remote `/mcp` server advertised server-side per-principal device-switch memory
    /// ([`ictl_mcp::SESSION_GUARD_HEADER`]).
    server_session_guard: bool,
    /// Whether the remote `/mcp` server advertised progressive control-mode header support
    /// ([`ictl_mcp::MODE_GUARD_HEADER`]).
    server_mode_guard: bool,
    /// Shared anti-misoperation session-device binding guard used when talking to older remote viewers without
    /// server-side per-principal device memory.
    device_binding: ictl_mcp::DeviceBinding,
}

/// Per-event SSE size cap for `/mcp` responses (screenshots / large element trees can exceed 1 MiB).
const MCP_MAX_EVENT: usize = 32 * 1024 * 1024;
/// Maximum size in bytes of a single JSON-RPC request line read from stdin (S6-line).
/// Exceeds 20-step `iphone_batch` payloads while bounding bridge memory; oversized lines are drained to `\n` (or EOF),
/// answered with a standard JSON-RPC `-32600` error, and the bridge continues serving subsequent lines.
const MCP_MAX_INPUT_LINE: usize = 4 * 1024 * 1024;

enum InputLine {
    Eof,
    Line(String),
    TooLong { limit: usize },
}

async fn read_stdin_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<InputLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if too_long {
                return Ok(InputLine::TooLong { limit: max_bytes });
            }
            if buf.is_empty() {
                return Ok(InputLine::Eof);
            }
            break;
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if too_long || buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Ok(InputLine::TooLong { limit: max_bytes });
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let n = available.len();
        if too_long {
            reader.consume(n);
            continue;
        }
        if buf.len().saturating_add(n) > max_bytes {
            buf.clear();
            buf.shrink_to_fit();
            too_long = true;
            reader.consume(n);
            continue;
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(InputLine::Line(s)),
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
    }
}

/// One MCP client's messages from `input` to the viewer, and its answers to `output`, until `input` ends
#[cfg(test)]
pub async fn bridge<R, W>(remote: Remote, task: Option<String>, input: R, output: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    bridge_with_limits(remote, task, protocol::ControlMode::Drive, input, output, MCP_MAX_EVENT, MCP_MAX_INPUT_LINE)
        .await
}

#[cfg(test)]
async fn bridge_with_max_event<R, W>(
    remote: Remote,
    task: Option<String>,
    input: R,
    output: W,
    max_event: usize,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    bridge_with_limits(remote, task, protocol::ControlMode::Drive, input, output, max_event, MCP_MAX_INPUT_LINE).await
}

async fn bridge_with_limits<R, W>(
    remote: Remote,
    task: Option<String>,
    control_mode: protocol::ControlMode,
    mut input: R,
    output: W,
    max_event: usize,
    max_input_line: usize,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    // one writer: lines from requests answered side by side never mix
    let writer = tokio::spawn(async move {
        let mut out = output;
        while let Some(line) = rx.recv().await {
            out.write_all(line.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
        }
        anyhow::Ok(())
    });
    let link = Arc::new(Link {
        remote,
        task,
        control_mode,
        session: Mutex::default(),
        reinit_lock: tokio::sync::Mutex::new(()),
        tx,
        max_event,
    });
    let mut requests = tokio::task::JoinSet::new();
    loop {
        let line = match read_stdin_line_bounded(&mut input, max_input_line).await? {
            InputLine::Eof => break,
            InputLine::TooLong { limit } => {
                let _ =
                    link.tx.send(rpc_error(Value::Null, -32600, &format!("request line exceeded {limit} byte limit")));
                continue;
            }
            InputLine::Line(line) => line,
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = link.tx.send(rpc_error(Value::Null, -32700, &format!("parse error: {e}")));
                continue;
            }
        };
        if msg["method"] == "initialize" {
            link.session().init_request = Some(msg.clone());
        } else if msg["method"] == "notifications/initialized" {
            link.session().initialized = true;
        }
        let request = msg.get("method").is_some() && msg.get("id").is_some_and(|i| !i.is_null());
        // `initialize` first and alone: what follows needs its session
        if request && msg["method"] != "initialize" {
            let link = link.clone();
            requests.spawn(async move { link.forward(msg).await });
        } else {
            link.forward(msg).await;
        }
        while requests.try_join_next().is_some() {}
    }
    // the client is done: what it still waited for goes with it
    requests.abort_all();
    link.end().await;
    drop(link);
    writer.await??;
    Ok(())
}

struct ForwardError {
    message: String,
    delivery: protocol::Delivery,
    stage: &'static str,
    /// HTTP 404 returned for the exact `mcp-session-id` sent on this request (`Delivery::NotSent`), so a single
    /// re-handshake + retry can match the exact expired session ID without TOCTOU.
    expired_sid: Option<String>,
}

impl From<String> for ForwardError {
    fn from(message: String) -> Self {
        Self { message, delivery: protocol::Delivery::Unknown, stage: "transport", expired_sid: None }
    }
}

fn rebuilt_session_guard_error(message: String) -> ForwardError {
    ForwardError { message, delivery: protocol::Delivery::NotSent, stage: "preflight", expired_sid: None }
}

struct SendOutcome {
    sid: Option<String>,
    version: Option<String>,
    server_session_guard: bool,
    server_mode_guard: bool,
}

enum SendSession<'a> {
    /// Snapshot shared `(id, version)` once and update shared `Session` from response headers / initialize result.
    Shared,
    /// Send without session headers and do not mutate shared `Session`; return `(new_sid, new_version)` to caller.
    Fresh,
    /// Send explicit `(id, version)` headers without reading or mutating shared `Session`.
    Explicit { id: Option<&'a str>, version: Option<&'a str> },
}

struct Link {
    remote: Remote,
    task: Option<String>,
    control_mode: protocol::ControlMode,
    session: Mutex<Session>,
    /// Serializes transparent session re-handshakes so concurrent 404s only trigger one `initialize`.
    reinit_lock: tokio::sync::Mutex<()>,
    tx: UnboundedSender<String>,
    max_event: usize,
}

impl Link {
    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn with_headers(
        &self,
        mut r: reqwest::RequestBuilder,
        sid: Option<&str>,
        version: Option<&str>,
    ) -> reqwest::RequestBuilder {
        if let Some(t) = &self.task {
            r = r.header(protocol::TASK_TOKEN_HEADER, t);
        }
        if !self.control_mode.is_drive() {
            r = r.header(protocol::CONTROL_MODE_HEADER, self.control_mode.as_str());
        }
        if let Some(id) = sid {
            r = r.header("mcp-session-id", id);
        }
        if let Some(v) = version {
            r = r.header("mcp-protocol-version", v);
        }
        r
    }

    fn mode_guard_check(&self, method: &str) -> Result<(), ForwardError> {
        if method == "tools/call" && !self.control_mode.is_drive() && !self.session().server_mode_guard {
            return Err(rebuilt_session_guard_error(ictl_l10n::trf!(
                "远端控制台不支持 --mode {}（版本过旧），已拒绝执行工具以防降级为 drive；请先升级远端 iphone-control",
                "Remote viewer does not support --mode {} (too old); refused tool call to avoid degrading to drive — upgrade the remote iphone-control first",
                self.control_mode
            )));
        }
        Ok(())
    }

    /// Sends one message; a request that fails gets a JSON-RPC error, so the client doesn't wait for ever
    async fn forward(&self, msg: Value) {
        let id = msg.get("method").and(msg.get("id")).cloned().filter(|i| !i.is_null());
        let method = msg["method"].as_str().unwrap_or("");
        let tool_name = (method == "tools/call").then(|| msg["params"]["name"].as_str()).flatten();
        let in_task = self.task.is_some();

        // Fail closed if non-Drive `--mode` is requested against a pre-2E remote viewer that did not advertise
        // `x-iphone-control-mode-guard: 1` during `initialize`.
        let mut res = match self.mode_guard_check(method) {
            Err(err) => Err(err),
            Ok(()) => {
                // If a prior 404 rebuild happened against an older remote viewer without server-side principal memory,
                // keep refusing device-pinned tool calls until the agent observes the screen or selects a device.
                let guard_check = self.session().device_binding.check_tool_call(in_task, tool_name);
                match guard_check {
                    Err(message) => Err(rebuilt_session_guard_error(message)),
                    Ok(()) => self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await,
                }
            }
        };

        // Transparently re-establish an expired remote session (HTTP 404, guaranteed Delivery::NotSent) once.
        // Never retry on 401/403 (invalid credentials) or Delivery::Unknown (side effects may have occurred).
        if let Err(ref e) = res
            && e.delivery == protocol::Delivery::NotSent
            && method != "initialize"
            && method != "notifications/initialized"
            && let Some(expired_sid) = e.expired_sid.as_deref()
            && self.reinitialize(expired_sid).await.is_ok()
        {
            res = match self.mode_guard_check(method) {
                Err(err) => Err(err),
                Ok(()) => {
                    let guard_check = self.session().device_binding.check_tool_call(in_task, tool_name);
                    match guard_check {
                        Err(message) => Err(rebuilt_session_guard_error(message)),
                        Ok(()) => self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await,
                    }
                }
            };
        }
        if let Err(e) = res {
            match id {
                Some(id) => {
                    let reply = if msg["method"] == "tools/call"
                        && (tool_name.is_some_and(ictl_mcp::reports_input) || e.stage == "preflight")
                    {
                        let message = if e.stage == "preflight" {
                            e.message
                        } else {
                            let hint = if e.delivery == protocol::Delivery::NotSent {
                                ictl_l10n::tr!("输入未发出", "The input was not sent")
                            } else {
                                ictl_l10n::tr!(
                                    "未收到远端工具结果；先读屏确认，再决定是否重试",
                                    "No remote tool result; inspect the screen before retrying"
                                )
                            };
                            ictl_l10n::trf!("{}。{hint}", "{}. {hint}", e.message.trim_end_matches(['.', '。']))
                        };
                        json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603,
                            "message": message,
                            "data": {"delivery": e.delivery, "stage": e.stage}
                        }})
                        .to_string()
                    } else {
                        rpc_error(id, -32603, &e.message)
                    };
                    let _ = self.tx.send(reply);
                }
                // a notification has nobody to tell but the log (stdout is the protocol)
                None => eprintln!("iphone-control mcp --url: {}", e.message),
            }
        }
    }

    /// Replays the cached `initialize` + `notifications/initialized` handshake under a single-flight lock so concurrent
    /// expired-session 404s share one new session and never emit duplicate `initialize` replies to stdout.
    /// Shared `Session` is updated only after both steps succeed so concurrent callers never race ahead with a
    /// half-initialized session ID or treat a failed handshake as completed.
    async fn reinitialize(&self, expired_sid: &str) -> Result<(), ForwardError> {
        let _guard = self.reinit_lock.lock().await;
        let (init_req, initialized) = {
            let s = self.session();
            // Another concurrent request already replaced the expired session while we waited on `reinit_lock`.
            if s.id.as_deref().is_some_and(|cur| cur != expired_sid) {
                return Ok(());
            }
            let Some(init_req) = s.init_request.clone() else {
                return Err(ForwardError {
                    message: "no cached initialize request".into(),
                    delivery: protocol::Delivery::NotSent,
                    stage: "transport",
                    expired_sid: None,
                });
            };
            (init_req, s.initialized)
        };
        let init_id = init_req.get("id").cloned().filter(|i| !i.is_null());
        let outcome = self.send_with(&init_req, init_id.as_ref(), false, SendSession::Fresh).await?;
        // An HTTP 200 answering `initialize` with a JSON-RPC error matches the id like a result does: only a result
        // that negotiated a protocol version is a session. A failed handshake sends nothing more on it and leaves the
        // shared session as it was (the old, expired one), so the next 404 tries a handshake again
        let Some(version) = outcome.version.clone() else {
            return Err(ForwardError {
                message: ictl_l10n::tr!(
                    "远端没有完成重新握手（initialize 的回复里没有协议版本）",
                    "The viewer didn't complete the new handshake (its initialize reply named no protocol version)"
                )
                .to_owned(),
                delivery: protocol::Delivery::NotSent,
                stage: "transport",
                expired_sid: None,
            });
        };
        if initialized {
            let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            self.send_with(
                &notif,
                None,
                false,
                SendSession::Explicit { id: outcome.sid.as_deref(), version: Some(version.as_str()) },
            )
            .await?;
        }
        let mut s = self.session();
        s.id = outcome.sid;
        s.version = Some(version);
        let server_guarded = outcome.server_session_guard;
        s.server_session_guard = server_guarded;
        s.server_mode_guard = outcome.server_mode_guard;
        // Against an older viewer without server-side per-principal device memory, require re-observation before
        // sending device-pinned actions if this bridge had already interacted with a device.
        s.device_binding.on_session_rebuilt(self.task.is_some(), server_guarded);
        Ok(())
    }

    async fn send_with(
        &self,
        msg: &Value,
        id: Option<&Value>,
        forward_output: bool,
        mode: SendSession<'_>,
    ) -> Result<SendOutcome, ForwardError> {
        let (sent_sid, sent_version) = match mode {
            SendSession::Shared => {
                let s = self.session();
                (s.id.clone(), s.version.clone())
            }
            SendSession::Fresh => (None, None),
            SendSession::Explicit { id, version } => (id.map(str::to_owned), version.map(str::to_owned)),
        };
        let update_shared = matches!(mode, SendSession::Shared);
        let r = self.remote.request(reqwest::Method::POST, "/mcp");
        let r = self
            .with_headers(r, sent_sid.as_deref(), sent_version.as_deref())
            .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
            .json(msg);
        let resp = r.send().await.map_err(|e| ForwardError {
            delivery: if e.is_connect() || e.is_builder() {
                protocol::Delivery::NotSent
            } else {
                protocol::Delivery::Unknown
            },
            message: format!("{}: {e}", self.remote.base()),
            stage: "transport",
            expired_sid: None,
        })?;
        let resp_sid = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let server_session_guard = resp
            .headers()
            .get(ictl_mcp::SESSION_GUARD_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "1");
        let server_mode_guard = resp
            .headers()
            .get(ictl_mcp::MODE_GUARD_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "1");
        if update_shared {
            let mut s = self.session();
            if let Some(sid) = &resp_sid {
                s.id = Some(sid.clone());
            }
            if msg["method"] == "initialize" || server_session_guard {
                s.server_session_guard = server_session_guard;
            }
            if msg["method"] == "initialize" || server_mode_guard {
                s.server_mode_guard = server_mode_guard;
            }
        }
        if resp.status() == reqwest::StatusCode::ACCEPTED {
            return missing_reply(id).map(|()| SendOutcome {
                sid: resp_sid,
                version: None,
                server_session_guard,
                server_mode_guard,
            });
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let not_sent = resp
                .headers()
                .get(protocol::NOT_SENT_HEADER)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim() == "1");
            let delivery = match status.as_u16() {
                401 | 403 | 404 => protocol::Delivery::NotSent,
                429 | 503 if not_sent => protocol::Delivery::NotSent,
                _ => protocol::Delivery::Unknown,
            };
            let expired_sid = (status == reqwest::StatusCode::NOT_FOUND).then_some(sent_sid).flatten();
            return Err(ForwardError {
                message: remote::failure(resp).await,
                delivery,
                stage: "transport",
                expired_sid,
            });
        }
        let initialize = msg["method"] == "initialize";
        let tool_name = (msg["method"] == "tools/call").then(|| msg["params"]["name"].as_str()).flatten();
        let mut resp_version: Option<String> = None;
        let mut pass = |v: Value| {
            if initialize && let Some(version) = v["result"]["protocolVersion"].as_str() {
                if update_shared {
                    self.session().version = Some(version.to_owned());
                }
                resp_version = Some(version.to_owned());
            }
            let answered = id.is_some_and(|id| v.get("id") == Some(id) && v.get("method").is_none());
            if answered
                && update_shared
                && let Some(tool) = tool_name
                && v.get("error").is_none()
                && v["result"]["isError"].as_bool() != Some(true)
            {
                self.session().device_binding.on_tool_succeeded(tool);
            }
            if forward_output {
                let _ = self.tx.send(v.to_string());
            }
            answered
        };
        let sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.starts_with("text/event-stream"));
        if sse {
            let mut events = remote::Events::with_max_event(resp, self.max_event);
            loop {
                match events.next_raw().await {
                    Ok(Some((_, data))) => {
                        // the answer to this request ends it; what came before (progress, the server's requests) went too
                        if let Ok(v) = serde_json::from_str::<Value>(&data)
                            && pass(v)
                        {
                            return Ok(SendOutcome {
                                sid: resp_sid,
                                version: resp_version,
                                server_session_guard,
                                server_mode_guard,
                            });
                        }
                    }
                    Ok(None) => break,
                    Err(e) => return Err(ForwardError::from(e.to_string())),
                }
            }
            return missing_reply(id).map(|()| SendOutcome {
                sid: resp_sid,
                version: resp_version,
                server_session_guard,
                server_mode_guard,
            });
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            return missing_reply(id).map(|()| SendOutcome {
                sid: resp_sid,
                version: resp_version,
                server_session_guard,
                server_mode_guard,
            });
        }
        let reply = serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?;
        let mut answered = false;
        match reply {
            Value::Array(messages) => {
                for message in messages {
                    answered |= pass(message);
                }
            }
            message => answered = pass(message),
        }
        if answered {
            Ok(SendOutcome { sid: resp_sid, version: resp_version, server_session_guard, server_mode_guard })
        } else {
            missing_reply(id).map(|()| SendOutcome {
                sid: resp_sid,
                version: resp_version,
                server_session_guard,
                server_mode_guard,
            })
        }
    }

    /// Ends the session on the viewer (best effort)
    async fn end(&self) {
        let (sid, version) = {
            let s = self.session();
            (s.id.clone(), s.version.clone())
        };
        if sid.is_none() {
            return;
        }
        let r =
            self.with_headers(self.remote.request(reqwest::Method::DELETE, "/mcp"), sid.as_deref(), version.as_deref());
        let _ = r.timeout(std::time::Duration::from_secs(3)).send().await;
    }
}

/// Notifications and client responses have no corresponding JSON-RPC response.
fn missing_reply(id: Option<&Value>) -> Result<(), ForwardError> {
    if id.is_some() {
        Err(ictl_l10n::tr!(
            "控制台关闭了响应，没有对应的 JSON-RPC 回复",
            "viewer closed the response without a matching JSON-RPC reply"
        )
        .to_owned()
        .into())
    } else {
        Ok(())
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn rejected_or_unreachable_input_is_not_sent_but_a_gateway_failure_is_unknown() {
        for (status, delivery) in [
            (None, "not_sent"),
            (Some(401), "not_sent"),
            (Some(403), "not_sent"),
            (Some(404), "not_sent"),
            (Some(502), "unknown"),
        ] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", server.local_addr().unwrap());
            if let Some(status) = status {
                tokio::spawn(async move {
                    let (mut socket, _) = server.accept().await.unwrap();
                    let mut buf = [0; 4096];
                    assert!(socket.read(&mut buf).await.unwrap() > 0);
                    socket
                        .write_all(format!("HTTP/1.1 {status} Error\r\nContent-Length: 0\r\n\r\n").as_bytes())
                        .await
                        .unwrap();
                });
            } else {
                drop(server);
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let link = Link {
                remote: Remote::new(&url, None, None).unwrap(),
                task: None,
                control_mode: protocol::ControlMode::Drive,
                session: Mutex::default(),
                reinit_lock: tokio::sync::Mutex::new(()),
                tx,
                max_event: MCP_MAX_EVENT,
            };
            link.forward(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"iphone_tap"}})).await;
            let reply: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(reply["error"]["data"]["delivery"], delivery);
        }
    }

    #[tokio::test]
    async fn interrupted_tool_reply_reports_unknown_instead_of_hanging_or_retrying() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let link = Link {
            remote: Remote::new(&url, None, None).unwrap(),
            task: None,
            control_mode: protocol::ControlMode::Drive,
            session: Mutex::default(),
            reinit_lock: tokio::sync::Mutex::new(()),
            tx,
            max_event: MCP_MAX_EVENT,
        };
        link.forward(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"iphone_tap"}})).await;
        let reply: Value = serde_json::from_str(&rx.try_recv().expect("client must receive a terminal reply")).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["data"]["delivery"], "unknown");
        peer.await.unwrap();
    }

    /// `iphone-control mcp --url`: stdio on one side, this viewer's /mcp on the other; with the login, and with a
    /// task's token alone (which lists the confirm tool)
    #[tokio::test]
    async fn a_stdio_client_reaches_mcp_over_http_through_the_bridge() {
        use tokio::io::BufReader;
        let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = temp.path().join("daemon.sock");
        let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        // a daemon that knows one active task, with the token `good`
        tokio::spawn(async move {
            while let Ok((mut peer, _)) = daemon.accept().await {
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = if req["task"] == "good" {
                    protocol::Response::text("t1")
                } else {
                    protocol::Response::error("no such task")
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            }
        });
        let login = "o".repeat(64);
        let url = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();

        for (login, task, confirm) in [(Some(login), None, false), (None, Some("good".to_owned()), true)] {
            let remote = Remote::new(&url, None, login).unwrap();
            let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
            let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
            let bridge = tokio::spawn(bridge(remote, task, BufReader::new(from_client), to_client));
            let mut answers = BufReader::new(from_bridge).lines();
            let mut say = async |line: &str| to_bridge.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            say(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#).await;
            let a: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(a["id"], 1, "{a}");
            assert!(a["result"]["serverInfo"].is_object(), "{a}");
            say(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
            say(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
            let a: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            let names: Vec<&str> =
                a["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
            assert!(names.contains(&"iphone_tap"), "{names:?}");
            assert_eq!(names.contains(&"iphone_confirm"), confirm, "the confirm tool only in a task");
            // a broken line gets an error instead of silence
            say("not json").await;
            let a: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(a["error"]["code"], -32700);
            drop(to_bridge);
            bridge.await.unwrap().unwrap();
        }

        // a wrong login: the request gets an error, not a hang
        let remote = Remote::new(&url, None, Some("nope".into())).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
        let line = BufReader::new(from_bridge).lines().next_line().await.unwrap().unwrap();
        let a: Value = serde_json::from_str(&line).unwrap();
        assert!(
            a["id"] == 7 && a["error"]["message"].as_str().is_some_and(|m| m.contains("登录") || m.contains("login")),
            "{a}"
        );
        drop(to_bridge);
        bridge.await.unwrap().unwrap();
    }

    /// Minimal HTTP/1.1 request reader for mock `/mcp` servers in tests.
    async fn read_http_post(socket: &mut tokio::net::TcpStream) -> (String, Value) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP request");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = if content_len > 0 {
            serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap()
        } else {
            Value::Null
        };
        (headers, body)
    }

    fn header_value(headers: &str, name: &str) -> Option<String> {
        headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
        })
    }

    /// Writes one HTTP/1.1 response with `Connection: close` so `reqwest`'s pool never reuses a mock socket that
    /// handles only a single request.
    async fn write_http_response(socket: &mut tokio::net::TcpStream, status: &str, extra_headers: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\n{extra_headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    /// When a viewer restarts or evicts an idle session (HTTP 404 with `Delivery::NotSent`), the bridge transparently
    /// replays `initialize` + `notifications/initialized` once under a single-flight lock (never emitting a duplicate
    /// `initialize` reply on stdout) and retries the failed call on the fresh session.
    #[tokio::test]
    async fn expired_session_triggers_single_flight_rehandshake_and_retries_safely() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_srv = init_count.clone();
        let active_sid = Arc::new(Mutex::new(String::new()));
        let active_sid_srv = active_sid.clone();
        let expire_first = Arc::new(AtomicUsize::new(0));
        let expire_first_srv = expire_first.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let init_count = init_count_srv.clone();
                let active_sid = active_sid_srv.clone();
                let expire_first = expire_first_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    if method == "initialize" {
                        let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                        let sid = format!("sess-{n}");
                        *active_sid.lock().unwrap() = sid.clone();
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                        })
                        .to_string();
                        let extra = format!("Content-Type: application/json\r\nmcp-session-id: {sid}\r\n");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    } else if method == "notifications/initialized" {
                        write_http_response(&mut socket, "202 Accepted", "", "").await;
                    } else {
                        let sid = header_value(&headers, "mcp-session-id");
                        // Simulate sess-1 having expired on the server before any tool call arrives.
                        if sid.as_deref() == Some("sess-1") {
                            expire_first.fetch_add(1, Ordering::SeqCst);
                            write_http_response(&mut socket, "404 Not Found", "", "Not Found: Session not found").await;
                            return;
                        }
                        let cur = active_sid.lock().unwrap().clone();
                        assert_eq!(sid.as_deref(), Some(cur.as_str()));
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"content": [{"type": "text", "text": format!("ok-on-{cur}")}]}
                        })
                        .to_string();
                        write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply).await;
                    }
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();

        to_bridge
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
            .await
            .unwrap();
        let init_reply: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_reply["id"], 1);
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        // Send two concurrent requests while sess-1 is expired.
        to_bridge
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_tap\"}}\n",
            )
            .await
            .unwrap();
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n").await.unwrap();

        let mut got = Vec::new();
        for _ in 0..2 {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), answers.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            got.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        let mut ids: Vec<i64> = got.iter().map(|v| v["id"].as_i64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, vec![2, 3], "stdout must receive only the two retried replies, never a duplicate initialize");
        for v in &got {
            assert_eq!(v["result"]["content"][0]["text"], "ok-on-sess-2", "{v}");
        }
        assert!(expire_first.load(Ordering::SeqCst) >= 1, "expired sess-1 was hit");
        assert_eq!(init_count.load(Ordering::SeqCst), 2, "initial handshake + single-flight re-handshake only");

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }

    /// HTTP 401 (revoked/invalid login token) must NEVER trigger a re-handshake loop even when a session existed.
    #[tokio::test]
    async fn wrong_login_401_never_rehandshakes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_srv = init_count.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let init_count = init_count_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    if body["method"] == "initialize" {
                        init_count.fetch_add(1, Ordering::SeqCst);
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                        })
                        .to_string();
                        write_http_response(
                            &mut socket,
                            "200 OK",
                            "Content-Type: application/json\r\nmcp-session-id: sess-1\r\n",
                            &reply,
                        )
                        .await;
                    } else {
                        write_http_response(&mut socket, "401 Unauthorized", "", "").await;
                    }
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();

        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
        let _init: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        to_bridge
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_tap\"}}\n",
            )
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["error"]["data"]["delivery"], "not_sent");
        assert_eq!(init_count.load(Ordering::SeqCst), 1, "401 must not trigger re-initialize");

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }

    /// If `notifications/initialized` fails during a re-handshake, the half-initialized session ID must NOT replace
    /// the shared session; subsequent requests must still see the old expired ID and cleanly re-handshake again.
    #[tokio::test]
    async fn failed_rehandshake_initialized_never_exposes_half_initialized_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_srv = init_count.clone();
        let saw_zombie_call = Arc::new(AtomicUsize::new(0));
        let saw_zombie_call_srv = saw_zombie_call.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let init_count = init_count_srv.clone();
                let saw_zombie_call = saw_zombie_call_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    let sid = header_value(&headers, "mcp-session-id");
                    if method == "initialize" {
                        let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                        let new_sid = format!("sess-{n}");
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                        })
                        .to_string();
                        let extra = format!("Content-Type: application/json\r\nmcp-session-id: {new_sid}\r\n");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    } else if method == "notifications/initialized" {
                        if sid.as_deref() == Some("sess-2") {
                            write_http_response(&mut socket, "500 Internal Server Error", "", "").await;
                        } else {
                            write_http_response(&mut socket, "202 Accepted", "", "").await;
                        }
                    } else if sid.as_deref() == Some("sess-1") {
                        write_http_response(&mut socket, "404 Not Found", "", "Not Found: Session not found").await;
                    } else if sid.as_deref() == Some("sess-2") {
                        saw_zombie_call.fetch_add(1, Ordering::SeqCst);
                        write_http_response(&mut socket, "400 Bad Request", "", "").await;
                    } else {
                        assert_eq!(sid.as_deref(), Some("sess-3"));
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"content": [{"type": "text", "text": "ok-on-sess-3"}]}
                        })
                        .to_string();
                        write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply).await;
                    }
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();

        to_bridge
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
            .await
            .unwrap();
        let _init: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        // First call triggers re-handshake into sess-2 whose notifications/initialized fails with 500.
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n").await.unwrap();
        let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["id"], 2);
        assert!(r2["error"].is_object(), "failed re-handshake must fail the request: {r2}");
        // Next call must NOT use half-initialized sess-2; it hits sess-1 (404) and re-handshakes cleanly into sess-3.
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n").await.unwrap();
        let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["id"], 3);
        assert_eq!(r3["result"]["content"][0]["text"], "ok-on-sess-3", "{r3}");
        assert_eq!(saw_zombie_call.load(Ordering::SeqCst), 0, "zombie half-initialized sess-2 must never be sent");
        assert_eq!(init_count.load(Ordering::SeqCst), 3);

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }

    /// Against an older remote viewer that does NOT advertise `X-Iphone-Control-Session-Guard: 1`, once the bridge
    /// has already interacted with a device, an HTTP 404 session rebuild must refuse transparent replay of
    /// device-pinned actions (`Delivery::NotSent`, `stage: "preflight"`) and keep blocking blind retries until an
    /// observing tool (e.g. `iphone_status`) or `iphone_select_device` runs on the rebuilt session.
    #[tokio::test]
    async fn expired_session_on_legacy_viewer_blocks_mutating_replay_until_reobserved() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_count_srv = init_count.clone();
        let tap_reached_server = Arc::new(AtomicUsize::new(0));
        let tap_reached_srv = tap_reached_server.clone();
        let expire_sess1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let expire_srv = expire_sess1.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let init_count = init_count_srv.clone();
                let tap_reached = tap_reached_srv.clone();
                let expire = expire_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    let sid = header_value(&headers, "mcp-session-id");
                    if method == "initialize" {
                        let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                        let new_sid = format!("sess-{n}");
                        let reply = json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "old", "version": "1"}}
                        })
                        .to_string();
                        // Intentionally omit X-Iphone-Control-Session-Guard to simulate an older viewer.
                        let extra = format!("Content-Type: application/json\r\nmcp-session-id: {new_sid}\r\n");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    } else if method == "notifications/initialized" {
                        write_http_response(&mut socket, "202 Accepted", "", "").await;
                    } else if sid.as_deref() == Some("sess-1") && expire.load(Ordering::SeqCst) {
                        write_http_response(&mut socket, "404 Not Found", "", "Not Found: Session not found").await;
                    } else {
                        let tool = body["params"]["name"].as_str().unwrap_or("");
                        if tool == "iphone_tap" {
                            tap_reached.fetch_add(1, Ordering::SeqCst);
                        }
                        let reply = json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "result": {"content": [{"type": "text", "text": format!("ok-{tool}-on-{}", sid.unwrap_or_default())}]}
                        })
                        .to_string();
                        write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply).await;
                    }
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();
        let mut send = async |line: &str| {
            to_bridge.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        };

        send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).await;
        let _init: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;

        // 1. Observe a device on sess-1 -> marks `had_device_session = true`.
        send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"iphone_screenshot","arguments":{}}}"#)
            .await;
        let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["result"]["content"][0]["text"], "ok-iphone_screenshot-on-sess-1");

        // 2. sess-1 expires on the older viewer; client calls iphone_tap -> bridge re-handshakes to sess-2
        //    but REFUSES to replay iphone_tap so it cannot land on a different phone.
        expire_sess1.store(true, Ordering::SeqCst);
        send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"iphone_tap","arguments":{"x":1,"y":2}}}"#).await;
        let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["id"], 3);
        assert_eq!(r3["error"]["data"]["delivery"], "not_sent");
        assert_eq!(r3["error"]["data"]["stage"], "preflight");
        assert_eq!(tap_reached_server.load(Ordering::SeqCst), 0, "tap must not replay on rebuilt legacy session");
        assert_eq!(init_count.load(Ordering::SeqCst), 2, "re-handshake still re-established sess-2");

        // 3. A blind retry of iphone_tap (or iphone_batch) without first observing is STILL refused.
        send(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"iphone_batch","arguments":{"steps":[]}}}"#).await;
        let r4: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r4["error"]["data"]["delivery"], "not_sent");
        assert_eq!(r4["error"]["data"]["stage"], "preflight");

        // 4. Read-only iphone_status succeeds on sess-2 and clears the rebuild guard, unblocking subsequent iphone_tap.
        send(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"iphone_status","arguments":{}}}"#)
            .await;
        let r5: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r5["result"]["content"][0]["text"], "ok-iphone_status-on-sess-2");

        send(r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"iphone_tap","arguments":{"x":1,"y":2}}}"#).await;
        let r6: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r6["result"]["content"][0]["text"], "ok-iphone_tap-on-sess-2");
        assert_eq!(tap_reached_server.load(Ordering::SeqCst), 1);

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }

    /// End-to-end test across `mcp_bridge` + real `ictl_viewer::serve_test_mcp` restart:
    /// Viewer #1 observes PHONE-A (persisting principal fingerprint to `mcp-devices.json`); Viewer #1 is replaced by
    /// Viewer #2 on the same `data_dir` while the daemon switches to IPAD-B. The next `iphone_tap` hits HTTP 404,
    /// re-handshakes cleanly, and Viewer #2 rejects the tap with `delivery=not_sent`, `stage=preflight`, naming both
    /// PHONE-A and IPAD-B until the client observes IPAD-B.
    #[tokio::test]
    async fn viewer_restart_preserves_device_switch_guard_end_to_end_through_bridge() {
        use tokio::io::BufReader;

        let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = temp.path().join("daemon.sock");
        let daemon_listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let active_dev = Arc::new(Mutex::new(("PHONE-A".to_owned(), "iPhone".to_owned(), "usb:1".to_owned())));
        let active_dev_srv = active_dev.clone();
        let tap_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tap_count_srv = tap_count.clone();
        let daemon = tokio::spawn(async move {
            while let Ok((mut peer, _)) = daemon_listener.accept().await {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let op = if req["op"] == protocol::ON_ENDPOINT {
                    req["request"]["op"].as_str().unwrap().to_owned()
                } else {
                    req["op"].as_str().unwrap().to_owned()
                };
                let (udid, name, ep) = active_dev_srv.lock().unwrap().clone();
                let reply = match op.as_str() {
                    "daemon" => protocol::Response::text(
                        json!({"device": {"udid": udid, "name": name}, "endpoint_id": ep}).to_string(),
                    ),
                    "status" => protocol::Response::text(format!("Ready on {udid}"))
                        .with_device(Some(protocol::ResponseDevice { udid, name })),
                    "tap" => {
                        tap_count_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        protocol::Response::text(format!("Tapped {udid}"))
                    }
                    "alert_check" => protocol::Response::text(""),
                    other => protocol::Response::error(format!("unexpected op {other}")),
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            }
        });

        let login = "o".repeat(64);
        let viewer1_url = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
        let viewer1_addr = viewer1_url.strip_prefix("http://").unwrap().to_owned();

        // Thin TCP proxy on a stable port whose upstream switches from Viewer #1 to Viewer #2 to simulate a real
        // viewer process restart at the same URL.
        let upstream = Arc::new(Mutex::new(viewer1_addr));
        let upstream_srv = upstream.clone();
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let proxy = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = proxy_listener.accept().await {
                let target = upstream_srv.lock().unwrap().clone();
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(&target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });

        let remote = Remote::new(&proxy_url, None, Some(login.clone())).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();
        let mut send = async |line: &str| {
            to_bridge.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        };

        send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#).await;
        let _init: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;

        // 1. Observe PHONE-A via Viewer #1 -> persisted to `mcp-devices.json`.
        send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"iphone_status","arguments":{}}}"#)
            .await;
        let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(r2["result"]["isError"], true, "{r2}");

        // 2. Restart viewer (start fresh Viewer #2 against the SAME temp data_dir) and switch daemon to IPAD-B.
        *active_dev.lock().unwrap() = ("IPAD-B".into(), "iPad".into(), "usb:2".into());
        let viewer2_url = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
        *upstream.lock().unwrap() = viewer2_url.strip_prefix("http://").unwrap().to_owned();

        // 3. Tap hits HTTP 404 on Viewer #2 -> bridge single-flight re-handshakes (sees Session-Guard header)
        //    -> replays to Viewer #2 -> Viewer #2 inherited PHONE-A from disk and BLOCKS the tap with both labels!
        send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"iphone_tap","arguments":{"x":10,"y":20}}}"#).await;
        let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["result"]["isError"], true, "{r3}");
        assert_eq!(r3["result"]["structuredContent"]["delivery"], "not_sent");
        assert_eq!(r3["result"]["structuredContent"]["stage"], "preflight");
        let text = r3["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("PHONE-A") && text.contains("IPAD-B"), "{text}");
        assert_eq!(tap_count.load(std::sync::atomic::Ordering::SeqCst), 0, "tap must never reach IPAD-B");

        // 4. Observe IPAD-B -> gets switch notice and updates binding -> next tap succeeds on IPAD-B.
        send(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"iphone_status","arguments":{}}}"#)
            .await;
        let r4: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        let status_text = r4["result"]["content"][0]["text"].as_str().unwrap();
        assert!(status_text.contains("PHONE-A") && status_text.contains("IPAD-B"), "{status_text}");

        send(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"iphone_tap","arguments":{"x":10,"y":20}}}"#).await;
        let r5: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(r5["result"]["isError"], true, "{r5}");
        assert_eq!(tap_count.load(std::sync::atomic::Ordering::SeqCst), 1);

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        proxy.abort();
        daemon.abort();
    }

    #[tokio::test]
    async fn sse_mcp_response_larger_than_1mib_succeeds_and_oversize_returns_explicit_rpc_error() {
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let big_payload = "A".repeat(1_500_000); // 1.5 MiB > old 1 MiB limit
        let big_for_srv = big_payload.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let big = big_for_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let id = body["id"].clone();
                    let method = body["method"].as_str().unwrap_or("");
                    if method == "tools/call" {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"content": [{"type": "text", "text": big}]}
                        });
                        let sse = format!("data: {reply}\n\n");
                        write_http_response(&mut socket, "200 OK", "Content-Type: text/event-stream\r\n", &sse).await;
                    } else {
                        let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}}).to_string();
                        write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply).await;
                    }
                });
            }
        });

        // 1. Default bridge (32 MiB cap) delivers a 1.5 MiB SSE MCP tool reply intact.
        let remote1 = Remote::new(&url, None, None).unwrap();
        let (mut to_b1, from_c1) = tokio::io::duplex(4 * 1024 * 1024);
        let (to_c1, from_b1) = tokio::io::duplex(4 * 1024 * 1024);
        let task1 = tokio::spawn(bridge(remote1, None, BufReader::new(from_c1), to_c1));
        let mut answers1 = BufReader::new(from_b1).lines();
        to_b1
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_screenshot\",\"arguments\":{}}}\n")
            .await
            .unwrap();
        let r1: Value = serde_json::from_str(&answers1.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["content"][0]["text"].as_str(), Some(big_payload.as_str()));
        drop(to_b1);
        task1.await.unwrap().unwrap();

        // 2. When an SSE event exceeds the configured cap, bridge returns an explicit JSON-RPC -32603 error
        // (never silently hanging or disconnecting) and continues serving subsequent requests on the same bridge.
        let remote2 = Remote::new(&url, None, None).unwrap();
        let (mut to_b2, from_c2) = tokio::io::duplex(64 * 1024);
        let (to_c2, from_b2) = tokio::io::duplex(64 * 1024);
        let task2 = tokio::spawn(bridge_with_max_event(remote2, None, BufReader::new(from_c2), to_c2, 1024));
        let mut answers2 = BufReader::new(from_b2).lines();
        to_b2
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_screenshot\",\"arguments\":{}}}\n")
            .await
            .unwrap();
        let r2: Value = serde_json::from_str(&answers2.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["error"]["code"], -32603, "oversize must return explicit JSON-RPC error: {r2}");
        let msg = r2["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("1024"), "error message should report the byte limit: {msg}");

        // Follow-up request on the same bridge still succeeds.
        to_b2.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n").await.unwrap();
        let r3: Value = serde_json::from_str(&answers2.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["id"], 3);
        assert_eq!(r3["result"]["ok"], true, "bridge must stay alive after SSE oversize error: {r3}");

        drop(to_b2);
        task2.await.unwrap().unwrap();
        server.abort();
    }

    /// S6-line: an oversized stdin request line (> 4 MiB) is drained cleanly up to the next `\n` (or EOF), answered
    /// with a standard JSON-RPC `-32600` error, and the bridge continues serving subsequent valid requests without
    /// disconnecting.
    #[tokio::test]
    async fn stdin_line_over_4mib_emits_rpc_error_and_continues_serving_next_request() {
        use tokio::io::BufReader;

        assert_eq!(MCP_MAX_INPUT_LINE, 4 * 1024 * 1024);

        // Direct boundary checks: exact `max_bytes` passes (both `\n`-terminated and EOF), `max_bytes + 1` drains to
        // `\n` without losing the following line.
        let mut exact_nl = BufReader::new(&b"1234\nNEXT"[..]);
        assert!(matches!(read_stdin_line_bounded(&mut exact_nl, 5).await.unwrap(), InputLine::Line(s) if s == "1234"));
        assert!(matches!(read_stdin_line_bounded(&mut exact_nl, 5).await.unwrap(), InputLine::Line(s) if s == "NEXT"));
        assert!(matches!(read_stdin_line_bounded(&mut exact_nl, 5).await.unwrap(), InputLine::Eof));

        let mut exact_eof = BufReader::new(&b"12345"[..]);
        assert!(
            matches!(read_stdin_line_bounded(&mut exact_eof, 5).await.unwrap(), InputLine::Line(s) if s == "12345")
        );

        let mut over_then_ok = BufReader::new(&b"12345\nOK\n"[..]);
        assert!(matches!(
            read_stdin_line_bounded(&mut over_then_ok, 5).await.unwrap(),
            InputLine::TooLong { limit: 5 }
        ));
        assert!(
            matches!(read_stdin_line_bounded(&mut over_then_ok, 5).await.unwrap(), InputLine::Line(s) if s == "OK")
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let reply =
                        json!({"jsonrpc": "2.0", "id": body["id"], "result": {"method": body["method"]}}).to_string();
                    write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply).await;
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(256 * 1024);
        let (to_client, from_bridge) = tokio::io::duplex(64 * 1024);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();

        // 1) Write a > 4 MiB single line followed immediately by a valid JSON-RPC request in a writer task so the
        // 256 KiB duplex buffer drains incrementally as `read_stdin_line_bounded` discards the oversized line;
        // 2) Then send an exact 4 MiB valid JSON-RPC request (`id: 10`);
        // 3) Finally send a trailing > 4 MiB line terminated by EOF without a trailing newline.
        let (exact_go_tx, exact_go_rx) = tokio::sync::oneshot::channel::<()>();
        let (eof_go_tx, eof_go_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn(async move {
            let chunk = vec![b'A'; 64 * 1024];
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"params\":\"").await.unwrap();
            for _ in 0..65 {
                to_bridge.write_all(&chunk).await.unwrap();
            }
            to_bridge.write_all(b"\"}\n").await.unwrap();
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n").await.unwrap();

            let _ = exact_go_rx.await;
            let prefix = b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/list\",\"params\":{\"pad\":\"";
            let suffix = b"\"}}\n";
            let pad_len = MCP_MAX_INPUT_LINE - prefix.len() - suffix.len();
            to_bridge.write_all(prefix).await.unwrap();
            let mut rem = pad_len;
            while rem > 0 {
                let n = rem.min(chunk.len());
                to_bridge.write_all(&chunk[..n]).await.unwrap();
                rem -= n;
            }
            to_bridge.write_all(suffix).await.unwrap();

            let _ = eof_go_rx.await;
            for _ in 0..65 {
                to_bridge.write_all(&chunk).await.unwrap();
            }
            drop(to_bridge);
        });

        let r1: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1["id"], Value::Null);
        assert_eq!(r1["error"]["code"], -32600, "oversize stdin line must return JSON-RPC -32600: {r1}");
        assert!(
            r1["error"]["message"].as_str().unwrap_or_default().contains(&MCP_MAX_INPUT_LINE.to_string()),
            "error should report the byte limit: {r1}"
        );

        let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["method"], "tools/list", "valid request after oversized line must succeed: {r2}");

        let _ = exact_go_tx.send(());
        let r_exact: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r_exact["id"], 10, "exact 4 MiB valid request line must be accepted: {r_exact}");
        assert_eq!(r_exact["result"]["method"], "tools/list");

        let _ = eof_go_tx.send(());
        let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["id"], Value::Null);
        assert_eq!(r3["error"]["code"], -32600, "oversize line at EOF must also return -32600: {r3}");

        assert!(answers.next_line().await.unwrap().is_none(), "bridge must exit cleanly after EOF");
        writer.await.unwrap();
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }

    /// PR-2C homologous behavior comparison matrix: drives the exact same scenario matrix (first observation,
    /// mid-session device switch, 404 session rebuild, explicit `iphone_select_device` including select-then-404)
    /// across `ictl-mcp` directly, `mcp_bridge` with a guarded viewer, and `mcp_bridge` with a legacy pre-guard
    /// server, asserting 100% identical allow/block decisions and `not_sent`/`preflight` metadata.
    #[tokio::test]
    async fn ictl_mcp_and_mcp_bridge_session_guard_matrix_matches_100_percent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::BufReader;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Decision {
            Allowed,
            BlockedPreflightNotSent,
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        struct MatrixResult {
            first_observe_then_tap: Decision,
            switch_tap_blocked: Decision,
            reobserve_then_tap: Decision,
            rebuild_404_switched_tap_blocked: Decision,
            rebuild_404_select_then_tap: Decision,
            select_then_rebuild_404_then_tap: Decision,
            fresh_rebuild_404_then_tap: Decision,
        }

        // Helper: run a mock daemon socket controlled by `active_dev`.
        async fn spawn_mock_daemon(
            socket: &Path,
            active_dev: Arc<Mutex<(String, String, String)>>,
        ) -> (tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
            let listener = ictl_protocol::ipc::Listener::bind(socket).unwrap();
            let taps = Arc::new(AtomicUsize::new(0));
            let taps_srv = taps.clone();
            let handle = tokio::spawn(async move {
                while let Ok((mut peer, _)) = listener.accept().await {
                    let mut line = String::new();
                    if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                        continue;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let op = if req["op"] == protocol::ON_ENDPOINT {
                        req["request"]["op"].as_str().unwrap().to_owned()
                    } else {
                        req["op"].as_str().unwrap().to_owned()
                    };
                    let (udid, name, ep) = active_dev.lock().unwrap().clone();
                    let reply = match op.as_str() {
                        "daemon" => protocol::Response::text(
                            json!({"device": {"udid": udid, "name": name}, "endpoint_id": ep}).to_string(),
                        ),
                        "status" => protocol::Response::text(format!("Ready on {udid}"))
                            .with_device(Some(protocol::ResponseDevice { udid, name })),
                        "select_device" => protocol::Response::text("Switched"),
                        "tap" => {
                            taps_srv.fetch_add(1, Ordering::SeqCst);
                            protocol::Response::text(format!("Tapped {udid}"))
                        }
                        "alert_check" => protocol::Response::text(""),
                        other => protocol::Response::error(format!("unexpected op {other}")),
                    };
                    let _ = peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await;
                }
            });
            (handle, taps)
        }

        fn classify_rpc_reply(v: &Value) -> Decision {
            if v.get("error").is_some() {
                assert_eq!(v["error"]["data"]["delivery"], "not_sent", "{v}");
                assert_eq!(v["error"]["data"]["stage"], "preflight", "{v}");
                Decision::BlockedPreflightNotSent
            } else if v["result"]["isError"].as_bool() == Some(true) {
                assert_eq!(v["result"]["structuredContent"]["delivery"], "not_sent", "{v}");
                assert_eq!(v["result"]["structuredContent"]["stage"], "preflight", "{v}");
                Decision::BlockedPreflightNotSent
            } else {
                Decision::Allowed
            }
        }

        // 1. Direct `ictl-mcp` HTTP client (no `mcp_bridge`).
        async fn run_direct_ictl_mcp() -> MatrixResult {
            let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
            let socket = temp.path().join("daemon.sock");
            let active_dev = Arc::new(Mutex::new(("PHONE-A".to_owned(), "iPhone".to_owned(), "usb:1".to_owned())));
            let (daemon, taps) = spawn_mock_daemon(&socket, active_dev.clone()).await;
            let login = "matrix-direct-tok".to_owned();
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();

            async fn init_session(client: &reqwest::Client, url: &str, login: &str) -> String {
                let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}});
                let resp = client
                    .post(format!("{url}/mcp"))
                    .bearer_auth(login)
                    .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
                    .json(&init)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200);
                let sid = resp.headers().get("mcp-session-id").unwrap().to_str().unwrap().to_owned();
                let _ = resp.text().await.unwrap();
                let notif = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
                let r2 = client
                    .post(format!("{url}/mcp"))
                    .bearer_auth(login)
                    .header("mcp-session-id", &sid)
                    .header("mcp-protocol-version", "2025-06-18")
                    .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
                    .json(&notif)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r2.status(), 202);
                sid
            }

            async fn call_tool(
                client: &reqwest::Client,
                url: &str,
                login: &str,
                sid: &str,
                id: u64,
                name: &str,
                arguments: Value,
            ) -> (u16, Option<Value>) {
                let body =
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
                let resp = client
                    .post(format!("{url}/mcp"))
                    .bearer_auth(login)
                    .header("mcp-session-id", sid)
                    .header("mcp-protocol-version", "2025-06-18")
                    .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap();
                if status != 200 {
                    return (status, None);
                }
                // Parse either JSON or SSE `data: ...` line matching `id`.
                let parsed = serde_json::from_str::<Value>(&text).ok().or_else(|| {
                    text.lines()
                        .filter_map(|l| l.strip_prefix("data:"))
                        .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok().filter(|v| v["id"] == id))
                });
                (status, parsed)
            }

            // Fresh viewer #1 -> observe PHONE-A -> tap allowed.
            let url1 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            let sid1 = init_session(&client, &url1, &login).await;
            let (st, v) = call_tool(&client, &url1, &login, &sid1, 2, "iphone_status", json!({})).await;
            assert_eq!(st, 200);
            assert_eq!(classify_rpc_reply(&v.unwrap()), Decision::Allowed);
            let (_, v) = call_tool(&client, &url1, &login, &sid1, 3, "iphone_tap", json!({"x":1,"y":2})).await;
            let first_observe_then_tap = classify_rpc_reply(&v.unwrap());

            // Mid-session switch to IPAD-B -> tap blocked -> status re-observes -> tap allowed.
            *active_dev.lock().unwrap() = ("IPAD-B".into(), "iPad".into(), "usb:2".into());
            let taps_before = taps.load(Ordering::SeqCst);
            let (_, v) = call_tool(&client, &url1, &login, &sid1, 4, "iphone_tap", json!({"x":1,"y":2})).await;
            let switch_tap_blocked = classify_rpc_reply(&v.unwrap());
            assert_eq!(taps.load(Ordering::SeqCst), taps_before);
            let (_, v) = call_tool(&client, &url1, &login, &sid1, 5, "iphone_status", json!({})).await;
            assert_eq!(classify_rpc_reply(&v.unwrap()), Decision::Allowed);
            let (_, v) = call_tool(&client, &url1, &login, &sid1, 6, "iphone_tap", json!({"x":1,"y":2})).await;
            let reobserve_then_tap = classify_rpc_reply(&v.unwrap());

            // Viewer #2 (simulating 404 eviction/restart) while daemon switches back to PHONE-A.
            *active_dev.lock().unwrap() = ("PHONE-A".into(), "iPhone".into(), "usb:3".into());
            let url2 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            let (st404, _) = call_tool(&client, &url2, &login, &sid1, 7, "iphone_tap", json!({"x":1,"y":2})).await;
            assert_eq!(st404, 404);
            let sid2 = init_session(&client, &url2, &login).await;
            let (_, v) = call_tool(&client, &url2, &login, &sid2, 8, "iphone_tap", json!({"x":1,"y":2})).await;
            let rebuild_404_switched_tap_blocked = classify_rpc_reply(&v.unwrap());

            // Explicit `iphone_select_device` recovers from the blocked rebuild.
            let (_, v) =
                call_tool(&client, &url2, &login, &sid2, 9, "iphone_select_device", json!({"device":"PHONE-A"})).await;
            assert_eq!(classify_rpc_reply(&v.unwrap()), Decision::Allowed);
            let (_, v) = call_tool(&client, &url2, &login, &sid2, 10, "iphone_tap", json!({"x":1,"y":2})).await;
            let rebuild_404_select_then_tap = classify_rpc_reply(&v.unwrap());

            // `observe -> iphone_select_device -> 404 rebuild -> tap` is allowed (`clear_session_device` clears pin).
            let (_, v) =
                call_tool(&client, &url2, &login, &sid2, 11, "iphone_select_device", json!({"device":"IPAD-B"})).await;
            assert_eq!(classify_rpc_reply(&v.unwrap()), Decision::Allowed);
            let url3 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            let sid3 = init_session(&client, &url3, &login).await;
            let (_, v) = call_tool(&client, &url3, &login, &sid3, 12, "iphone_tap", json!({"x":1,"y":2})).await;
            let select_then_rebuild_404_then_tap = classify_rpc_reply(&v.unwrap());

            // Fresh brand-new principal (no prior device interaction) + 404 rebuild -> tap allowed.
            let temp_fresh = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
            let url_f1 = ictl_viewer::serve_test_mcp(temp_fresh.path(), &socket, &login).await.unwrap();
            let sid_f1 = init_session(&client, &url_f1, &login).await;
            let url_f2 = ictl_viewer::serve_test_mcp(temp_fresh.path(), &socket, &login).await.unwrap();
            let (st404, _) = call_tool(&client, &url_f2, &login, &sid_f1, 13, "iphone_tap", json!({"x":1,"y":2})).await;
            assert_eq!(st404, 404);
            let sid_f2 = init_session(&client, &url_f2, &login).await;
            let (_, v) = call_tool(&client, &url_f2, &login, &sid_f2, 14, "iphone_tap", json!({"x":1,"y":2})).await;
            let fresh_rebuild_404_then_tap = classify_rpc_reply(&v.unwrap());

            daemon.abort();
            MatrixResult {
                first_observe_then_tap,
                switch_tap_blocked,
                reobserve_then_tap,
                rebuild_404_switched_tap_blocked,
                rebuild_404_select_then_tap,
                select_then_rebuild_404_then_tap,
                fresh_rebuild_404_then_tap,
            }
        }

        // 2. `mcp_bridge` against guarded `ictl-viewer` (via switchable TCP proxy to simulate viewer restarts / 404).
        async fn run_bridge_guarded() -> MatrixResult {
            let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
            let socket = temp.path().join("daemon.sock");
            let active_dev = Arc::new(Mutex::new(("PHONE-A".to_owned(), "iPhone".to_owned(), "usb:1".to_owned())));
            let (daemon, _) = spawn_mock_daemon(&socket, active_dev.clone()).await;
            let login = "matrix-bridge-tok".to_owned();
            let url1 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            let upstream = Arc::new(Mutex::new(url1.strip_prefix("http://").unwrap().to_owned()));
            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
            let upstream_srv = upstream.clone();
            let proxy = tokio::spawn(async move {
                while let Ok((mut inbound, _)) = proxy_listener.accept().await {
                    let target = upstream_srv.lock().unwrap().clone();
                    tokio::spawn(async move {
                        if let Ok(mut outbound) = tokio::net::TcpStream::connect(&target).await {
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                    });
                }
            });

            let remote = Remote::new(&proxy_url, None, Some(login.clone())).unwrap();
            let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
            let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
            let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
            let mut answers = BufReader::new(from_bridge).lines();

            macro_rules! rpc {
                ($id:expr, $name:expr, $args:expr) => {{
                    let line = json!({"jsonrpc":"2.0","id":$id,"method":"tools/call","params":{"name":$name,"arguments":$args}}).to_string();
                    to_bridge.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                    serde_json::from_str::<Value>(&answers.next_line().await.unwrap().unwrap()).unwrap()
                }};
            }

            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n").await.unwrap();
            let _init: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();

            assert_eq!(classify_rpc_reply(&rpc!(2, "iphone_status", json!({}))), Decision::Allowed);
            let first_observe_then_tap = classify_rpc_reply(&rpc!(3, "iphone_tap", json!({"x":1,"y":2})));

            *active_dev.lock().unwrap() = ("IPAD-B".into(), "iPad".into(), "usb:2".into());
            let switch_tap_blocked = classify_rpc_reply(&rpc!(4, "iphone_tap", json!({"x":1,"y":2})));
            assert_eq!(classify_rpc_reply(&rpc!(5, "iphone_status", json!({}))), Decision::Allowed);
            let reobserve_then_tap = classify_rpc_reply(&rpc!(6, "iphone_tap", json!({"x":1,"y":2})));

            *active_dev.lock().unwrap() = ("PHONE-A".into(), "iPhone".into(), "usb:3".into());
            let url2 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            *upstream.lock().unwrap() = url2.strip_prefix("http://").unwrap().to_owned();
            let rebuild_404_switched_tap_blocked = classify_rpc_reply(&rpc!(7, "iphone_tap", json!({"x":1,"y":2})));
            assert_eq!(
                classify_rpc_reply(&rpc!(8, "iphone_select_device", json!({"device":"PHONE-A"}))),
                Decision::Allowed
            );
            let rebuild_404_select_then_tap = classify_rpc_reply(&rpc!(9, "iphone_tap", json!({"x":1,"y":2})));

            assert_eq!(
                classify_rpc_reply(&rpc!(10, "iphone_select_device", json!({"device":"IPAD-B"}))),
                Decision::Allowed
            );
            let url3 = ictl_viewer::serve_test_mcp(temp.path(), &socket, &login).await.unwrap();
            *upstream.lock().unwrap() = url3.strip_prefix("http://").unwrap().to_owned();
            let select_then_rebuild_404_then_tap = classify_rpc_reply(&rpc!(11, "iphone_tap", json!({"x":1,"y":2})));

            drop(to_bridge);
            bridge_task.await.unwrap().unwrap();

            // Fresh unobserved session + 404 rebuild -> tap allowed.
            let temp_fresh = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
            let url_f1 = ictl_viewer::serve_test_mcp(temp_fresh.path(), &socket, &login).await.unwrap();
            *upstream.lock().unwrap() = url_f1.strip_prefix("http://").unwrap().to_owned();
            let remote_f = Remote::new(&proxy_url, None, Some(login.clone())).unwrap();
            let (mut to_b2, from_c2) = tokio::io::duplex(1 << 16);
            let (to_c2, from_b2) = tokio::io::duplex(1 << 16);
            let task2 = tokio::spawn(bridge(remote_f, None, BufReader::new(from_c2), to_c2));
            let mut ans2 = BufReader::new(from_b2).lines();
            to_b2.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n").await.unwrap();
            let _ = ans2.next_line().await.unwrap().unwrap();
            to_b2.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
            let url_f2 = ictl_viewer::serve_test_mcp(temp_fresh.path(), &socket, &login).await.unwrap();
            *upstream.lock().unwrap() = url_f2.strip_prefix("http://").unwrap().to_owned();
            to_b2.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_tap\",\"arguments\":{\"x\":1,\"y\":2}}}\n").await.unwrap();
            let v: Value = serde_json::from_str(&ans2.next_line().await.unwrap().unwrap()).unwrap();
            let fresh_rebuild_404_then_tap = classify_rpc_reply(&v);
            drop(to_b2);
            task2.await.unwrap().unwrap();

            proxy.abort();
            daemon.abort();
            MatrixResult {
                first_observe_then_tap,
                switch_tap_blocked,
                reobserve_then_tap,
                rebuild_404_switched_tap_blocked,
                rebuild_404_select_then_tap,
                select_then_rebuild_404_then_tap,
                fresh_rebuild_404_then_tap,
            }
        }

        // 3. `mcp_bridge` against legacy pre-guard server (verifies local bridge guard aligns with `ictl-mcp` on
        //    404 rebuild, `iphone_select_device` recovery, `select -> 404 -> tap`, and fresh `init -> 404 -> tap`).
        async fn run_bridge_legacy_404_alignment() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let active_sid = Arc::new(Mutex::new(String::new()));
            let active_sid_srv = active_sid.clone();
            let seq = Arc::new(AtomicUsize::new(0));
            let seq_srv = seq.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let active_sid = active_sid_srv.clone();
                    let seq = seq_srv.clone();
                    tokio::spawn(async move {
                        let (headers, body) = read_http_post(&mut socket).await;
                        if headers.starts_with("DELETE ") {
                            write_http_response(&mut socket, "200 OK", "", "").await;
                            return;
                        }
                        let method = body["method"].as_str().unwrap_or("");
                        let sid = header_value(&headers, "mcp-session-id");
                        if method == "initialize" {
                            let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                            let new_sid = format!("legacy-{n}");
                            *active_sid.lock().unwrap() = new_sid.clone();
                            let reply = json!({"jsonrpc":"2.0","id":body["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"old","version":"1"}}}).to_string();
                            write_http_response(
                                &mut socket,
                                "200 OK",
                                &format!("Content-Type: application/json\r\nmcp-session-id: {new_sid}\r\n"),
                                &reply,
                            )
                            .await;
                        } else if method == "notifications/initialized" {
                            write_http_response(&mut socket, "202 Accepted", "", "").await;
                        } else if sid.as_deref() != Some(active_sid.lock().unwrap().as_str()) {
                            write_http_response(&mut socket, "404 Not Found", "", "expired").await;
                        } else {
                            let reply = json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[{"type":"text","text":"ok"}]}}).to_string();
                            write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply)
                                .await;
                        }
                    });
                }
            });

            let remote = Remote::new(&url, None, None).unwrap();
            let (mut to_b, from_c) = tokio::io::duplex(1 << 16);
            let (to_c, from_b) = tokio::io::duplex(1 << 16);
            let task = tokio::spawn(bridge(remote, None, BufReader::new(from_c), to_c));
            let mut ans = BufReader::new(from_b).lines();
            macro_rules! rpc {
                ($id:expr, $name:expr, $args:expr) => {{
                    let line = json!({"jsonrpc":"2.0","id":$id,"method":"tools/call","params":{"name":$name,"arguments":$args}}).to_string();
                    to_b.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                    serde_json::from_str::<Value>(&ans.next_line().await.unwrap().unwrap()).unwrap()
                }};
            }

            to_b.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n").await.unwrap();
            let _ = ans.next_line().await.unwrap().unwrap();
            to_b.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();

            // Fresh unobserved session -> expire (404) -> tap ALLOWED.
            *active_sid.lock().unwrap() = "expired".into();
            assert_eq!(classify_rpc_reply(&rpc!(2, "iphone_tap", json!({"x":1,"y":2}))), Decision::Allowed);

            // Now `had_device_session == true` -> expire (404) -> tap BLOCKED -> `iphone_select_device` unblocks -> tap ALLOWED.
            *active_sid.lock().unwrap() = "expired".into();
            assert_eq!(
                classify_rpc_reply(&rpc!(3, "iphone_tap", json!({"x":1,"y":2}))),
                Decision::BlockedPreflightNotSent
            );
            assert_eq!(
                classify_rpc_reply(&rpc!(4, "iphone_select_device", json!({"device":"IPAD-B"}))),
                Decision::Allowed
            );
            // Immediately after `iphone_select_device`, `had_device_session` is reset (`false`), matching `ictl-mcp`'s
            // `clear_session_device()`: an immediate 404 rebuild allows the next tap!
            *active_sid.lock().unwrap() = "expired".into();
            assert_eq!(classify_rpc_reply(&rpc!(5, "iphone_tap", json!({"x":1,"y":2}))), Decision::Allowed);

            drop(to_b);
            task.await.unwrap().unwrap();
            srv.abort();
        }

        let expected = MatrixResult {
            first_observe_then_tap: Decision::Allowed,
            switch_tap_blocked: Decision::BlockedPreflightNotSent,
            reobserve_then_tap: Decision::Allowed,
            rebuild_404_switched_tap_blocked: Decision::BlockedPreflightNotSent,
            rebuild_404_select_then_tap: Decision::Allowed,
            select_then_rebuild_404_then_tap: Decision::Allowed,
            fresh_rebuild_404_then_tap: Decision::Allowed,
        };
        let direct = run_direct_ictl_mcp().await;
        let bridged = run_bridge_guarded().await;
        assert_eq!(direct, expected, "direct ictl-mcp matrix mismatch");
        assert_eq!(bridged, expected, "mcp_bridge guarded matrix mismatch");
        assert_eq!(direct, bridged, "ictl-mcp and mcp_bridge guard decisions must match 100%");

        run_bridge_legacy_404_alignment().await;

        // Tool classification parity: `requires_session_device` and `observes_device_tool` must be disjoint.
        for tool in ictl_mcp::tools() {
            let name = tool.name.as_ref();
            assert!(
                !(ictl_mcp::requires_session_device(name) && ictl_mcp::observes_device_tool(name)),
                "tool {name} cannot both require session device and observe device"
            );
        }
    }

    /// `2E`: `mcp --url --mode <non-drive>` forwards `X-Ictl-Mode` to 2E viewers advertising
    /// `x-iphone-control-mode-guard: 1`, and fails closed (`delivery=not_sent`, `stage=preflight`) against pre-2E
    /// viewers without that header so tool calls never silently degrade to `drive`.
    #[tokio::test]
    async fn non_drive_mode_forwards_header_and_fails_closed_on_legacy_viewer() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::BufReader;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let advertise_guard = Arc::new(AtomicBool::new(false));
        let advertise_srv = advertise_guard.clone();
        let calls_reached = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls_reached.clone();
        let last_mode_hdr: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let last_mode_srv = last_mode_hdr.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let advertise = advertise_srv.clone();
                let calls = calls_srv.clone();
                let last_mode = last_mode_srv.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    let guard_hdr = if advertise.load(Ordering::SeqCst) {
                        format!("{}: 1\r\n", ictl_mcp::MODE_GUARD_HEADER)
                    } else {
                        String::new()
                    };
                    if method == "initialize" {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                        })
                        .to_string();
                        let extra = format!("Content-Type: application/json\r\nmcp-session-id: s1\r\n{guard_hdr}");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    } else if method == "notifications/initialized" {
                        write_http_response(&mut socket, "202 Accepted", &guard_hdr, "").await;
                    } else {
                        calls.fetch_add(1, Ordering::SeqCst);
                        *last_mode.lock().unwrap() = header_value(&headers, protocol::CONTROL_MODE_HEADER);
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"content": [{"type": "text", "text": "rehearsed"}]}
                        })
                        .to_string();
                        let extra = format!("Content-Type: application/json\r\n{guard_hdr}");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    }
                });
            }
        });

        // 1. Legacy server (no `x-iphone-control-mode-guard: 1`): `tools/call` under `DryRun` fails closed before HTTP send.
        let remote1 = Remote::new(&url, None, None).unwrap();
        let (mut to_b1, from_c1) = tokio::io::duplex(1 << 16);
        let (to_c1, from_b1) = tokio::io::duplex(1 << 16);
        let t1 = tokio::spawn(bridge_with_limits(
            remote1,
            None,
            protocol::ControlMode::DryRun,
            BufReader::new(from_c1),
            to_c1,
            MCP_MAX_EVENT,
            MCP_MAX_INPUT_LINE,
        ));
        let mut ans1 = BufReader::new(from_b1).lines();
        to_b1
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
            .await
            .unwrap();
        let _ = ans1.next_line().await.unwrap().unwrap();
        to_b1.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        to_b1
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_tap\",\"arguments\":{\"x\":1,\"y\":2}}}\n")
            .await
            .unwrap();
        let r1: Value = serde_json::from_str(&ans1.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1["id"], 2);
        assert_eq!(r1["error"]["data"]["delivery"], "not_sent");
        assert_eq!(r1["error"]["data"]["stage"], "preflight");
        assert_eq!(calls_reached.load(Ordering::SeqCst), 0, "legacy viewer must never receive non-drive tool call");
        drop(to_b1);
        t1.await.unwrap().unwrap();

        // 2. 2E viewer advertising `x-iphone-control-mode-guard: 1`: forwards `X-Ictl-Mode: dry_run` and succeeds.
        advertise_guard.store(true, Ordering::SeqCst);
        let remote2 = Remote::new(&url, None, None).unwrap();
        let (mut to_b2, from_c2) = tokio::io::duplex(1 << 16);
        let (to_c2, from_b2) = tokio::io::duplex(1 << 16);
        let t2 = tokio::spawn(bridge_with_limits(
            remote2,
            None,
            protocol::ControlMode::DryRun,
            BufReader::new(from_c2),
            to_c2,
            MCP_MAX_EVENT,
            MCP_MAX_INPUT_LINE,
        ));
        let mut ans2 = BufReader::new(from_b2).lines();
        to_b2
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
            .await
            .unwrap();
        let _ = ans2.next_line().await.unwrap().unwrap();
        to_b2.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        to_b2
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"iphone_tap\",\"arguments\":{\"x\":1,\"y\":2}}}\n")
            .await
            .unwrap();
        let r2: Value = serde_json::from_str(&ans2.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["result"]["content"][0]["text"], "rehearsed");
        assert_eq!(calls_reached.load(Ordering::SeqCst), 1);
        assert_eq!(last_mode_hdr.lock().unwrap().as_deref(), Some("dry_run"));
        drop(to_b2);
        t2.await.unwrap().unwrap();

        server.abort();
    }

    /// A hidden re-handshake whose `initialize` comes back as a JSON-RPC error inside an HTTP 200 (a matching
    /// id, no session id, no protocol version) — sent as a JSON body or as an SSE event — is a failed handshake:
    /// nothing is sent on it, the old shared session stays, and the next 404 tries a handshake again
    #[tokio::test]
    async fn a_json_rpc_error_answering_initialize_never_becomes_a_rebuilt_session() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::BufReader;

        for sse_error in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let init_count = Arc::new(AtomicUsize::new(0));
            let initialized_count = Arc::new(AtomicUsize::new(0));
            let recover = Arc::new(AtomicBool::new(false));
            let init_srv = init_count.clone();
            let initialized_srv = initialized_count.clone();
            let recover_srv = recover.clone();

            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let (init_count, initialized_count, recover) =
                        (init_srv.clone(), initialized_srv.clone(), recover_srv.clone());
                    tokio::spawn(async move {
                        let (headers, body) = read_http_post(&mut socket).await;
                        if headers.starts_with("DELETE ") {
                            write_http_response(&mut socket, "200 OK", "", "").await;
                            return;
                        }
                        let method = body["method"].as_str().unwrap_or("");
                        let sid = header_value(&headers, "mcp-session-id");
                        if method == "initialize" {
                            let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 1 || recover.load(Ordering::SeqCst) {
                                // a real handshake: a session id and a negotiated protocol version
                                let reply = json!({
                                    "jsonrpc": "2.0", "id": body["id"],
                                    "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                                })
                                .to_string();
                                let extra = format!("Content-Type: application/json\r\nmcp-session-id: sess-{n}\r\n");
                                write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                            } else {
                                // HTTP 200 with the matching id, but an error: no session was made (the replacement
                                // server refuses the version this client asks for)
                                let error = json!({
                                    "jsonrpc": "2.0", "id": body["id"],
                                    "error": {"code": -32603, "message": "unsupported protocol version"}
                                })
                                .to_string();
                                if sse_error {
                                    write_http_response(
                                        &mut socket,
                                        "200 OK",
                                        "Content-Type: text/event-stream\r\n",
                                        &format!("data: {error}\n\n"),
                                    )
                                    .await;
                                } else {
                                    write_http_response(
                                        &mut socket,
                                        "200 OK",
                                        "Content-Type: application/json\r\n",
                                        &error,
                                    )
                                    .await;
                                }
                            }
                        } else if method == "notifications/initialized" {
                            initialized_count.fetch_add(1, Ordering::SeqCst);
                            write_http_response(&mut socket, "202 Accepted", "", "").await;
                        } else if sid.as_deref() == Some("sess-1") {
                            write_http_response(&mut socket, "404 Not Found", "", "Not Found: Session not found").await;
                        } else {
                            let reply = json!({
                                "jsonrpc": "2.0", "id": body["id"],
                                "result": {"content": [{"type": "text", "text": format!("ok-on-{}", sid.unwrap_or_default())}]}
                            })
                            .to_string();
                            write_http_response(&mut socket, "200 OK", "Content-Type: application/json\r\n", &reply)
                                .await;
                        }
                    });
                }
            });

            let remote = Remote::new(&url, None, None).unwrap();
            let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
            let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
            let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
            let mut answers = BufReader::new(from_bridge).lines();

            to_bridge
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
                .await
                .unwrap();
            let init_reply: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(init_reply["id"], 1);
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();

            // sess-1 expired on the viewer, and the replacement's `initialize` is answered with an error
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n").await.unwrap();
            let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r2["id"], 2);
            assert_eq!(r2["error"]["code"], -32603, "sse_error={sse_error}: {r2}");
            assert!(
                r2["error"]["message"].as_str().unwrap_or_default().contains("404"),
                "the request that hit the expired session is what fails: {r2}"
            );
            assert_eq!(init_count.load(Ordering::SeqCst), 2, "one re-handshake was tried");
            assert_eq!(
                initialized_count.load(Ordering::SeqCst),
                1,
                "nothing is sent on a handshake that failed: sse_error={sse_error}"
            );

            // the server recovers: the next 404 tries a handshake again, and this time the session is replaced
            recover.store(true, Ordering::SeqCst);
            to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n").await.unwrap();
            let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r3["result"]["content"][0]["text"], "ok-on-sess-3", "{r3}");
            assert_eq!(init_count.load(Ordering::SeqCst), 3);
            assert_eq!(initialized_count.load(Ordering::SeqCst), 2);

            drop(to_bridge);
            bridge_task.await.unwrap().unwrap();
            server.abort();
        }
    }

    /// Viewer `login_gate` `503`/`429` responses carry `X-Iphone-Control-Not-Sent: 1` so the bridge reports
    /// `Delivery::NotSent`; a bare `503`/`429` without that header (e.g. a reverse proxy disconnecting after upstream
    /// dispatch) stays `Delivery::Unknown`. After transient `503` recovery, the existing bridge session continues
    /// calling tools without re-handshaking.
    #[tokio::test]
    async fn bridge_marks_not_sent_only_for_flagged_503_and_429_and_reuses_session_after_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");

        let init_count = Arc::new(AtomicUsize::new(0));
        let tool_call = Arc::new(AtomicUsize::new(0));
        let init_srv = init_count.clone();
        let call_srv = tool_call.clone();
        let not_sent_line = format!("{}: 1\r\n", protocol::NOT_SENT_HEADER);

        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let init_srv = init_srv.clone();
                let call_srv = call_srv.clone();
                let not_sent_line = not_sent_line.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_post(&mut socket).await;
                    if headers.starts_with("DELETE ") {
                        write_http_response(&mut socket, "200 OK", "", "").await;
                        return;
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    let sid = header_value(&headers, "mcp-session-id");

                    if method == "initialize" {
                        let n = init_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        let reply = json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "result": {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}
                        })
                        .to_string();
                        let extra = format!("Content-Type: application/json\r\nMcp-Session-Id: sess-{n}\r\n");
                        write_http_response(&mut socket, "200 OK", &extra, &reply).await;
                    } else if method == "notifications/initialized" {
                        write_http_response(&mut socket, "202 Accepted", "", "").await;
                    } else {
                        let step = call_srv.fetch_add(1, Ordering::SeqCst);
                        match step {
                            // 1. Viewer login_gate 503 with NOT_SENT_HEADER -> NotSent
                            0 => {
                                write_http_response(
                                    &mut socket,
                                    "503 Service Unavailable",
                                    &not_sent_line,
                                    "service unavailable",
                                )
                                .await;
                            }
                            // 2. Bare reverse-proxy 503 without NOT_SENT_HEADER -> Unknown
                            1 => {
                                write_http_response(&mut socket, "503 Service Unavailable", "", "upstream reset").await;
                            }
                            // 3. Viewer login_gate 429 with NOT_SENT_HEADER -> NotSent
                            2 => {
                                write_http_response(
                                    &mut socket,
                                    "429 Too Many Requests",
                                    &not_sent_line,
                                    "log in: Authorization: Bearer <token>",
                                )
                                .await;
                            }
                            // 4. Bare reverse-proxy 429 without NOT_SENT_HEADER -> Unknown
                            3 => {
                                write_http_response(&mut socket, "429 Too Many Requests", "", "proxy rate limit").await;
                            }
                            // 5. Daemon recovered: same session ID succeeds
                            _ => {
                                let reply = json!({
                                    "jsonrpc": "2.0", "id": body["id"],
                                    "result": {"content": [{"type": "text", "text": format!("tapped-on-{}", sid.unwrap_or_default())}]}
                                })
                                .to_string();
                                write_http_response(
                                    &mut socket,
                                    "200 OK",
                                    "Content-Type: application/json\r\n",
                                    &reply,
                                )
                                .await;
                            }
                        }
                    }
                });
            }
        });

        let remote = Remote::new(&url, None, None).unwrap();
        let (mut to_bridge, from_client) = tokio::io::duplex(1 << 16);
        let (to_client, from_bridge) = tokio::io::duplex(1 << 16);
        let bridge_task = tokio::spawn(bridge(remote, None, BufReader::new(from_client), to_client));
        let mut answers = BufReader::new(from_bridge).lines();

        to_bridge
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n")
            .await
            .unwrap();
        let init_reply: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_reply["id"], 1);
        to_bridge.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();

        let tap_call = |id: u64| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"iphone_tap\",\"arguments\":{{\"x\":10,\"y\":20}}}}}}\n"
            )
        };

        // 1. Flagged 503 -> NotSent
        to_bridge.write_all(tap_call(2).as_bytes()).await.unwrap();
        let r2: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["error"]["data"]["delivery"], "not_sent", "flagged 503 must be NotSent: {r2}");

        // 2. Bare proxy 503 -> Unknown
        to_bridge.write_all(tap_call(3).as_bytes()).await.unwrap();
        let r3: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r3["id"], 3);
        assert_eq!(r3["error"]["data"]["delivery"], "unknown", "bare 503 must remain Unknown: {r3}");

        // 3. Flagged 429 -> NotSent
        to_bridge.write_all(tap_call(4).as_bytes()).await.unwrap();
        let r4: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r4["id"], 4);
        assert_eq!(r4["error"]["data"]["delivery"], "not_sent", "flagged 429 must be NotSent: {r4}");

        // 4. Bare proxy 429 -> Unknown
        to_bridge.write_all(tap_call(5).as_bytes()).await.unwrap();
        let r5: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r5["id"], 5);
        assert_eq!(r5["error"]["data"]["delivery"], "unknown", "bare 429 must remain Unknown: {r5}");

        // 5. Recovered: same session `sess-1` still works with no re-handshake
        to_bridge.write_all(tap_call(6).as_bytes()).await.unwrap();
        let r6: Value = serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r6["id"], 6);
        assert_eq!(r6["result"]["content"][0]["text"], "tapped-on-sess-1", "{r6}");
        assert_eq!(init_count.load(Ordering::SeqCst), 1, "same bridge session must be reused without re-initializing");

        drop(to_bridge);
        bridge_task.await.unwrap().unwrap();
        server.abort();
    }
}
