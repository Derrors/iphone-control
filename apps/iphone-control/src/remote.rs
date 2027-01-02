//! Another machine's viewer, for the phone connected there (docs/task-control.md 7.6, 7.7): `task … --url` and
//! `mcp --url`.
//!
//! `task run --url`: the viewer's `POST /api/agent/tasks/open` opens the task and keeps answering with its events
//! (server-sent events); that response is the lease, as the socket's connection is for `task run` on the same
//! machine. This side logs in with `IPHONE_CONTROL_VIEWER_TOKEN` (a token that may operate) and keeps it: the command
//! only gets the task's token, with the viewer's address, so the agent can use `/mcp` for its task but can't control
//! it. The other `task` subcommands list, follow and steer tasks through the same viewer with that login.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use ictl_protocol::{TaskEvent, TaskInfo, TaskOpened};
use serde_json::{Value, json};

/// The viewer's login token for `task run --url`
pub const LOGIN_ENV: &str = ictl_protocol::env::VIEWER_TOKEN;
/// Given to the command: the viewer it works through
pub const URL_ENV: &str = ictl_protocol::env::URL;
/// Given to the command: the viewer's MCP endpoint, for an agent that connects by URL
pub const MCP_URL_ENV: &str = ictl_protocol::env::MCP_URL;
/// Given to the command when `--ca` was: the certificate to trust
pub const CA_ENV: &str = ictl_protocol::env::CA;

/// A viewer on another machine
pub struct Remote {
    client: reqwest::Client,
    /// `https://host:port`, no trailing slash
    base: String,
    ca: Option<PathBuf>,
    /// `None`: only the task's token (`task finish` from inside the command)
    login: Option<String>,
}

/// TCP keepalive interval for long-lived HTTP/SSE connections to a remote viewer (S6-keepalive).
const REMOTE_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

impl Remote {
    /// `url`: the viewer's address; `ca`: a certificate to trust besides the system's (the viewer's self-signed one)
    pub fn new(url: &str, ca: Option<&Path>, login: Option<String>) -> anyhow::Result<Self> {
        let base = url.trim().trim_end_matches('/').trim_end_matches("/mcp").to_owned();
        let parsed = reqwest::Url::parse(&base).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
        let Some(parsed) = parsed else {
            bail!(ictl_l10n::trf!(
                "--url 要是控制台的地址，比如 https://192.168.1.5:8200：{url}",
                "--url takes the viewer's address, such as https://192.168.1.5:8200: {url}"
            ));
        };
        // the login token and the task's token go with every request: in the clear only to this machine
        if parsed.scheme() == "http" && !loopback(&parsed) {
            bail!(ictl_l10n::trf!(
                "另一台机器的控制台要用 https://（令牌不能明文发出去）：{url}",
                "Another machine's viewer takes https:// (tokens aren't sent in the clear): {url}"
            ));
        }
        // reqwest is built without a crypto provider of its own (main installs ring; so does this, for tests);
        // rustls 0.23.48+ deprecated ring::default_provider (no PQ support), intentionally kept per Cargo.toml
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        // the viewer is on this network: never through a proxy from the environment. Redirects aren't followed: the
        // tokens would go along to wherever it points
        let mut b = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(REMOTE_TCP_KEEPALIVE);
        if let Some(ca) = ca {
            let pem = std::fs::read(ca).with_context(|| ca.display().to_string())?;
            let cert = reqwest::Certificate::from_pem(&pem).with_context(|| ca.display().to_string())?;
            b = b.tls_certs_merge([cert]);
        }
        Ok(Self { client: b.build()?, base, ca: ca.map(Path::to_owned), login })
    }

    /// The login token for opening and controlling tasks
    pub fn login_from_env() -> anyhow::Result<String> {
        std::env::var(LOGIN_ENV).ok().filter(|t| !t.trim().is_empty()).map(|t| t.trim().to_owned()).with_context(|| {
            ictl_l10n::trf!(
                "--url 要用控制台的登录令牌：设 {LOGIN_ENV}（在接着手机的机器上运行 iphone-control viewer token 查看）",
                "--url needs the viewer's login token: set {LOGIN_ENV} (iphone-control viewer token shows it, on the machine with the phone)"
            )
        })
    }

