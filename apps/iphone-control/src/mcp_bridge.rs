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

use ictl_daemon::protocol;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;

use crate::remote::{self, Remote};

/// `iphone-control mcp --url <viewer>` on stdin and stdout
pub async fn run(url: &str, ca: Option<&Path>) -> anyhow::Result<()> {
    let task = std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.trim().is_empty());
    // working for a task: only its token, never the login (which could control the task)
    let login = match task {
        Some(_) => None,
        None => Some(Remote::login_from_env()?),
    };
    let remote = Remote::new(url, ca, login)?;
    bridge(remote, task, tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout()).await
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
    /// Whether this bridge session has previously observed or acted on a device (reset on explicit
    /// `iphone_select_device`). Used as a local guard when talking to older remote viewers without
    /// server-side per-principal device memory.
    had_device_session: bool,
    /// Set after a 404 session rebuild against an older viewer (without server-side principal memory) when
    /// `had_device_session` was true; blocks device-pinned tool calls until an observing tool or
    /// `iphone_select_device` succeeds on the rebuilt session.
    needs_reobserve_after_rebuild: bool,
}

/// Per-event SSE size cap for `/mcp` responses (screenshots / large element trees can exceed 1 MiB).
const MCP_MAX_EVENT: usize = 32 * 1024 * 1024;

/// One MCP client's messages from `input` to the viewer, and its answers to `output`, until `input` ends
pub async fn bridge<R, W>(remote: Remote, task: Option<String>, input: R, output: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    bridge_with_max_event(remote, task, input, output, MCP_MAX_EVENT).await
}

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
        session: Mutex::default(),
        reinit_lock: tokio::sync::Mutex::new(()),
        tx,
        max_event,
    });
    let mut requests = tokio::task::JoinSet::new();
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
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

fn rebuilt_session_guard_error() -> ForwardError {
    ForwardError {
        message: ictl_l10n::tr!(
            "远端 MCP 会话已重建（连接过期或旧版控制台已重启），无法确认当前控制的设备未发生变化，操作未执行。请先用 iphone_status、iphone_screenshot 或 iphone_list_elements 查看当前设备后再重试，或用 iphone_select_device 指定设备",
            "Remote MCP session was rebuilt (expired or older viewer restarted) and the controlled device cannot be verified unchanged; action not sent. Inspect the current device with iphone_status, iphone_screenshot or iphone_list_elements first, or select it with iphone_select_device"
        )
        .into(),
        delivery: protocol::Delivery::NotSent,
        stage: "preflight",
        expired_sid: None,
    }
}

struct SendOutcome {
    sid: Option<String>,
    version: Option<String>,
    server_session_guard: bool,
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
        if let Some(id) = sid {
            r = r.header("mcp-session-id", id);
        }
        if let Some(v) = version {
            r = r.header("mcp-protocol-version", v);
        }
        r
    }

    /// Sends one message; a request that fails gets a JSON-RPC error, so the client doesn't wait for ever
    async fn forward(&self, msg: Value) {
        let id = msg.get("method").and(msg.get("id")).cloned().filter(|i| !i.is_null());
        let tool_name = (msg["method"] == "tools/call").then(|| msg["params"]["name"].as_str()).flatten();
        let device_pinned = tool_name.is_some_and(ictl_mcp::requires_session_device);

        // If a prior 404 rebuild happened against an older remote viewer without server-side principal memory,
        // keep refusing device-pinned tool calls until the agent observes the screen or selects a device.
        let mut res = if self.task.is_none() && device_pinned && self.session().needs_reobserve_after_rebuild {
            Err(rebuilt_session_guard_error())
        } else {
            self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await
        };

        // Transparently re-establish an expired remote session (HTTP 404, guaranteed Delivery::NotSent) once.
        // Never retry on 401/403 (invalid credentials) or Delivery::Unknown (side effects may have occurred).
        if let Err(ref e) = res
            && e.delivery == protocol::Delivery::NotSent
            && msg["method"] != "initialize"
            && msg["method"] != "notifications/initialized"
            && let Some(expired_sid) = e.expired_sid.as_deref()
            && self.reinitialize(expired_sid).await.is_ok()
        {
            if self.task.is_none() && device_pinned && self.session().needs_reobserve_after_rebuild {
                res = Err(rebuilt_session_guard_error());
            } else {
                res = self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await;
            }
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
        if initialized {
            let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            self.send_with(
                &notif,
                None,
                false,
                SendSession::Explicit { id: outcome.sid.as_deref(), version: outcome.version.as_deref() },
            )
            .await?;
        }
        let mut s = self.session();
        s.id = outcome.sid;
        if outcome.version.is_some() {
            s.version = outcome.version;
        }
        s.server_session_guard = outcome.server_session_guard;
        // Against an older viewer without server-side per-principal device memory, require re-observation before
        // sending device-pinned actions if this bridge had already interacted with a device.
        if self.task.is_none() && s.had_device_session && !s.server_session_guard {
            s.needs_reobserve_after_rebuild = true;
        }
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
        if update_shared {
            let mut s = self.session();
            if let Some(sid) = &resp_sid {
                s.id = Some(sid.clone());
            }
            if msg["method"] == "initialize" || server_session_guard {
                s.server_session_guard = server_session_guard;
            }
        }
        if resp.status() == reqwest::StatusCode::ACCEPTED {
            return missing_reply(id).map(|()| SendOutcome { sid: resp_sid, version: None, server_session_guard });
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let delivery = match status.as_u16() {
                401 | 403 | 404 => protocol::Delivery::NotSent,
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
                let mut s = self.session();
                if tool == "iphone_select_device" || ictl_mcp::observes_device_tool(tool) {
                    s.had_device_session = true;
                    s.needs_reobserve_after_rebuild = false;
                } else if ictl_mcp::requires_session_device(tool) {
                    s.had_device_session = true;
                }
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
                            return Ok(SendOutcome { sid: resp_sid, version: resp_version, server_session_guard });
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
            });
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            return missing_reply(id).map(|()| SendOutcome {
                sid: resp_sid,
                version: resp_version,
                server_session_guard,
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
            Ok(SendOutcome { sid: resp_sid, version: resp_version, server_session_guard })
        } else {
            missing_reply(id).map(|()| SendOutcome { sid: resp_sid, version: resp_version, server_session_guard })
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
        let daemon = ictl_daemon::protocol::ipc::Listener::bind(&socket).unwrap();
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
        let daemon_listener = ictl_daemon::protocol::ipc::Listener::bind(&socket).unwrap();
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
}
