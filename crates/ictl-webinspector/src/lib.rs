//! Client for the iOS Web Inspector service (`com.apple.webinspector`, started through lockdown).
//!
//! It is what Safari's Develop menu talks to. The phone needs Settings → Safari → Advanced → Web Inspector on, and
//! a page is only listed when it is inspectable: Safari tabs, and WebViews of apps built for debugging or with
//! `isInspectable` set.
//!
//! The service speaks binary plists (a 4-byte big-endian length, then the plist), each
//! `{__selector, __argument}`. The flow:
//!
//! 1. `_rpc_reportIdentifier:` with our connection ID; the phone answers with the connected applications
//!    (`_rpc_reportConnectedApplicationList:`).
//! 2. `_rpc_forwardGetListing:` per application → `_rpc_applicationSentListing:` with its pages.
//! 3. `_rpc_forwardSocketSetup:` attaches to a page; `_rpc_forwardSocketData:` carries Web Inspector protocol
//!    JSON to it and `_rpc_applicationSentData:` back. Current WebKit wraps that in the `Target` domain
//!    (`Target.sendMessageToTarget` / `Target.dispatchMessageFromTarget`); older versions take commands directly.
//! 4. `_rpc_forwardDidClose:` detaches.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use idevice::{Idevice, IdeviceError, IdeviceService, ReadWrite, provider::IdeviceProvider};
use plist::{Dictionary, Value};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

/// Messages larger than this are refused (a listing or an evaluation result is far smaller)
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// Writing one message; a phone that stops reading must not hold the caller forever
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Time kept back from the target probe so a direct command (older WebKit, no page target announced) still runs
const DIRECT_COMMAND_RESERVE: Duration = Duration::from_millis(250);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Device(#[from] IdeviceError),
    #[error("Web Inspector connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("Web Inspector message: {0}")]
    Plist(#[from] plist::Error),
    #[error("Web Inspector: {0}")]
    Protocol(String),
    /// The page didn't answer in time. The connection stays usable: reads are cancel-safe and late answers for the
    /// closed session are dropped
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The page refused a command (for example an object that went away when the page navigated). The connection
    /// stays usable
    #[error("Web Inspector: {0}")]
    Command(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// An application that hosts inspectable content (Safari, an app, or a WebContent process acting for one)
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
    pub bundle_id: String,
    /// For a WebContent proxy: the application it renders for
    pub host: Option<String>,
    pub active: bool,
}

/// An inspectable page, WebView or JavaScript context
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub app_id: String,
    pub id: u64,
    /// `WIRTypeWebPage`, `WIRTypeWeb`, `WIRTypeJavaScript`, `WIRTypeServiceWorker`, … without the `WIRType` prefix
    pub kind: String,
    pub title: String,
    pub url: String,
    /// Another debugger (Safari's Web Inspector, for example) is attached
    pub in_use: bool,
}

/// What a JavaScript evaluation returned
#[derive(Debug, Clone, PartialEq)]
pub enum Eval {
    /// The value, serialized to JSON by the page (`returnByValue`); `undefined` becomes `None`
    Value(Option<serde_json::Value>),
    /// The expression threw; the exception's description
    Thrown(String),
}

pub struct WebInspector {
    socket: Box<dyn ReadWrite>,
    connection: String,
    apps: BTreeMap<String, App>,
    listings: HashMap<String, Vec<Page>>,
    /// Inspector protocol messages that arrived for a session, by sender ID
    data: HashMap<String, Vec<serde_json::Value>>,
    /// Senders of the sessions open right now; data for any other sender (a late answer after a timeout) is dropped
    open_sessions: HashSet<String>,
    /// Evaluation sessions whose future was cancelled before `_rpc_forwardDidClose:` could be sent; closed before
    /// reusing the connection so WebKit on the phone releases the session cleanly.
    dirty_sessions: Vec<(Page, String)>,
    /// Bytes read but not yet a whole message: reading appends here, so a read cancelled by a timeout loses nothing
    rbuf: Vec<u8>,
    /// Reusable heap read buffer so `read_message`'s future doesn't hold a 64 KiB array on the stack across `.await`
    scratch: Vec<u8>,
    /// Pieces of a message the phone split up (`WIRPartialMessageKey`)
    partial: Vec<u8>,
    reported: bool,
    /// A write stopped half-way (timed out, failed, or cancelled): the stream is out of step, nothing more is sent on it
    broken: bool,
}

impl WebInspector {
    fn with_socket(socket: Box<dyn ReadWrite>) -> Self {
        Self {
            socket,
            connection: uuid::Uuid::new_v4().to_string().to_uppercase(),
            apps: BTreeMap::new(),
            listings: HashMap::new(),
            data: HashMap::new(),
            open_sessions: HashSet::new(),
            dirty_sessions: Vec::new(),
            rbuf: Vec::new(),
            scratch: Vec::new(),
            partial: Vec::new(),
            reported: false,
            broken: false,
        }
    }
}

impl IdeviceService for WebInspector {
    fn service_name() -> std::borrow::Cow<'static, str> {
        "com.apple.webinspector".into()
    }

    async fn from_stream(idevice: Idevice) -> std::result::Result<Self, IdeviceError> {
        let socket = idevice.get_socket().ok_or(IdeviceError::NoEstablishedConnection)?;
        Ok(Self::with_socket(socket))
    }

    fn get_socket(&mut self) -> Option<&mut Box<dyn ReadWrite>> {
        Some(&mut self.socket)
    }
}

impl WebInspector {
    /// Connects through lockdown and announces this client
    pub async fn open(provider: &dyn IdeviceProvider) -> Result<Self> {
        let mut w = Self::connect(provider).await?;
        w.send("_rpc_reportIdentifier:", Dictionary::new()).await?;
        Ok(w)
    }

    /// Wraps an already-started `com.apple.webinspector` stream (e.g. from
    /// [`idevice::lockdown::LockdownClient::start_service_stream`]) and announces this client.
    pub async fn open_stream(idevice: Idevice) -> Result<Self> {
        let mut w = Self::from_stream(idevice).await?;
        w.send("_rpc_reportIdentifier:", Dictionary::new()).await?;
        Ok(w)
    }