    /// The variables the command gets, besides the task's token and id
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut v = vec![(URL_ENV, self.base.clone()), (MCP_URL_ENV, format!("{}/mcp", self.base))];
        if let Some(ca) = &self.ca {
            v.push((CA_ENV, ca.display().to_string()));
        }
        v
    }

    /// A request to `path` on the viewer, with the login if there is one
    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.client.request(method, format!("{}{path}", self.base));
        match &self.login {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    fn post(&self, path: &str, body: &Value) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path).json(body)
    }

    /// The viewer's address, for messages
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Recent tasks, as `task_list` on the socket
    pub async fn list(&self) -> anyhow::Result<Vec<TaskInfo>> {
        let r = self.request(reqwest::Method::GET, "/api/agent/tasks").timeout(Duration::from_secs(15));
        let r = r.send().await.with_context(|| self.base.clone())?;
        if !r.status().is_success() {
            bail!("{}", failure(r).await);
        }
        let v: Value = r.json().await?;
        Ok(serde_json::from_value(v["tasks"].clone())?)
    }

    /// A task's events so far, then new ones until it ends
    pub async fn events(&self, id: &str) -> anyhow::Result<Events> {
        let r = self.request(reqwest::Method::GET, &format!("/api/agent/tasks/{id}/events"));
        let resp = r.send().await.with_context(|| self.base.clone())?;
        if !resp.status().is_success() {
            bail!("{}", failure(resp).await);
        }
        Ok(Events::new(resp))
    }

    /// Fetches a redacted offline HTML audit report from `GET /api/agent/tasks/<id>/export`.
    /// Returns `Ok(None)` only when connected to an older viewer that does not expose `/export` (`404 text/plain`).
    pub async fn export_html(&self, id: &str) -> anyhow::Result<Option<String>> {
        let lang = match ictl_l10n::lang() {
            ictl_l10n::Lang::Zh => "zh",
            ictl_l10n::Lang::En => "en",
        };
        let r = self
            .request(reqwest::Method::GET, &format!("/api/agent/tasks/{id}/export"))
            .header("X-Ictl-Lang", lang)
            .timeout(Duration::from_secs(30));
        let resp = r.send().await.with_context(|| self.base.clone())?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            let is_plain = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/plain"));
            let body = resp.text().await.unwrap_or_default();
            if is_plain && body.trim() == "not found" {
                return Ok(None);
            }
            let message =
                serde_json::from_str::<Value>(&body).ok().and_then(|v| v["message"].as_str().map(str::to_owned));
            let why = message.unwrap_or_else(|| body.trim().chars().take(200).collect());
            bail!("HTTP 404 Not Found: {why}");
        }
        if !resp.status().is_success() {
            bail!("{}", failure(resp).await);
        }
        Ok(Some(resp.text().await?))
    }

    /// `pause`, `resume`, `takeover`, `handback`, `stop`, `confirm` (`body`: `{step, approve}`)
    pub async fn control(&self, id: &str, action: &str, body: &Value) -> anyhow::Result<()> {
        let r = self.post(&format!("/api/agent/tasks/{id}/{action}"), body).timeout(Duration::from_secs(15));
        let r = r.send().await.with_context(|| self.base.clone())?;
        if !r.status().is_success() {
            bail!("{}", failure(r).await);
        }
        Ok(())
    }

    /// Opens a task with an explicit progressive safety [`ictl_protocol::ControlMode`]: returns its id, token, and
    /// event stream, whose HTTP response acts as the lease.
    pub async fn open_with_mode(
        &self,
        title: &str,
        owner: &str,
        apps: &[String],
        mode: ictl_protocol::ControlMode,
    ) -> anyhow::Result<(TaskOpened, Events)> {
        let mut body = json!({"title": title, "owner": owner, "apps": apps});
        if !mode.is_drive() {
            body["mode"] = json!(mode.as_str());
        }
        let resp = self.post("/api/agent/tasks/open", &body).send().await.with_context(|| self.base.clone())?;
        if !resp.status().is_success() {
            bail!("{}", failure(resp).await);
        }
        let mode_guarded = resp
            .headers()
            .get(ictl_mcp::MODE_GUARD_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "1");
        if !mode.is_drive() && !mode_guarded {
            // Drop the response stream immediately so the remote viewer drops its task lease (abandoning any Drive task
            // opened by a pre-2E viewer) before `task run` ever spawns a child process.
            drop(resp);
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "远端控制台不支持 --mode {mode}（版本过旧），已中止启动任务以防静默降级为 drive；请先升级远端 iphone-control",
                    "Remote viewer does not support --mode {mode} (too old); aborted task open to avoid silently degrading to drive — upgrade the remote iphone-control first"
                )
            );
        }
        let mut events = Events::new(resp);
        match events.next().await? {
            Some(e) if e.event == "opened" => {
                if !mode.is_drive() {
                    let ack_mode =
                        e.data.get("mode").and_then(Value::as_str).and_then(ictl_protocol::ControlMode::parse);
                    if ack_mode != Some(mode) {
                        drop(events);
                        bail!(
                            "{}",
                            ictl_l10n::trf!(
                                "远端控制台未确认所请求的控制模式 {mode}，已中止启动任务以防降级为 drive",
                                "Remote viewer did not confirm requested control mode {mode}; aborted task open to avoid degrading to drive"
                            )
                        );
                    }
                }
                Ok((serde_json::from_value(e.data)?, events))
            }
            _ => bail!(ictl_l10n::tr!("控制台没有开出任务", "The viewer didn't open the task")),
        }
    }

    /// Stops the task (the platform's Ctrl-C); whether the viewer took it
    pub async fn stop(&self, id: &str) -> bool {
        // Ctrl-C waits for this: a viewer that doesn't answer mustn't keep `task run` from stopping
        let r =
            self.post(&format!("/api/agent/tasks/{id}/stop"), &json!({})).timeout(Duration::from_secs(10)).send().await;
        r.is_ok_and(|r| r.status().is_success())
    }

    /// Ends the task with the command's result, as the task (its token)
    pub async fn finish(&self, token: &str, ok: bool, summary: &str) -> anyhow::Result<()> {
        let r = self
            .post("/api/agent/tasks/finish", &json!({"ok": ok, "summary": summary}))
            .header(ictl_protocol::TASK_TOKEN_HEADER, token)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .with_context(|| self.base.clone())?;
        if !r.status().is_success() {
            bail!("{}", failure(r).await);
        }
        Ok(())
    }

    /// The task's state as the viewer lists it
    pub async fn state(&self, id: &str) -> Option<String> {
        let mut r = self.client.get(format!("{}/api/agent/tasks", self.base)).timeout(Duration::from_secs(15));
        if let Some(t) = &self.login {
            r = r.bearer_auth(t);
        }
        let v: Value = r.send().await.ok()?.json().await.ok()?;
        v["tasks"].as_array()?.iter().find(|t| t["id"] == id)?["state"].as_str().map(str::to_owned)
    }
}

