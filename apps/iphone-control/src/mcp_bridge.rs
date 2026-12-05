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
}

/// One MCP client's messages from `input` to the viewer, and its answers to `output`, until `input` ends
pub async fn bridge<R, W>(remote: Remote, task: Option<String>, input: R, output: W) -> anyhow::Result<()>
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
    let link = Arc::new(Link { remote, task, session: Mutex::default(), reinit_lock: tokio::sync::Mutex::new(()), tx });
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
    /// HTTP 404 returned for the exact `mcp-session-id` sent on this request (`Delivery::NotSent`), so a single
    /// re-handshake + retry can match the exact expired session ID without TOCTOU.
    expired_sid: Option<String>,
}

impl From<String> for ForwardError {
    fn from(message: String) -> Self {
        Self { message, delivery: protocol::Delivery::Unknown, expired_sid: None }
    }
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
        let mut res = self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await;
        // Transparently re-establish an expired remote session (HTTP 404, guaranteed Delivery::NotSent) once.
        // Never retry on 401/403 (invalid credentials) or Delivery::Unknown (side effects may have occurred).
        if let Err(ref e) = res
            && e.delivery == protocol::Delivery::NotSent
            && msg["method"] != "initialize"
            && msg["method"] != "notifications/initialized"
            && let Some(expired_sid) = e.expired_sid.as_deref()
            && self.reinitialize(expired_sid).await.is_ok()
        {
            res = self.send_with(&msg, id.as_ref(), true, SendSession::Shared).await;
        }
        if let Err(e) = res {
            match id {
                Some(id) => {
                    let reply = if msg["method"] == "tools/call"
                        && msg["params"]["name"].as_str().is_some_and(ictl_mcp::reports_input)
                    {
                        let hint = if e.delivery == protocol::Delivery::NotSent {
                            ictl_l10n::tr!("输入未发出", "The input was not sent")
                        } else {
                            ictl_l10n::tr!(
                                "未收到远端工具结果；先读屏确认，再决定是否重试",
                                "No remote tool result; inspect the screen before retrying"
                            )
                        };
                        json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603,
                            "message": ictl_l10n::trf!(
                                "{}。{hint}",
                                "{}. {hint}",
                                e.message.trim_end_matches(['.', '。'])
                            ),
                            "data": {"delivery": e.delivery, "stage": "transport"}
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
                    expired_sid: None,
                });
            };
            (init_req, s.initialized)
        };
        let init_id = init_req.get("id").cloned().filter(|i| !i.is_null());
        let (new_sid, new_version) = self.send_with(&init_req, init_id.as_ref(), false, SendSession::Fresh).await?;
        if initialized {
            let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            self.send_with(
                &notif,
                None,
                false,
                SendSession::Explicit { id: new_sid.as_deref(), version: new_version.as_deref() },
            )
            .await?;
        }
        let mut s = self.session();
        s.id = new_sid;
        if new_version.is_some() {
            s.version = new_version;
        }
        Ok(())
    }

    async fn send_with(
        &self,
        msg: &Value,
        id: Option<&Value>,
        forward_output: bool,
        mode: SendSession<'_>,
    ) -> Result<(Option<String>, Option<String>), ForwardError> {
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
            expired_sid: None,
        })?;
        let resp_sid = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        if update_shared && let Some(sid) = &resp_sid {
            self.session().id = Some(sid.clone());
        }
        if resp.status() == reqwest::StatusCode::ACCEPTED {
            return missing_reply(id).map(|()| (resp_sid, None));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let delivery = match status.as_u16() {
                401 | 403 | 404 => protocol::Delivery::NotSent,
                _ => protocol::Delivery::Unknown,
            };
            let expired_sid = (status == reqwest::StatusCode::NOT_FOUND).then_some(sent_sid).flatten();
            return Err(ForwardError { message: remote::failure(resp).await, delivery, expired_sid });
        }
        let initialize = msg["method"] == "initialize";
        let mut resp_version: Option<String> = None;
        let mut pass = |v: Value| {
            if initialize && let Some(version) = v["result"]["protocolVersion"].as_str() {
                if update_shared {
                    self.session().version = Some(version.to_owned());
                }
                resp_version = Some(version.to_owned());
            }
            let answered = id.is_some_and(|id| v.get("id") == Some(id) && v.get("method").is_none());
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
            let mut events = remote::Events::new(resp);
            while let Some((_, data)) = events.next_raw().await {
                // the answer to this request ends it; what came before (progress, the server's requests) went too
                if let Ok(v) = serde_json::from_str::<Value>(&data)
                    && pass(v)
                {
                    return Ok((resp_sid, resp_version));
                }
            }
            return missing_reply(id).map(|()| (resp_sid, resp_version));
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            return missing_reply(id).map(|()| (resp_sid, resp_version));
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
        if answered { Ok((resp_sid, resp_version)) } else { missing_reply(id).map(|()| (resp_sid, resp_version)) }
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
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let socket = temp.path().join("daemon.sock");
        let daemon = tokio::net::UnixListener::bind(&socket).unwrap();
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
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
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
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-session-id: {sid}\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if method == "notifications/initialized" {
                        let _ = socket.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
                    } else {
                        let sid = header_value(&headers, "mcp-session-id");
                        // Simulate sess-1 having expired on the server before any tool call arrives.
                        if sid.as_deref() == Some("sess-1") {
                            expire_first.fetch_add(1, Ordering::SeqCst);
                            let msg = "Not Found: Session not found";
                            let resp = format!("HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\r\n{msg}", msg.len());
                            let _ = socket.write_all(resp.as_bytes()).await;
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
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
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
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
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
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-session-id: sess-1\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else {
                        let _ = socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n").await;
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
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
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
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-session-id: {new_sid}\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if method == "notifications/initialized" {
                        if sid.as_deref() == Some("sess-2") {
                            let _ = socket
                                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        } else {
                            let _ = socket.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
                        }
                    } else if sid.as_deref() == Some("sess-1") {
                        let msg = "Not Found: Session not found";
                        let resp = format!("HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\r\n{msg}", msg.len());
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if sid.as_deref() == Some("sess-2") {
                        saw_zombie_call.fetch_add(1, Ordering::SeqCst);
                        let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
                    } else {
                        assert_eq!(sid.as_deref(), Some("sess-3"));
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"content": [{"type": "text", "text": "ok-on-sess-3"}]}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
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
}