    /// Every inspectable page of every application. Waits up to `wait` for the applications to answer; pages of
    /// applications that don't answer in time are left out
    pub async fn pages(&mut self, wait: Duration) -> Result<(Vec<App>, Vec<Page>)> {
        self.close_dirty_sessions().await;
        let deadline = Instant::now() + wait;
        // asked again every time: on a kept connection, applications may have come and gone since
        self.reported = false;
        self.send("_rpc_getConnectedApplications:", Dictionary::new()).await?;
        while !self.reported {
            if !self.recv_until(deadline).await? {
                // unlike a slow page, a phone that doesn't report its applications means the connection is stuck
                return Err(Error::Protocol("the phone didn't report its applications in time".into()));
            }
        }
        self.listings.clear();
        let ids: Vec<String> = self.apps.keys().cloned().collect();
        for id in &ids {
            let mut a = Dictionary::new();
            a.insert("WIRApplicationIdentifierKey".into(), id.clone().into());
            self.send("_rpc_forwardGetListing:", a).await?;
        }
        // suspended apps (in the background) don't answer; only wait for the active ones and the WebContent processes
        // working for them
        let awake = |a: &App, apps: &BTreeMap<String, App>| {
            a.active || a.host.as_ref().and_then(|h| apps.get(h)).is_some_and(|h| h.active)
        };
        let waiting: Vec<String> = self.apps.values().filter(|a| awake(a, &self.apps)).map(|a| a.id.clone()).collect();
        while waiting.iter().any(|id| !self.listings.contains_key(id)) {
            if !self.recv_until(deadline).await? {
                break;
            }
        }
        let pages = ids.iter().flat_map(|id| self.listings.get(id).cloned().unwrap_or_default()).collect();
        Ok((self.apps.values().cloned().collect(), pages))
    }

    /// Whether a write stopped half-way: the stream is out of step, and the connection should be opened again (a
    /// value may still have come back from the call that found it so)
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Sends `_rpc_forwardDidClose:` for any prior `evaluate` sessions whose future was dropped mid-flight.
    async fn close_dirty_sessions(&mut self) {
        let dirty = std::mem::take(&mut self.dirty_sessions);
        for (page, sender) in dirty {
            self.open_sessions.remove(&sender);
            self.data.remove(&sender);
            if !self.broken {
                let mut close = self.page_args(&page);
                close.insert("WIRSenderKey".into(), sender.into());
                let _ = self.send("_rpc_forwardDidClose:", close).await;
            }
        }
    }

    /// Evaluates `expression` in a page and returns its value. A promise is awaited
    pub async fn evaluate(&mut self, page: &Page, expression: &str, timeout: Duration) -> Result<Eval> {
        self.close_dirty_sessions().await;
        let deadline = Instant::now() + timeout;
        let sender = uuid::Uuid::new_v4().to_string().to_uppercase();
        self.open_sessions.insert(sender.clone());
        let mut guard = EvalGuard { inspector: self, page: page.clone(), sender: Some(sender.clone()) };
        let result = guard.inspector.evaluate_in(page, &sender, expression, deadline).await;
        // Normal completion: disarm the cancellation guard, remove local session state first, and close on the phone.
        guard.sender = None;
        drop(guard);
        self.data.remove(&sender);
        self.open_sessions.remove(&sender);
        // closed and forgotten whichever way it went (a setup that failed left both behind, the session's messages
        // kept piling up); a close that can't be written marks the connection broken ([`Self::is_broken`])
        let mut close = self.page_args(page);
        close.insert("WIRSenderKey".into(), sender.into());
        let _ = self.send("_rpc_forwardDidClose:", close).await;
        result
    }

    async fn evaluate_in(&mut self, page: &Page, sender: &str, expression: &str, deadline: Instant) -> Result<Eval> {
        let mut setup = self.page_args(page);
        setup.insert("WIRSenderKey".into(), sender.to_owned().into());
        setup.insert("WIRMessageDataTypeChunkSupportedKey".into(), 0.into());
        setup.insert("WIRAutomaticallyPause".into(), false.into());
        self.send("_rpc_forwardSocketSetup:", setup).await?;

        let mut session = Session { sender: sender.to_owned(), target: None, next_id: 1 };
        // current WebKit announces the page target first; older versions take commands directly
        let probe_cap = deadline.checked_sub(DIRECT_COMMAND_RESERVE).unwrap_or(deadline);
        let probe = (Instant::now() + Duration::from_millis(1500)).min(probe_cap);
        while session.target.is_none() {
            let got = self.take_data(&session.sender);
            for m in got {
                if m["method"] == "Target.targetCreated" && m["params"]["targetInfo"]["type"] == "page" {
                    session.target = m["params"]["targetInfo"]["targetId"].as_str().map(str::to_owned);
                }
            }
            if session.target.is_some() || !self.recv_until(probe).await? {
                break;
            }
        }

        self.run_eval(page, &mut session, expression, deadline).await
    }

    async fn run_eval(&mut self, page: &Page, s: &mut Session, expression: &str, deadline: Instant) -> Result<Eval> {
        // Evaluate to a remote object first: with returnByValue WebKit would serialize a promise right away (as {}).
        // Then await a promise, or fetch an object's value; primitives already carry it
        let r = self.command(page, s, "Runtime.evaluate", json!({"expression": expression}), deadline).await?;
        let id = r["result"]["objectId"].clone();
        // WebKit marks promises by class name (Chrome uses subtype "promise"); functions have no JSON value
        let r = if r["wasThrown"] == true || id.is_null() || r["result"]["type"] == "function" {
            r
        } else if r["result"]["className"] == "Promise" || r["result"]["subtype"] == "promise" {
            let p = json!({"promiseObjectId": id, "returnByValue": true});
            self.command(page, s, "Runtime.awaitPromise", p, deadline).await?
        } else {
            let f =
                json!({"objectId": id, "functionDeclaration": "function() { return this; }", "returnByValue": true});
            let v = self.command(page, s, "Runtime.callFunctionOn", f, deadline).await?;
            // a DOM node or similar serializes to {}; its description ("body", "div#app") says more
            let empty = v["result"]["value"].as_object().is_some_and(|o| o.is_empty());
            let plain = r["result"]["className"] == "Object" || r["result"]["subtype"] == "array";
            if v["result"].get("value").is_some() && (!empty || plain) { v } else { r }
        };
        eval_result(&r)
    }