/// `localhost`, `127.0.0.0/8` or `[::1]`
fn loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// What the viewer said when it refused
pub async fn failure(r: reqwest::Response) -> String {
    let status = r.status();
    if status.is_redirection() {
        let to = r.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default();
        return ictl_l10n::trf!(
            "控制台要求换个地址（HTTP {status} → {to}）：把 --url 改成这个地址再试",
            "The viewer points elsewhere (HTTP {status} → {to}): use that address as --url and try again"
        );
    }
    let text = r.text().await.unwrap_or_default();
    let message = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["message"].as_str().map(str::to_owned));
    let why = message.unwrap_or_else(|| text.trim().chars().take(200).collect());
    match status.as_u16() {
        401 => ictl_l10n::trf!("控制台没认这个登录令牌（{why}）", "The viewer didn't take the login token ({why})"),
        403 => ictl_l10n::trf!("控制台拒绝了（{why}）", "The viewer refused ({why})"),
        _ => format!("HTTP {status}: {why}"),
    }
}

/// Explicit error returned by [`Events`] when an SSE event violates framing/size limits or the stream breaks
/// (transport error, silence timeout, or truncated trailing frame) instead of silently returning `Ok(None)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    TooLarge { limit: usize },
    Timeout,
    Transport(String),
    Truncated,
}

impl std::fmt::Display for EventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(
                f,
                "{}",
                ictl_l10n::trf!(
                    "远端 SSE 事件超过大小上限（{limit} 字节）",
                    "Remote SSE event exceeded the {limit}-byte limit"
                )
            ),
            Self::Timeout => write!(
                f,
                "{}",
                ictl_l10n::tr!(
                    "远端事件流长时间无响应（连接可能已断开）",
                    "Remote event stream timed out with no data"
                )
            ),
            Self::Transport(err) => write!(
                f,
                "{}",
                ictl_l10n::trf!("远端事件流连接中断：{err}", "Remote event stream connection failed: {err}")
            ),
            Self::Truncated => write!(
                f,
                "{}",
                ictl_l10n::tr!("远端事件流在事件未完整结束前断开", "Remote event stream ended with a truncated event")
            ),
        }
    }
}

impl std::error::Error for EventError {}

/// Incremental O(n) SSE frame parser with a configurable per-event byte cap.
struct EventBuffer {
    buf: Vec<u8>,
    /// Byte offset where the next delimiter scan resumes (`buf.len().saturating_sub(3)` after a miss,
    /// since `\r\n\r\n` is 4 bytes long), avoiding O(n²) rescanning on large chunked events.
    scanned: usize,
    max_event: usize,
    #[cfg(test)]
    scanned_bytes: usize,
}