    /// Sends one Web Inspector protocol command to the page and waits for its result
    async fn command(
        &mut self,
        page: &Page,
        s: &mut Session,
        method: &str,
        params: serde_json::Value,
        deadline: Instant,
    ) -> Result<serde_json::Value> {
        if Instant::now() >= deadline {
            // too late to ask: the page may change only if its answer can still be read
            return Err(Error::Timeout("the page to answer"));
        }
        let id = s.next_id;
        s.next_id += 1;
        let inner = json!({"id": id, "method": method, "params": params});
        let msg = match &s.target {
            Some(t) => json!({"id": id + 1_000_000, "method": "Target.sendMessageToTarget",
                "params": {"targetId": t, "message": inner.to_string()}}),
            None => inner,
        };
        let mut a = self.page_args(page);
        a.insert("WIRSessionIdentifierKey".into(), s.sender.clone().into());
        a.insert("WIRSenderKey".into(), s.sender.clone().into());
        a.insert("WIRSocketDataKey".into(), Value::Data(msg.to_string().into_bytes()));
        self.send_until("_rpc_forwardSocketData:", a, deadline).await?;
        let outer = s.target.as_ref().map(|_| id + 1_000_000);
        loop {
            for m in self.take_data(&s.sender) {
                if let Some(r) = answer_to(&m, id, outer) {
                    return r;
                }
            }
            if !self.recv_until(deadline).await? {
                return Err(Error::Timeout("the page to answer"));
            }
        }
    }

    fn page_args(&self, page: &Page) -> Dictionary {
        let mut a = Dictionary::new();
        a.insert("WIRApplicationIdentifierKey".into(), page.app_id.clone().into());
        a.insert("WIRPageIdentifierKey".into(), page.id.into());
        a
    }

    fn take_data(&mut self, sender: &str) -> Vec<serde_json::Value> {
        self.data.remove(sender).unwrap_or_default()
    }

    async fn send(&mut self, selector: &str, args: Dictionary) -> Result<()> {
        self.send_until(selector, args, Instant::now() + SEND_TIMEOUT).await
    }

    /// Writes one message, bounded by `deadline` as well as [`SEND_TIMEOUT`]
    async fn send_until(&mut self, selector: &str, mut args: Dictionary, deadline: Instant) -> Result<()> {
        if self.broken {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the Web Inspector connection is out of step",
            )
            .into());
        }
        args.insert("WIRConnectionIdentifierKey".into(), self.connection.clone().into());
        let mut msg = Dictionary::new();
        msg.insert("__selector".into(), selector.into());
        msg.insert("__argument".into(), Value::Dictionary(args));
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &Value::Dictionary(msg))?;
        let mut framed = (body.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&body);
        // Guard the write so timeout, I/O error, OR future cancellation mid-write always marks the connection broken.
        let mut wg = WriteGuard { broken: &mut self.broken, done: false };
        let write = async {
            self.socket.write_all(&framed).await?;
            self.socket.flush().await
        };
        let write_deadline = deadline.min(Instant::now() + SEND_TIMEOUT);
        let r = tokio::time::timeout_at(write_deadline, write).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "the phone stopped reading Web Inspector messages")
        });
        if matches!(r, Ok(Ok(()))) {
            wg.done = true;
        }
        drop(wg);
        r??;
        Ok(())
    }

    /// Reads and handles one message; `false` when `deadline` passed first
    async fn recv_until(&mut self, deadline: Instant) -> Result<bool> {
        let Ok(msg) = tokio::time::timeout_at(deadline, self.read_message()).await else {
            return Ok(false);
        };
        let msg = msg?;
        if let Some(m) = self.unchunk(msg)? {
            self.handle(m);
        }
        Ok(true)
    }

    /// Reads one message. Cancel-safe: bytes go into [`Self::rbuf`] first, and a single `read` call loses nothing when
    /// it is cancelled, so a timeout around this never leaves the stream out of step
    async fn read_message(&mut self) -> Result<Dictionary> {
        if self.scratch.is_empty() {
            self.scratch.resize(64 * 1024, 0);
        }
        loop {
            if let Some(body) = take_frame(&mut self.rbuf)? {
                return Ok(plist::from_bytes(&body)?);
            }
            let n = self.socket.read(&mut self.scratch).await?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            self.rbuf.extend_from_slice(&self.scratch[..n]);
        }
    }

    fn unchunk(&mut self, msg: Dictionary) -> Result<Option<Dictionary>> {
        unchunk_into(&mut self.partial, msg)
    }

    fn handle(&mut self, msg: Dictionary) {
        let selector = msg.get("__selector").and_then(Value::as_string).unwrap_or_default();
        let empty = Dictionary::new();
        let arg = msg.get("__argument").and_then(Value::as_dictionary).unwrap_or(&empty);
        match selector {
            "_rpc_reportConnectedApplicationList:" => {
                self.apps.clear();
                if let Some(list) = arg.get("WIRApplicationDictionaryKey").and_then(Value::as_dictionary) {
                    for v in list.values() {
                        if let Some(a) = v.as_dictionary().and_then(parse_app) {
                            self.apps.insert(a.id.clone(), a);
                        }
                    }
                }
                self.reported = true;
            }
            "_rpc_applicationConnected:" | "_rpc_applicationUpdated:" => {
                if let Some(a) = parse_app(arg) {
                    self.apps.insert(a.id.clone(), a);
                }
            }
            "_rpc_applicationDisconnected:" => {
                if let Some(id) = arg.get("WIRApplicationIdentifierKey").and_then(Value::as_string) {
                    self.apps.remove(id);
                    self.listings.remove(id);
                }
            }
            "_rpc_applicationSentListing:" => {
                if let Some(id) = arg.get("WIRApplicationIdentifierKey").and_then(Value::as_string) {
                    self.listings.insert(id.to_owned(), parse_listing(id, arg));
                }
            }
            "_rpc_applicationSentData:" => {
                let dest = arg.get("WIRDestinationKey").and_then(Value::as_string);
                let data = arg.get("WIRMessageDataKey").and_then(Value::as_data);
                if let (Some(dest), Some(data)) = (dest, data)
                    && self.open_sessions.contains(dest)
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(data)
                {
                    self.data.entry(dest.to_owned()).or_default().push(v);
                }
            }
            other => tracing::trace!("webinspector: {other}"),
        }
    }
}