impl EventBuffer {
    fn new(max_event: usize) -> Self {
        Self {
            buf: Vec::new(),
            scanned: 0,
            max_event,
            #[cfg(test)]
            scanned_bytes: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    fn has_trailing_partial(&self) -> bool {
        self.buf.iter().any(|b| !b.is_ascii_whitespace())
    }

    fn next_block(&mut self) -> Result<Option<(Option<String>, String)>, EventError> {
        loop {
            let tail = &self.buf[self.scanned..];
            #[cfg(test)]
            {
                self.scanned_bytes += tail.len();
            }
            // events end with a blank line (CRLF too). Found in the bytes: a chunk may end inside a character
            if let Some((rel_end, rel_next)) = event_end(tail) {
                let end = self.scanned + rel_end;
                let next = self.scanned + rel_next;
                if end > self.max_event {
                    self.buf.clear();
                    self.scanned = 0;
                    return Err(EventError::TooLarge { limit: self.max_event });
                }
                let block = String::from_utf8_lossy(&self.buf[..end]).replace("\r\n", "\n");
                self.buf.drain(..next);
                self.scanned = 0;
                if let Some(e) = parse_block(&block) {
                    return Ok(Some(e));
                }
                continue;
            }
            // the bytes at the end of an unfinished frame may be the start of its separator (`\n\n`, `\r\n\r\n`), not
            // payload: the same event must not be refused just because the transport split the separator off
            if self.buf.len() - pending_separator(&self.buf) > self.max_event {
                self.buf.clear();
                self.scanned = 0;
                return Err(EventError::TooLarge { limit: self.max_event });
            }
            self.scanned = self.buf.len().saturating_sub(3);
            return Ok(None);
        }
    }
}

/// A task's events as server-sent events
pub struct Events {
    resp: reqwest::Response,
    parser: EventBuffer,
    silence: Duration,
}

impl Events {
    pub fn new(resp: reqwest::Response) -> Self {
        Self::with_max_event(resp, MAX_EVENT)
    }

    pub fn with_max_event(resp: reqwest::Response, max_event: usize) -> Self {
        Self { resp, parser: EventBuffer::new(max_event), silence: EVENT_SILENCE }
    }

    #[cfg(test)]
    fn with_silence(resp: reqwest::Response, silence: Duration) -> Self {
        Self { resp, parser: EventBuffer::new(MAX_EVENT), silence }
    }

    /// The next event; `Ok(None)` only when the response closed cleanly at an event boundary,
    /// `Err` on framing/size violation, truncated trailing event, transport error, or silence timeout.
    pub async fn next(&mut self) -> Result<Option<TaskEvent>, EventError> {
        loop {
            let Some((event, data)) = self.next_raw().await? else { return Ok(None) };
            if let Some(e) = event.and_then(|event| Some(TaskEvent { event, data: serde_json::from_str(&data).ok()? }))
            {
                return Ok(Some(e));
            }
        }
    }

    /// The next event with data, as it came: its name if it had one, and its data
    pub async fn next_raw(&mut self) -> Result<Option<(Option<String>, String)>, EventError> {
        loop {
            if let Some(ev) = self.parser.next_block()? {
                return Ok(Some(ev));
            }
            // nothing at all for this long, not even the viewer's ping every 15 s: it is gone
            match tokio::time::timeout(self.silence, self.resp.chunk()).await {
                Ok(Ok(Some(c))) => self.parser.push(&c),
                Ok(Ok(None)) => {
                    if self.parser.has_trailing_partial() {
                        return Err(EventError::Truncated);
                    }
                    return Ok(None);
                }
                Ok(Err(e)) => return Err(EventError::Transport(e.to_string())),
                Err(_) => return Err(EventError::Timeout),
            }
        }
    }
}

/// How long a task's event stream may stay silent: the viewer sends a ping every 15 s
const EVENT_SILENCE: Duration = Duration::from_secs(60);
/// Default longest event taken for task event streams: the viewer's are a few kilobytes at most
const MAX_EVENT: usize = 1024 * 1024;

/// Where the first event in `buf` ends, and where the next one starts
fn event_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, i + 2));
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (i, i + 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// How many bytes at the end of `buf` may still be the start of an event's separator (`\n\n` or `\r\n\r\n`, of which
/// the longest is 4 bytes): at most 3 bytes, which belong to the separator rather than to the event's payload
fn pending_separator(buf: &[u8]) -> usize {
    const STARTS: [&[u8]; 4] = [b"\r\n\r", b"\r\n", b"\r", b"\n"];
    STARTS.iter().find(|start| buf.ends_with(start)).map_or(0, |start| start.len())
}

/// One server-sent event: its `event:` name and `data:` lines; `None` for one without data (comments such as
/// `: ping`, a `retry:` alone)
fn parse_block(block: &str) -> Option<(Option<String>, String)> {
    let (mut event, mut data) = (None, Vec::new());
    for line in block.lines() {
        if let Some(v) = line.strip_prefix("event:") {
            event = Some(v.trim().to_owned());
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    let data = data.join("\n");
    (!data.trim().is_empty()).then_some((event, data))
}

/// One task event (named, with JSON data); `None` otherwise
#[cfg(test)]
fn parse_event(block: &str) -> Option<TaskEvent> {
    let (event, data) = parse_block(block)?;
    Some(TaskEvent { event: event?, data: serde_json::from_str(&data).ok()? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_server_sent_events() {
        assert_eq!(REMOTE_TCP_KEEPALIVE, Duration::from_secs(30));
        assert!(parse_event(": ping\n\n").is_none());
        let e = parse_event("event: opened\ndata: {\"id\":\"a\",\"token\":\"b\"}\n\n").unwrap();
        assert_eq!((e.event.as_str(), e.data["token"].as_str()), ("opened", Some("b")));
        let e = parse_event("event: step\ndata:{\"id\":1}\n").unwrap();
        assert_eq!(e.data["id"], 1);
        assert!(parse_event("data: {}\n\n").is_none(), "no event name");
        // MCP over HTTP: events without a name, priming ones without data
        assert_eq!(parse_block("id: 1\nretry: 3000\ndata:\n"), None);
        assert_eq!(parse_block("data: {\"id\":1}"), Some((None, "{\"id\":1}".into())));
        assert_eq!(event_end(b"data: 1\r\n\r\ndata: 2\n\n"), Some((7, 11)));
        assert_eq!(event_end(b"data: 1\n\ndata: 2\r\n\r\n"), Some((7, 9)));
        assert_eq!(event_end("data: \"设".as_bytes()), None, "not yet");
    }

    /// An event that never ends (no blank line in more than a megabyte) ends the stream instead of growing for ever
    #[tokio::test]
    async fn an_event_without_end_ends_the_stream() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut head = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut head).await;
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: step\ndata: ")
                .await
                .unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..32 {
                if s.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        // as `Remote::new` does: a client built without a crypto provider panics, unless another test happened to
        // install one first in this process
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let mut events = Events::new(resp);
        let next = tokio::time::timeout(Duration::from_secs(10), events.next_raw()).await.expect("not waited for");
        assert_eq!(next, Err(EventError::TooLarge { limit: MAX_EVENT }));
        assert_eq!(events.parser.buf.len(), 0, "oversized buffer must be cleared on error");
        server.abort();
    }

    #[test]
    fn event_buffer_scans_linearly_handles_split_delimiters_and_rejects_oversized_events() {
        // 1. O(n) incremental scanning across 200 × 1 KiB chunks (200 KiB payload).
        let mut p = EventBuffer::new(512 * 1024);
        p.push(b"data: ");
        let chunk = vec![b'a'; 1024];
        for _ in 0..200 {
            p.push(&chunk);
            assert_eq!(p.next_block().unwrap(), None);
        }
        p.push(b"\n\n");
        let (ev, data) = p.next_block().unwrap().expect("complete event");
        assert_eq!(ev, None);
        assert_eq!(data.len(), 200 * 1024);
        // Linear scan inspects at most ~total_len + 3 bytes per chunk; quadratic would exceed 20 MiB.
        assert!(
            p.scanned_bytes < 400_000,
            "expected O(n) scan bytes (<400k), got {} (quadratic rescan regression)",
            p.scanned_bytes
        );

        // 2. Every possible split of `\n\n` and `\r\n\r\n` across chunk boundaries must be detected.
        for (a, b) in [
            (&b"data: one\n"[..], &b"\n"[..]),
            (&b"data: one\r"[..], &b"\n\r\n"[..]),
            (&b"data: one\r\n"[..], &b"\r\n"[..]),
            (&b"data: one\r\n\r"[..], &b"\n"[..]),
        ] {
            let mut sp = EventBuffer::new(1024);
            sp.push(a);
            assert_eq!(sp.next_block().unwrap(), None);
            sp.push(b);
            assert_eq!(sp.next_block().unwrap(), Some((None, "one".into())));
        }

        // 3. Even a single complete chunk exceeding `max_event` returns explicit `EventError::TooLarge`.
        let mut tiny = EventBuffer::new(32);
        tiny.push(b"data: 0123456789012345678901234567890123456789\n\n");
        assert_eq!(tiny.next_block(), Err(EventError::TooLarge { limit: 32 }));
    }

    /// An event exactly at the byte limit is accepted however the transport splits it, so the separator's own
    /// bytes crossing a chunk boundary never make the same event TooLarge
    #[test]
    fn an_event_at_the_limit_is_accepted_whatever_chunk_splits_its_separator() {
        for (event, limit) in [(&b"data: one\n\n"[..], 9usize), (&b"data: one\r\n\r\n"[..], 9)] {
            let mut whole = EventBuffer::new(limit);
            whole.push(event);
            assert_eq!(whole.next_block().unwrap(), Some((None, "one".into())), "one chunk: {:?}", event);

            // every split across two chunks
            for cut in 1..event.len() {
                let mut p = EventBuffer::new(limit);
                p.push(&event[..cut]);
                if let Some(ev) = p.next_block().unwrap() {
                    assert_eq!(ev, (None, "one".into()), "cut {cut}");
                    continue;
                }
                p.push(&event[cut..]);
                assert_eq!(p.next_block().unwrap(), Some((None, "one".into())), "cut {cut}: {:?}", event);
            }

            // and one byte at a time
            let mut p = EventBuffer::new(limit);
            let mut got = None;
            for b in event {
                p.push(&[*b]);
                if let Some(ev) = p.next_block().unwrap() {
                    got = Some(ev);
                }
            }
            assert_eq!(got, Some((None, "one".into())), "byte by byte: {:?}", event);

            // one byte more than the limit is still refused, split or not
            let mut over = EventBuffer::new(limit - 1);
            over.push(&event[..event.len() - 2]);
            assert_eq!(over.next_block(), Err(EventError::TooLarge { limit: limit - 1 }));
        }
    }

    /// A remote SSE stream that ends mid-event, resets its chunked transfer, or stays silent past its timeout returns
    /// an explicit `EventError` instead of pretending the stream ended cleanly (`Ok(None)`).
    #[tokio::test]
    async fn broken_or_silent_sse_stream_returns_explicit_event_error() {
        use tokio::io::AsyncWriteExt;

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let accept_req = async |l: &tokio::net::TcpListener| {
                let (mut s, _) = l.accept().await.unwrap();
                let mut head = [0u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut head).await;
                s
            };
            // 1. Complete first event, then truncated trailing frame on clean EOF.
            let mut s = accept_req(&listener).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: task\ndata: {\"id\":\"t1\"}\n\nevent: step\ndata: {\"id\":",
            )
            .await
            .unwrap();
            drop(s);

            // 2. Chunked encoding cut before final 0-length chunk (transport error).
            let mut s = accept_req(&listener).await;
            let ev = b"event: task\ndata: {\"id\":\"t1\"}\n\n";
            let hdr = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n",
                ev.len()
            );
            s.write_all(hdr.as_bytes()).await.unwrap();
            s.write_all(ev).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            drop(s);

            // 3. Stays open and silent past the silence deadline.
            let mut s = accept_req(&listener).await;
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(s);
        });

        // 1. Truncated trailing event -> EventError::Truncated
        let resp = client.get(format!("http://{addr}/1")).send().await.unwrap();
        let mut events = Events::new(resp);
        assert_eq!(events.next().await.unwrap().unwrap().event, "task");
        assert_eq!(events.next().await, Err(EventError::Truncated));

        // 2. Cut chunked transfer -> EventError::Transport
        let resp = client.get(format!("http://{addr}/2")).send().await.unwrap();
        let mut events = Events::new(resp);
        assert_eq!(events.next().await.unwrap().unwrap().event, "task");
        assert!(matches!(events.next().await, Err(EventError::Transport(_))));

        // 3. Silence timeout -> EventError::Timeout
        let resp = client.get(format!("http://{addr}/3")).send().await.unwrap();
        let mut events = Events::with_silence(resp, Duration::from_millis(80));
        assert_eq!(events.next().await, Err(EventError::Timeout));

        server.abort();
    }

    #[test]
    fn the_address_is_the_viewer_s() {
        let r = Remote::new("https://nas.local:8202/mcp/", None, None).unwrap();
        assert_eq!(r.base, "https://nas.local:8202");
        let env = r.env();
        assert!(env.contains(&(MCP_URL_ENV, "https://nas.local:8202/mcp".into())));
        assert!(Remote::new("nas.local:8202", None, None).is_err());
        // tokens in the clear only to this machine
        assert!(Remote::new("http://192.168.1.5:8202", None, None).is_err());
        assert!(Remote::new("http://nas.local:8202", None, None).is_err());
        for local in ["http://127.0.0.1:8202", "http://localhost:8202", "http://[::1]:8202"] {
            assert!(Remote::new(local, None, None).is_ok(), "{local}");
        }
    }

    #[tokio::test]
    async fn open_with_mode_fails_closed_against_legacy_viewer_and_accepts_2e_viewer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        async fn spawn_sse_viewer(
            extra_header: &'static str,
            opened_json: &'static str,
        ) -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<()>, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut req = [0u8; 2048];
                    let _ = s.read(&mut req).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{extra_header}Transfer-Encoding: chunked\r\n\r\n"
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let body = format!("event: opened\ndata: {opened_json}\n\n");
                    let chunk = format!("{:x}\r\n{body}\r\n", body.len());
                    let _ = s.write_all(chunk.as_bytes()).await;
                    let _ = s.flush().await;
                    // Wait until client closes the stream (lease abandoned on refusal or drop).
                    let mut drain = [0u8; 64];
                    while matches!(s.read(&mut drain).await, Ok(n) if n > 0) {}
                    let _ = closed_tx.send(());
                }
            });
            (addr, closed_rx, handle)
        }

        // 1. Legacy viewer (missing `x-iphone-control-mode-guard: 1` and `mode`):
        //    - Non-drive (`Guide`) MUST fail closed and drop the SSE stream immediately (abandoning remote lease).
        let (legacy_addr, legacy_closed, legacy_srv) =
            spawn_sse_viewer("", r#"{"id":"legacy-1","token":"tok-1"}"#).await;
        let legacy_remote = Remote::new(&format!("http://{legacy_addr}"), None, None).unwrap();
        let err = match legacy_remote.open_with_mode("t", "claude", &[], ictl_protocol::ControlMode::Guide).await {
            Ok(_) => panic!("non-drive open_with_mode must fail closed against legacy viewer"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("guide")
                || err.to_string().contains("升级")
                || err.to_string().contains("upgrade"),
            "{err}"
        );
        tokio::time::timeout(Duration::from_secs(2), legacy_closed)
            .await
            .expect("client must close SSE lease stream immediately on legacy refusal")
            .unwrap();
        legacy_srv.abort();

        //    - Default `Drive` still works against a legacy viewer for backward compatibility.
        let (legacy_drive_addr, _rx2, legacy_drive_srv) =
            spawn_sse_viewer("", r#"{"id":"legacy-2","token":"tok-2"}"#).await;
        let legacy_drive = Remote::new(&format!("http://{legacy_drive_addr}"), None, None).unwrap();
        let (task, _events) = legacy_drive
            .open_with_mode("t", "claude", &[], ictl_protocol::ControlMode::Drive)
            .await
            .expect("Drive mode stays compatible with legacy viewers");
        assert_eq!(task.id, "legacy-2");
        drop(_events);
        legacy_drive_srv.abort();

        // 2. 2E viewer advertising `x-iphone-control-mode-guard: 1` + matching `"mode":"guide"` succeeds.
        let (ok_addr, _rx3, ok_srv) =
            spawn_sse_viewer("x-iphone-control-mode-guard: 1\r\n", r#"{"id":"v2e-1","token":"tok-3","mode":"guide"}"#)
                .await;
        let ok_remote = Remote::new(&format!("http://{ok_addr}"), None, None).unwrap();
        let (task_ok, _events_ok) = ok_remote
            .open_with_mode("t", "claude", &[], ictl_protocol::ControlMode::Guide)
            .await
            .expect("2E viewer with matching header and mode must succeed");
        assert_eq!(task_ok.id, "v2e-1");
        drop(_events_ok);
        ok_srv.abort();

        // 3. Mismatched `opened.mode` (e.g. viewer silently opened `drive` instead of `guide`) fails closed.
        let (bad_addr, bad_closed, bad_srv) = spawn_sse_viewer(
            "x-iphone-control-mode-guard: 1\r\n",
            r#"{"id":"v2e-bad","token":"tok-4","mode":"drive"}"#,
        )
        .await;
        let bad_remote = Remote::new(&format!("http://{bad_addr}"), None, None).unwrap();
        assert!(
            bad_remote.open_with_mode("t", "claude", &[], ictl_protocol::ControlMode::Guide).await.is_err(),
            "mismatched opened.mode must fail closed"
        );
        tokio::time::timeout(Duration::from_secs(2), bad_closed)
            .await
            .expect("client must drop mismatched stream immediately")
            .unwrap();
        bad_srv.abort();
    }
}