/// One whole frame (4-byte big-endian length, then the body) from the front of `buf`, if it has arrived
fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    let Some(len) = buf.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize) else {
        return Ok(None);
    };
    if len > MAX_MESSAGE {
        return Err(Error::Protocol(format!("message of {len} bytes")));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let body = buf[4..4 + len].to_vec();
    buf.drain(..4 + len);
    Ok(Some(body))
}

/// Puts split messages back together: parts come as `WIRPartialMessageKey`, the last as `WIRFinalMessageKey`
fn unchunk_into(partial: &mut Vec<u8>, msg: Dictionary) -> Result<Option<Dictionary>> {
    let arg = msg.get("__argument").and_then(Value::as_dictionary);
    if let Some(part) = arg.and_then(|a| a.get("WIRPartialMessageKey")).and_then(Value::as_data) {
        if partial.len() + part.len() > MAX_MESSAGE {
            partial.clear();
            return Err(Error::Protocol(format!("split message over {MAX_MESSAGE} bytes")));
        }
        partial.extend_from_slice(part);
        return Ok(None);
    }
    if let Some(last) = arg.and_then(|a| a.get("WIRFinalMessageKey")).and_then(Value::as_data) {
        // the last piece counts too: the pieces before it under the limit, then a huge last one
        if partial.len() + last.len() > MAX_MESSAGE {
            partial.clear();
            return Err(Error::Protocol(format!("split message over {MAX_MESSAGE} bytes")));
        }
        partial.extend_from_slice(last);
        let whole = std::mem::take(partial);
        return Ok(Some(plist::from_bytes(&whole)?));
    }
    Ok(Some(msg))
}

struct EvalGuard<'a> {
    inspector: &'a mut WebInspector,
    page: Page,
    sender: Option<String>,
}

impl Drop for EvalGuard<'_> {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            self.inspector.open_sessions.remove(&sender);
            self.inspector.data.remove(&sender);
            self.inspector.dirty_sessions.push((self.page.clone(), sender));
        }
    }
}

struct WriteGuard<'a> {
    broken: &'a mut bool,
    done: bool,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            *self.broken = true;
        }
    }
}

struct Session {
    sender: String,
    /// The page target when WebKit uses the `Target` domain
    target: Option<String>,
    next_id: u64,
}

fn parse_app(d: &Dictionary) -> Option<App> {
    let s = |k: &str| d.get(k).and_then(Value::as_string).unwrap_or_default().to_owned();
    let id = s("WIRApplicationIdentifierKey");
    if id.is_empty() {
        return None;
    }
    let proxy = d.get("WIRIsApplicationProxyKey").and_then(Value::as_boolean).unwrap_or(false);
    // WebKit reports the active flag as a boolean or as 0/1, depending on the version
    let active = d
        .get("WIRIsApplicationActiveKey")
        .and_then(|v| v.as_boolean().or_else(|| v.as_unsigned_integer().map(|n| n != 0)))
        .unwrap_or(false);
    Some(App {
        name: s("WIRApplicationNameKey"),
        bundle_id: s("WIRApplicationBundleIdentifierKey"),
        host: proxy.then(|| s("WIRHostApplicationIdentifierKey")).filter(|h| !h.is_empty()),
        active,
        id,
    })
}

fn parse_listing(app_id: &str, arg: &Dictionary) -> Vec<Page> {
    let Some(listing) = arg.get("WIRListingKey").and_then(Value::as_dictionary) else {
        return Vec::new();
    };
    let mut pages: Vec<Page> = listing
        .values()
        .filter_map(Value::as_dictionary)
        .filter_map(|p| {
            let s = |k: &str| p.get(k).and_then(Value::as_string).unwrap_or_default().to_owned();
            let kind = p
                .get("WIRTypeKey")
                .and_then(Value::as_string)
                .map(|v| v.strip_prefix("WIRType").unwrap_or(v))
                .unwrap_or_default()
                .to_owned();
            Some(Page {
                app_id: app_id.to_owned(),
                id: p.get("WIRPageIdentifierKey")?.as_unsigned_integer()?,
                kind,
                title: s("WIRTitleKey"),
                url: s("WIRURLKey"),
                in_use: p.get("WIRConnectionIdentifierKey").is_some(),
            })
        })
        .collect();
    pages.sort_by_key(|p| p.id);
    pages
}

/// The answer to command `id` in `m`, if it is one; or the error of `outer`, the `Target.sendMessageToTarget` that
/// carried it: when that is refused (the target went away), no answer to the command comes, and waiting for one ran
/// to the timeout
fn answer_to(m: &serde_json::Value, id: u64, outer: Option<u64>) -> Option<Result<serde_json::Value>> {
    if let Some(r) = response_for(m, id) {
        return Some(r);
    }
    match outer.and_then(|o| response_for(m, o)) {
        Some(Err(e)) => Some(Err(e)),
        _ => None,
    }
}

/// The result of command `id` in an inspector message, unwrapping `Target.dispatchMessageFromTarget`
fn response_for(m: &serde_json::Value, id: u64) -> Option<Result<serde_json::Value>> {
    let inner;
    let m = if m["method"] == "Target.dispatchMessageFromTarget" {
        inner = serde_json::from_str::<serde_json::Value>(m["params"]["message"].as_str()?).ok()?;
        &inner
    } else {
        m
    };
    if m["id"].as_u64() != Some(id) {
        return None;
    }
    Some(match (m.get("error"), m.get("result")) {
        (Some(e), _) => Err(Error::Command(e["message"].as_str().unwrap_or("command failed").to_owned())),
        (None, Some(r)) => Ok(r.clone()),
        // a reply with neither is incomplete, never a value
        (None, None) => Err(Error::Protocol(format!("the page's reply to command {id} has no result"))),
    })
}

fn eval_result(r: &serde_json::Value) -> Result<Eval> {
    let v = &r["result"];
    if v.get("type").and_then(serde_json::Value::as_str).is_none() {
        return Err(Error::Protocol("the page's reply carries no result object".into()));
    }
    if r["wasThrown"] == true {
        return Ok(Eval::Thrown(v["description"].as_str().unwrap_or("exception").to_owned()));
    }
    if v["type"] == "undefined" {
        return Ok(Eval::Value(None));
    }
    Ok(match v.get("value") {
        Some(x) => Eval::Value(Some(x.clone())),
        // functions, symbols and objects that can't be serialized come back without a value
        None => Eval::Value(v.get("description").cloned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(v: serde_json::Value) -> Dictionary {
        plist::to_value(&v).unwrap().into_dictionary().unwrap()
    }

    /// Frames come out whole however the bytes arrive, so a read cut off by a timeout loses nothing
    #[test]
    fn frames_survive_partial_reads() {
        let frame = |body: &[u8]| [(body.len() as u32).to_be_bytes().to_vec(), body.to_vec()].concat();
        let stream = [frame(b"hello"), frame(b""), frame(b"world!")].concat();
        let mut buf = Vec::new();
        let mut out = Vec::new();
        for byte in stream {
            buf.push(byte);
            while let Some(f) = take_frame(&mut buf).unwrap() {
                out.push(f);
            }
        }
        assert_eq!(out, [b"hello".to_vec(), Vec::new(), b"world!".to_vec()]);
        assert!(buf.is_empty());
        let mut huge = (u32::MAX).to_be_bytes().to_vec();
        assert!(take_frame(&mut huge).is_err());
    }

    #[test]
    fn split_messages_are_capped() {
        let part = |n: usize| dict(json!({"__argument": {}})).tap_part(n);
        let mut partial = vec![0u8; MAX_MESSAGE - 10];
        assert!(unchunk_into(&mut partial, part(20)).is_err());
        assert!(partial.is_empty(), "the pieces are dropped");
        assert!(unchunk_into(&mut partial, part(20)).unwrap().is_none(), "a new message can start");
    }

    /// The last piece counts toward the limit too
    #[test]
    fn a_huge_last_piece_is_refused() {
        let last = |n: usize| {
            let mut a = Dictionary::new();
            a.insert("WIRFinalMessageKey".into(), Value::Data(vec![0u8; n]));
            let mut d = Dictionary::new();
            d.insert("__argument".into(), Value::Dictionary(a));
            d
        };
        let mut partial = vec![0u8; MAX_MESSAGE - 10];
        assert!(unchunk_into(&mut partial, last(20)).is_err());
        assert!(partial.is_empty());
    }

    /// A refused wrapper ends the wait at once; its plain acknowledgement doesn't; the command's own answer is taken
    #[test]
    fn a_refused_wrapper_ends_the_wait() {
        let inner = |id: u64| {
            json!({"method": "Target.dispatchMessageFromTarget",
            "params": {"message": json!({"id": id, "result": {"v": 1}}).to_string()}})
        };
        assert!(matches!(answer_to(&inner(3), 3, Some(1_000_003)), Some(Ok(_))));
        let refused = json!({"id": 1_000_003, "error": {"message": "Missing target"}});
        assert!(
            matches!(answer_to(&refused, 3, Some(1_000_003)), Some(Err(Error::Command(m))) if m == "Missing target")
        );
        let acked = json!({"id": 1_000_003, "result": {}});
        assert!(answer_to(&acked, 3, Some(1_000_003)).is_none(), "the wrapper went through: wait for the answer");
        assert!(answer_to(&refused, 3, None).is_none(), "no wrapper: not ours");
    }

    /// A failed write ends the evaluation, leaves no session behind and marks the connection broken: nothing more is
    /// written on it
    #[tokio::test]
    async fn a_failed_write_leaves_nothing_behind() {
        let (ours, theirs) = tokio::io::duplex(64);
        drop(theirs);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let page = Page {
            app_id: "PID:1".into(),
            id: 1,
            kind: "WebPage".into(),
            title: String::new(),
            url: String::new(),
            in_use: false,
        };
        assert!(w.evaluate(&page, "1", Duration::from_secs(1)).await.is_err());
        assert!(w.is_broken());
        assert!(w.open_sessions.is_empty() && w.data.is_empty());
        let t0 = Instant::now();
        assert!(w.evaluate(&page, "1", Duration::from_secs(1)).await.is_err());
        assert!(t0.elapsed() < Duration::from_millis(100), "refused at once");
    }

    trait TapPart {
        fn tap_part(self, n: usize) -> Dictionary;
    }
    impl TapPart for Dictionary {
        fn tap_part(mut self, n: usize) -> Dictionary {
            let mut a = Dictionary::new();
            a.insert("WIRPartialMessageKey".into(), Value::Data(vec![0; n]));
            self.insert("__argument".into(), Value::Dictionary(a));
            self
        }
    }

    #[test]
    fn parses_apps_and_listing() {
        let app = dict(json!({"WIRApplicationIdentifierKey": "PID:812", "WIRApplicationNameKey": "WebContent",
            "WIRApplicationBundleIdentifierKey": "com.apple.WebKit.WebContent", "WIRIsApplicationProxyKey": true,
            "WIRHostApplicationIdentifierKey": "PID:640", "WIRIsApplicationActiveKey": 1}));
        let a = parse_app(&app).unwrap();
        assert_eq!((a.id.as_str(), a.host.as_deref(), a.active), ("PID:812", Some("PID:640"), true));

        let mut arg = dict(json!({"WIRApplicationIdentifierKey": "PID:812"}));
        let listing = dict(json!({
            "2": {"WIRPageIdentifierKey": 2, "WIRTypeKey": "WIRTypeWebPage", "WIRTitleKey": "B", "WIRURLKey": "https://b"},
            "1": {"WIRPageIdentifierKey": 1, "WIRTypeKey": "WIRTypeWebPage", "WIRTitleKey": "A", "WIRURLKey": "capacitor://localhost",
                  "WIRConnectionIdentifierKey": "OTHER"}
        }));
        arg.insert("WIRListingKey".into(), Value::Dictionary(listing));
        let pages = parse_listing("PID:812", &arg);
        assert_eq!(pages.len(), 2);
        assert_eq!((pages[0].id, pages[0].kind.as_str(), pages[0].in_use), (1, "WebPage", true));
        assert_eq!(pages[1].url, "https://b");
    }

    #[test]
    fn unwraps_target_messages() {
        let wrapped = json!({"method": "Target.dispatchMessageFromTarget",
            "params": {"targetId": "page-1", "message": "{\"id\":3,\"result\":{\"result\":{\"type\":\"number\",\"value\":2}}}"}});
        let r = response_for(&wrapped, 3).unwrap().unwrap();
        assert_eq!(eval_result(&r).unwrap(), Eval::Value(Some(json!(2))));
        assert!(response_for(&wrapped, 4).is_none());
        let direct = json!({"id": 1, "error": {"message": "no such method"}});
        assert!(matches!(response_for(&direct, 1), Some(Err(Error::Command(m))) if m == "no such method"));
    }

    #[test]
    fn evaluation_results() {
        assert_eq!(eval_result(&json!({"result": {"type": "undefined"}})).unwrap(), Eval::Value(None));
        assert_eq!(
            eval_result(&json!({"result": {"type": "object", "value": {"a": [1]}}})).unwrap(),
            Eval::Value(Some(json!({"a": [1]})))
        );
        assert_eq!(
            eval_result(&json!({"result": {"type": "object", "description": "ReferenceError: x"}, "wasThrown": true}))
                .unwrap(),
            Eval::Thrown("ReferenceError: x".into())
        );
    }

    /// A reply with the command's id but no result, or without a Runtime remote object, is a protocol failure; an
    /// `undefined` result still comes back as a value, because it carries a remote object of that type.
    #[test]
    fn incomplete_evaluation_replies_are_protocol_errors() {
        // neither result nor error: no answer at all
        assert!(matches!(response_for(&json!({"id": 1}), 1), Some(Err(Error::Protocol(_)))));
        let wrapped = json!({"method": "Target.dispatchMessageFromTarget",
            "params": {"targetId": "page-1", "message": json!({"id": 3}).to_string()}});
        assert!(matches!(response_for(&wrapped, 3), Some(Err(Error::Protocol(_)))));
        // a result that is not a Runtime remote object (an empty envelope included)
        for bad in [
            json!({"id": 1, "result": {}}),
            json!({"id": 1, "result": null}),
            json!({"id": 1, "result": {"result": {}}}),
            json!({"id": 1, "result": {"result": {"value": 1}}}),
            json!({"id": 1, "result": {"wasThrown": true}}),
        ] {
            let r = response_for(&bad, 1).unwrap().unwrap();
            assert!(matches!(eval_result(&r), Err(Error::Protocol(_))), "{bad}");
        }
        let wrapped_bad = json!({"method": "Target.dispatchMessageFromTarget",
            "params": {"targetId": "page-1", "message": json!({"id": 3, "result": {}}).to_string()}});
        let r = response_for(&wrapped_bad, 3).unwrap().unwrap();
        assert!(matches!(eval_result(&r), Err(Error::Protocol(_))));
        // a real undefined result has nothing to return, but says so
        let undefined =
            response_for(&json!({"id": 1, "result": {"result": {"type": "undefined"}}}), 1).unwrap().unwrap();
        assert_eq!(eval_result(&undefined).unwrap(), Eval::Value(None));
    }

    #[test]
    fn split_messages_are_joined() {
        let mut whole = Vec::new();
        let msg = dict(json!({"__selector": "_rpc_reportSetup:", "__argument": {}}));
        plist::to_writer_binary(&mut whole, &Value::Dictionary(msg.clone())).unwrap();
        let (a, b) = whole.split_at(whole.len() / 2);
        let wrap = |k: &str, d: &[u8]| {
            let mut arg = Dictionary::new();
            arg.insert(k.into(), Value::Data(d.to_vec()));
            let mut m = Dictionary::new();
            m.insert("__argument".into(), Value::Dictionary(arg));
            m
        };
        let mut partial = Vec::new();
        assert!(unchunk_into(&mut partial, wrap("WIRPartialMessageKey", a)).unwrap().is_none());
        assert_eq!(unchunk_into(&mut partial, wrap("WIRFinalMessageKey", b)).unwrap(), Some(msg));
        assert!(partial.is_empty());
    }

    async fn read_framed_msg(peer: &mut tokio::io::DuplexStream) -> Dictionary {
        let mut len = [0u8; 4];
        peer.read_exact(&mut len).await.unwrap();
        let n = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; n];
        peer.read_exact(&mut body).await.unwrap();
        plist::from_bytes(&body).unwrap()
    }

    /// B1-20: cancelling `evaluate` mid-flight immediately removes the sender from `open_sessions` (preventing
    /// unbounded late-data buildup) and records it in `dirty_sessions` so the next call sends `_rpc_forwardDidClose:`
    /// before reusing the connection.
    #[tokio::test]
    async fn cancelled_evaluate_records_dirty_sender_and_closes_before_reuse() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let page = Page {
            app_id: "PID:1".into(),
            id: 7,
            kind: "WebPage".into(),
            title: String::new(),
            url: String::new(),
            in_use: false,
        };

        // Start evaluate and cancel it right after `_rpc_forwardSocketSetup:` arrives at the peer.
        let cancelled_sender = {
            let eval_fut = w.evaluate(&page, "1 + 1", Duration::from_secs(5));
            tokio::pin!(eval_fut);
            let setup_msg = tokio::select! {
                _ = &mut eval_fut => panic!("evaluate should stay pending while peer does not reply"),
                msg = read_framed_msg(&mut theirs) => msg,
            };
            assert_eq!(setup_msg.get("__selector").and_then(Value::as_string), Some("_rpc_forwardSocketSetup:"));
            setup_msg
                .get("__argument")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("WIRSenderKey"))
                .and_then(Value::as_string)
                .unwrap()
                .to_owned()
        };

        // Immediately after drop: open_sessions cleared, dirty_sessions holds the cancelled sender, connection healthy.
        assert!(!w.is_broken());
        assert!(w.open_sessions.is_empty(), "cancelled sender must be removed from open_sessions immediately");
        assert_eq!(w.dirty_sessions.len(), 1);
        assert_eq!(w.dirty_sessions[0].1, cancelled_sender);

        // Late `_rpc_applicationSentData:` for the cancelled sender must be ignored rather than buffered forever.
        let mut late_arg = Dictionary::new();
        late_arg.insert("WIRDestinationKey".into(), cancelled_sender.clone().into());
        late_arg.insert("WIRMessageDataKey".into(), Value::Data(br#"{"id":1}"#.to_vec()));
        let mut late_msg = Dictionary::new();
        late_msg.insert("__selector".into(), "_rpc_applicationSentData:".into());
        late_msg.insert("__argument".into(), Value::Dictionary(late_arg));
        w.handle(late_msg);
        assert!(w.data.is_empty(), "late data for cancelled sender must not accumulate");

        // Next call (`pages`) sends `_rpc_forwardDidClose:` for the cancelled sender BEFORE `_rpc_getConnectedApplications:`.
        {
            let pages_fut = w.pages(Duration::from_secs(5));
            tokio::pin!(pages_fut);
            let first_msg = tokio::select! {
                _ = &mut pages_fut => panic!("pages should stay pending without reply"),
                msg = read_framed_msg(&mut theirs) => msg,
            };
            assert_eq!(first_msg.get("__selector").and_then(Value::as_string), Some("_rpc_forwardDidClose:"));
            let closed_sender = first_msg
                .get("__argument")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("WIRSenderKey"))
                .and_then(Value::as_string);
            assert_eq!(closed_sender, Some(cancelled_sender.as_str()));

            let second_msg = tokio::select! {
                _ = &mut pages_fut => panic!("pages should stay pending without reply"),
                msg = read_framed_msg(&mut theirs) => msg,
            };
            assert_eq!(second_msg.get("__selector").and_then(Value::as_string), Some("_rpc_getConnectedApplications:"));
        }
        assert!(w.dirty_sessions.is_empty());
    }

    /// B1-20: cancelling `send` while a frame is partially blocked on a full socket marks the connection broken.
    #[tokio::test]
    async fn cancelled_mid_write_marks_connection_broken() {
        // Tiny 8-byte duplex buffer guarantees a framed binary plist blocks inside `write_all`.
        let (ours, _theirs) = tokio::io::duplex(8);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let send_fut = w.send("_rpc_getConnectedApplications:", Dictionary::new());
        let timed = tokio::time::timeout(Duration::from_millis(20), send_fut).await;
        assert!(timed.is_err(), "write should block on full 8-byte buffer and get cancelled");
        assert!(w.is_broken(), "cancelled mid-write must mark connection broken");
    }

    async fn write_framed_msg(peer: &mut tokio::io::DuplexStream, selector: &str, arg: Dictionary) {
        let mut msg = Dictionary::new();
        msg.insert("__selector".into(), selector.into());
        msg.insert("__argument".into(), Value::Dictionary(arg));
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &Value::Dictionary(msg)).unwrap();
        let mut framed = (body.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&body);
        peer.write_all(&framed).await.unwrap();
    }

    /// B1-20: a normal `evaluate` round-trip disarms `EvalGuard`, sends `_rpc_forwardDidClose:`, and leaves
    /// `dirty_sessions`, `open_sessions`, `data` empty with `!is_broken()`.
    #[tokio::test]
    async fn normal_evaluate_clears_session_without_marking_dirty_or_broken() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let page = Page {
            app_id: "PID:1".into(),
            id: 7,
            kind: "WebPage".into(),
            title: String::new(),
            url: String::new(),
            in_use: false,
        };

        let peer = tokio::spawn(async move {
            let setup = read_framed_msg(&mut theirs).await;
            assert_eq!(setup.get("__selector").and_then(Value::as_string), Some("_rpc_forwardSocketSetup:"));
            let sender = setup
                .get("__argument")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("WIRSenderKey"))
                .and_then(Value::as_string)
                .unwrap()
                .to_owned();

            // Announce page target so the 1500 ms target-probe loop completes immediately.
            let target_created = json!({
                "method": "Target.targetCreated",
                "params": { "targetInfo": { "targetId": "page-1", "type": "page" } }
            });
            let mut arg = Dictionary::new();
            arg.insert("WIRDestinationKey".into(), sender.clone().into());
            arg.insert("WIRMessageDataKey".into(), Value::Data(target_created.to_string().into_bytes()));
            write_framed_msg(&mut theirs, "_rpc_applicationSentData:", arg).await;

            let cmd = read_framed_msg(&mut theirs).await;
            assert_eq!(cmd.get("__selector").and_then(Value::as_string), Some("_rpc_forwardSocketData:"));

            let reply = json!({
                "method": "Target.dispatchMessageFromTarget",
                "params": {
                    "targetId": "page-1",
                    "message": json!({"id": 1, "result": {"result": {"type": "number", "value": 42}}}).to_string()
                }
            });
            let mut arg = Dictionary::new();
            arg.insert("WIRDestinationKey".into(), sender.clone().into());
            arg.insert("WIRMessageDataKey".into(), Value::Data(reply.to_string().into_bytes()));
            write_framed_msg(&mut theirs, "_rpc_applicationSentData:", arg).await;

            let close = read_framed_msg(&mut theirs).await;
            assert_eq!(close.get("__selector").and_then(Value::as_string), Some("_rpc_forwardDidClose:"));
        });

        let eval = w.evaluate(&page, "40 + 2", Duration::from_secs(5)).await.unwrap();
        peer.await.unwrap();
        assert_eq!(eval, Eval::Value(Some(json!(42))));
        assert!(w.dirty_sessions.is_empty(), "normal evaluate must disarm EvalGuard");
        assert!(w.open_sessions.is_empty());
        assert!(w.data.is_empty());
        assert!(!w.is_broken());
    }

    #[tokio::test]
    async fn open_stream_wraps_started_idevice_and_sends_report_identifier() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let idevice = Idevice::new(Box::new(ours), "test");
        let (opened, msg) = tokio::join!(
            WebInspector::open_stream(idevice),
            tokio::time::timeout(Duration::from_secs(2), read_framed_msg(&mut theirs)),
        );
        let w = opened.expect("open_stream must succeed on a live Idevice stream");
        let msg = msg.expect("open_stream must send _rpc_reportIdentifier: promptly");
        assert!(!w.is_broken());
        assert_eq!(msg.get("__selector").and_then(Value::as_string), Some("_rpc_reportIdentifier:"));
        let conn_id = msg
            .get("__argument")
            .and_then(Value::as_dictionary)
            .and_then(|d| d.get("WIRConnectionIdentifierKey"))
            .and_then(Value::as_string);
        assert_eq!(conn_id, Some(w.connection.as_str()));
    }

    fn eval_page() -> Page {
        Page {
            app_id: "PID:1".into(),
            id: 7,
            kind: "WebPage".into(),
            title: String::new(),
            url: String::new(),
            in_use: false,
        }
    }

    /// Once the deadline has passed nothing may reach the page: a script whose answer can no longer be read must not
    /// run (and change the page) behind the caller's back.
    #[tokio::test]
    async fn an_expired_deadline_sends_no_command() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let page = eval_page();
        let peer = tokio::spawn(async move {
            let setup = read_framed_msg(&mut theirs).await;
            assert_eq!(setup.get("__selector").and_then(Value::as_string), Some("_rpc_forwardSocketSetup:"));
            let next = tokio::time::timeout(Duration::from_secs(2), read_framed_msg(&mut theirs)).await.unwrap();
            assert_eq!(next.get("__selector").and_then(Value::as_string), Some("_rpc_forwardDidClose:"));
            let mut len = [0u8; 4];
            assert!(
                tokio::time::timeout(Duration::from_millis(50), theirs.read_exact(&mut len)).await.is_err(),
                "no command may follow the closed session"
            );
        });
        let err = w.evaluate(&page, "document.body.remove()", Duration::ZERO).await.unwrap_err();
        assert!(matches!(err, Error::Timeout(_)), "{err:?}");
        peer.await.unwrap();
    }

    /// Older WebKit takes commands directly and never announces a page target: the target probe must keep time back
    /// for the command, or the command would be sent only once the deadline had already passed.
    #[tokio::test]
    async fn a_direct_only_page_keeps_time_for_its_command() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let page = eval_page();
        let peer = tokio::spawn(async move {
            let _setup = read_framed_msg(&mut theirs).await;
            let cmd = read_framed_msg(&mut theirs).await;
            assert_eq!(cmd.get("__selector").and_then(Value::as_string), Some("_rpc_forwardSocketData:"));
            let sender = cmd
                .get("__argument")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("WIRSenderKey"))
                .and_then(Value::as_string)
                .unwrap()
                .to_owned();
            let reply = json!({"id": 1, "result": {"result": {"type": "string", "value": "ok"}}});
            let mut arg = Dictionary::new();
            arg.insert("WIRDestinationKey".into(), sender.into());
            arg.insert("WIRMessageDataKey".into(), Value::Data(reply.to_string().into_bytes()));
            write_framed_msg(&mut theirs, "_rpc_applicationSentData:", arg).await;
            let close = read_framed_msg(&mut theirs).await;
            assert_eq!(close.get("__selector").and_then(Value::as_string), Some("_rpc_forwardDidClose:"));
        });
        // the probe is capped at 150 ms of the 400 ms, leaving the direct command its round trip
        let eval = w.evaluate(&page, "1 + 1", Duration::from_millis(400)).await.unwrap();
        assert_eq!(eval, Eval::Value(Some(json!("ok"))));
        peer.await.unwrap();
    }

    /// A phone may report `WIRIsApplicationActiveKey` as a plist boolean: such an application counts as awake, so
    /// its listing (and that of its WebContent proxy) is read instead of being thrown away unread.
    #[tokio::test]
    async fn a_boolean_active_app_keeps_its_available_listing() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut w = WebInspector::with_socket(Box::new(ours));
        let peer = tokio::spawn(async move {
            let ask = read_framed_msg(&mut theirs).await;
            assert_eq!(ask.get("__selector").and_then(Value::as_string), Some("_rpc_getConnectedApplications:"));
            let apps = dict(json!({
                "PID:640": {
                    "WIRApplicationIdentifierKey": "PID:640",
                    "WIRApplicationNameKey": "Safari",
                    "WIRApplicationBundleIdentifierKey": "com.apple.mobilesafari",
                    "WIRIsApplicationActiveKey": true
                },
                "PID:812": {
                    "WIRApplicationIdentifierKey": "PID:812",
                    "WIRApplicationNameKey": "WebContent",
                    "WIRApplicationBundleIdentifierKey": "com.apple.WebKit.WebContent",
                    "WIRIsApplicationProxyKey": true,
                    "WIRHostApplicationIdentifierKey": "PID:640"
                }
            }));
            let mut arg = Dictionary::new();
            arg.insert("WIRApplicationDictionaryKey".into(), Value::Dictionary(apps));
            write_framed_msg(&mut theirs, "_rpc_reportConnectedApplicationList:", arg).await;

            // the awake app and the proxy working for it are asked for their listing and answer at once
            for id in ["PID:640", "PID:812"] {
                let ask = read_framed_msg(&mut theirs).await;
                assert_eq!(ask.get("__selector").and_then(Value::as_string), Some("_rpc_forwardGetListing:"));
                let pages = dict(json!({
                    "7": {"WIRPageIdentifierKey": 7, "WIRTypeKey": "WIRTypeWebPage", "WIRURLKey": "https://example.com"}
                }));
                let mut arg = Dictionary::new();
                arg.insert("WIRApplicationIdentifierKey".into(), id.into());
                arg.insert("WIRListingKey".into(), Value::Dictionary(pages));
                write_framed_msg(&mut theirs, "_rpc_applicationSentListing:", arg).await;
            }
        });

        let (apps, pages) = w.pages(Duration::from_secs(2)).await.unwrap();
        peer.await.unwrap();
        assert!(apps.iter().any(|a| a.id == "PID:640" && a.active), "{apps:?}");
        assert_eq!(pages.iter().map(|p| p.app_id.as_str()).collect::<Vec<_>>(), ["PID:640", "PID:812"]);
    }
}
