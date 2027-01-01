//! A remoteAXService session: the handshake Xcode 27's Device Hub does, the trees the phone pushes after every
//! change, and requests (one at a time).
//!
//! The handshake matters: the phone asks the host `hostAPIVersion` and wants every message acknowledged. A host
//! that doesn't answer still gets a first tree but no more pushes once WebDriverAgent isn't running (our rounds 1
//! and 2, `docs/dev/ios27-native.md`). Answering as Xcode does (7), acknowledging, and waiting for
//! `deviceAPIVersion` before `clientNeedsAccessibility:` keeps it answering without WDA (round 3).

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(feature = "debug-cmds")]
use std::sync::Weak;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plist::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};

use crate::archive::{self, Obj, ObjectRef, Param};
use crate::dtx::{self, Frame};
#[cfg(feature = "debug-cmds")]
use crate::tree::Pushed;
use crate::tree::{self, Element, attr};
use crate::{AxError, Result};

/// What Xcode 27's AXAuditRemoteDevice answers when the phone asks `hostAPIVersion`
const HOST_API_VERSION: u64 = 7;
/// The cached-tree client type Xcode uses
const CLIENT_TYPE: i64 = 2;
/// Default per-request reply timeout: idle reads take 5–60 ms over USB, while a busy foreground app (such as a
/// Debug build during cold launch) can stall main-thread AX IPC for 2–4 s. Overridable per session via
/// [`Session::with_request_timeout`] (`IPHONE_CONTROL_AX_TIMEOUT_MS`).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

/// A single keyboard key's labels read by [`Session::keyboard_keys_within`]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyboardKey {
    pub label: String,
    pub user_input_labels: Vec<String>,
}

/// The on-screen keyboard's `space` and return/submit keys, read from the tail of the frontmost app's children
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyboardKeys {
    pub space: Option<KeyboardKey>,
    pub submit: Option<KeyboardKey>,
}

/// How many trailing children of the app (or a keyboard container) [`Session::keyboard_keys_within`] inspects
const KEYBOARD_TAIL: usize = 16;

fn is_return_key_id(id: &str) -> bool {
    matches!(
        id,
        "Search"
            | "Return"
            | "Go"
            | "Send"
            | "Done"
            | "Next"
            | "Join"
            | "Route"
            | "Continue"
            | "Google"
            | "Yahoo"
            | "EmergencyCall"
    )
}

fn extract_keyboard_keys(els: &[Element]) -> KeyboardKeys {
    let Some(space_idx) = els.iter().position(|e| crate::node::kind(e) == "Key" && e.identifier == "space") else {
        return KeyboardKeys::default();
    };
    let space = KeyboardKey {
        label: els[space_idx].label.clone(),
        user_input_labels: els[space_idx].user_input_labels.clone(),
    };
    let after = &els[space_idx + 1..];
    let submit_el =
        after.iter().find(|e| crate::node::kind(e) == "Key" && is_return_key_id(&e.identifier)).or_else(|| {
            after
                .iter()
                .rev()
                .find(|e| crate::node::kind(e) == "Key" && (!e.identifier.is_empty() || e.label.chars().count() > 1))
        });
    let submit =
        submit_el.map(|e| KeyboardKey { label: e.label.clone(), user_input_labels: e.user_input_labels.clone() });
    KeyboardKeys { space: Some(space), submit }
}

/// Request types: the cases of `-[AXPTranslator processTranslatorRequest:]`
pub mod request {
    /// An application's element by process (parameter `pid`)
    pub const APP_OBJECT: i64 = 1;
    /// Reverse-engineered `remoteAXService` protocol index: single-attribute request (kept intentionally as protocol documentation)
    pub const ATTRIBUTE: i64 = 2;
    pub const FRONTMOST_APP: i64 = 4;
    /// Several attributes (parameter `attributes`)
    pub const ATTRIBUTES: i64 = 5;
    /// The element at a point of the screen (parameters `point` and `displayId`)
    pub const HIT_TEST: i64 = 6;
    /// Perform an accessibility action (`AXPTranslatorRequest.actionType`, e.g. [`super::action::PRESS`]).
    pub const ACTION: i64 = 7;
    pub const TREE_DUMP: i64 = 11;
}

/// Action types for [`request::ACTION`] (`AXPTranslatorRequest.actionType`).
pub mod action {
    /// Press / activate the target accessibility element (`kAXPressAction` in `AXPTranslator`).
    pub const PRESS: i64 = 5;
}

/// An `AXPTranslatorResponse`
#[derive(Debug, Clone)]
pub struct Response {
    pub request_type: i64,
    pub notification: i64,
    pub error: i64,
    pub object: Option<ObjectRef>,
    pub result: Obj,
}

impl Response {
    fn from_obj(o: Obj) -> Option<Self> {
        let Obj::Object { class, fields } = o else {
            return None;
        };
        if class != "AXPTranslatorResponse" {
            return None;
        }
        let mut request_type: Option<i64> = None;
        let mut notification: Option<i64> = None;
        let mut error: Option<i64> = None;
        let mut object: Option<Option<ObjectRef>> = None;
        let mut result: Option<Obj> = None;
        for (k, v) in fields {
            match k.as_str() {
                "associatedRequestType" if request_type.is_none() => {
                    request_type = Some(v.as_int().unwrap_or(0) as i64);
                }
                "notification" if notification.is_none() => {
                    notification = Some(v.as_int().unwrap_or(0) as i64);
                }
                "error" if error.is_none() => {
                    error = Some(v.as_int().unwrap_or(0) as i64);
                }
                "associatedTranslationObject" if object.is_none() => {
                    object = Some(tree::object_ref(&v));
                }
                "resultData" if result.is_none() => {
                    result = Some(v);
                }
                _ => {}
            }
        }
        Some(Self {
            request_type: request_type.unwrap_or(0),
            notification: notification.unwrap_or(0),
            error: error.unwrap_or(0),
            object: object.flatten(),
            result: result.unwrap_or(Obj::Null),
        })
    }
}

/// Why [`Session::walk_report`] stopped before visiting the whole tree
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkCutoff {
    /// Reached the element count limit
    ElementLimit,
    /// Reached the time budget
    Timeout,
    /// Reached the max nesting depth
    DepthLimit,
    /// One or more live elements could not be read
    Unreadable,
}

/// Which phase of a `remoteAXService` operation hit its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutPhase {
    /// Waiting to acquire the session's exclusive request lock (`Session::requests`).
    Lock,
    /// Caller's time budget had already elapsed before the request was sent.
    Budget,
    /// Writing the request frame(s) onto the stream did not complete in time.
    Write,
    /// Waiting for the matching reply frame(s) from the phone timed out.
    Reply,
}

impl std::fmt::Display for TimeoutPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Lock => "lock",
            Self::Budget => "budget",
            Self::Write => "write",
            Self::Reply => "reply",
        })
    }
}

/// Which `remoteAXService` operation timed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutOp {
    /// Initial DTX handshake (`deviceAPIVersion`).
    DeviceApiVersion,
    /// `FRONTMOST_APP` (request type 4).
    FrontmostApp,
    /// `APP_OBJECT` (request type 1).
    AppObject,
    /// `ATTRIBUTES` (request type 5, single or pipelined batch).
    Attributes,
    /// `ATTRIBUTE` (request type 2).
    Attribute,
    /// `ACTION` (request type 7, e.g. `action::PRESS = 5`).
    Action,
    /// `TREE_DUMP` (request type 11).
    TreeDump,
    /// Any other numeric `AXPTranslatorRequest` type.
    Request(i64),
}

impl TimeoutOp {
    pub fn from_request_type(request_type: i64) -> Self {
        match request_type {
            request::APP_OBJECT => Self::AppObject,
            request::ATTRIBUTE => Self::Attribute,
            request::FRONTMOST_APP => Self::FrontmostApp,
            request::ATTRIBUTES => Self::Attributes,
            request::ACTION => Self::Action,
            request::TREE_DUMP => Self::TreeDump,
            other => Self::Request(other),
        }
    }
}

impl std::fmt::Display for TimeoutOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceApiVersion => f.write_str("deviceAPIVersion"),
            Self::FrontmostApp => f.write_str("frontmost_app"),
            Self::AppObject => f.write_str("app_object"),
            Self::Attributes => f.write_str("attributes"),
            Self::Attribute => f.write_str("attribute"),
            Self::Action => f.write_str("action"),
            Self::TreeDump => f.write_str("tree_dump"),
            Self::Request(n) => write!(f, "request({n})"),
        }
    }
}

/// Structured diagnostics for an [`AxError::Timeout`] or stalled-write I/O timeout (never carries screen text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutDetail {
    /// Which request or handshake step timed out.
    pub op: TimeoutOp,
    /// Which phase inside the call hit the timeout.
    pub phase: TimeoutPhase,
    /// How long this call or phase waited before timing out.
    pub waited: Duration,
    /// Time budget allowed for this call or phase.
    pub budget: Duration,
    /// Number of non-matching/late reply frames passed over before timing out.
    pub skipped_replies: usize,
    /// Age of this AX session when the timeout occurred.
    pub session_age: Duration,
    /// Time since the last DTX frame of any kind was received on this session (`None` if no frame was ever received).
    pub since_last_frame: Option<Duration>,
}

impl std::fmt::Display for TimeoutDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} [phase={}, waited={}ms/{}ms",
            self.op,
            self.phase,
            self.waited.as_millis(),
            self.budget.as_millis()
        )?;
        if self.skipped_replies > 0 {
            write!(f, ", skipped={}", self.skipped_replies)?;
        }
        write!(f, ", session={}ms", self.session_age.as_millis())?;
        match self.since_last_frame {
            Some(d) => write!(f, ", last_frame={}ms", d.as_millis())?,
            None => f.write_str(", last_frame=none")?,
        }
        f.write_str("]")
    }
}

/// A pushed tree and when it came
#[cfg(feature = "debug-cmds")]
#[derive(Debug, Clone)]
pub struct PushedAt {
    pub tree: Pushed,
    pub at: Instant,
}

/// Where answers go while requests are out (one caller at a time, [`Session::requests`])
type Waiter = Arc<Mutex<Option<mpsc::UnboundedSender<Response>>>>;
/// Attribute requests sent at once in a walk: answers carry the element they are for, so they need no waiting one by
/// one (a walk of 57 elements took 2.5 s one at a time over USB). Kept at 12 rather than 64 to keep the pipeline full
/// without saturating `axauditd`'s serial main queue on the device.
const BATCH: usize = 12;

/// Single-attribute fallback list used only when `CHILDREN` (8) returns empty on a root or remote/web container.
const NAV_ORDER_FALLBACK: [i64; 1] = [attr::NAVIGATION_ORDER as i64];

/// Re-read attributes for a parent that discovered its children via [`NAV_ORDER_FALLBACK`].
const RECHECK_CHILDREN_AND_NAV: [i64; 2] = [attr::CHILDREN as i64, attr::NAVIGATION_ORDER as i64];

/// Whether a node whose batched `CHILDREN` (8) came back empty should fall back to an on-demand `NAVIGATION_ORDER` (9)
/// query. Restricting fallback to the root application element, cross-process `REMOTE_HOST` views, and `WebView` /
/// `Keyboard` containers (and skipping single-element `limit == 1` queries) preserves traversal of containers that
/// only expose VoiceOver navigation order without paying an unbatched IPC round-trip on every leaf element.
fn should_fallback_nav_order(depth: usize, e: &Element, limit: usize, walk_attrs: &[i64]) -> bool {
    limit > 1
        && walk_attrs.contains(&(attr::CHILDREN as i64))
        && !walk_attrs.contains(&(attr::NAVIGATION_ORDER as i64))
        && (depth == 0
            || e.traits & tree::trait_bit::REMOTE_HOST != 0
            || matches!(crate::node::kind(e), "WebView" | "Keyboard"))
}

#[cfg(test)]
#[derive(Default)]
struct ReadLoopStats {
    idle_skips: AtomicUsize,
    probe_skips: AtomicUsize,
    probe_fallbacks: AtomicUsize,
    full_decodes: AtomicUsize,
    tree_dumps_built: AtomicUsize,
}

pub struct Session<S> {
    writer: Arc<tokio::sync::Mutex<WriteHalf<S>>>,
    waiter: Waiter,
    /// Weak handle to `read_loop`'s watch sender so `receiver_count()` stays `0` unless a caller is actively in
    /// [`Session::wait_push`], and dropping `read_loop`'s sole `Arc` wakes any waiting subscriber on close.
    #[cfg(feature = "debug-cmds")]
    pushes: Weak<watch::Sender<Option<Arc<PushedAt>>>>,
    closed: watch::Receiver<bool>,
    /// Monotonic timestamp when [`Session::connect`] started (used for [`TimeoutDetail::session_age`]).
    opened_at: Instant,
    /// `0` if no DTX frame has ever been received; otherwise `1 + nanos_since_opened` of the latest received frame.
    last_frame_nanos: Arc<AtomicU64>,
    /// A request stopped halfway (cancelled, or its write failed): what is on the stream is no longer known (half a
    /// message written, an answer still to come for nobody), so the session counts as closed and is opened again
    abandoned: AtomicBool,
    /// Request types that previously timed out after being written onto the wire: a subsequent request of the same type
    /// cannot safely distinguish a late reply (especially an error or unkeyed reply), so reusing the session for that
    /// type abandons it and forces a clean reconnect.
    stale_request_types: Mutex<HashSet<i64>>,
    requests: tokio::sync::Mutex<()>,
    request_timeout: Duration,
    next_id: AtomicU32,
    reader: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    test_stats: Arc<ReadLoopStats>,
}

impl<S> Drop for Session<S> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// One request on the stream: unless [`InFlight::done`] is called, dropping it (the request was cancelled, or failed
/// writing) abandons the session ([`Session::is_closed`]) and stops its reader, which would otherwise go on answering
/// the phone on a stream that may hold half a message; the answer channel is let go either way
struct InFlight<'a> {
    abandoned: &'a AtomicBool,
    waiter: &'a Waiter,
    reader: &'a tokio::task::JoinHandle<()>,
    done: bool,
}

impl InFlight<'_> {
    fn done(mut self) {
        self.done = true;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.abandoned.store(true, Ordering::SeqCst);
            self.reader.abort();
        }
        self.waiter.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

/// Writing one request, at most this long: a stream that takes no more means the phone or the link stopped
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// A write that didn't finish in time: the link, not the service (an unanswered service is [`AxError::Timeout`],
/// which the daemon restarts it for).
fn write_stalled(detail: TimeoutDetail) -> AxError {
    AxError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("writing {detail}")))
}

fn record_frame(opened_at: Instant, last_frame_nanos: &AtomicU64) {
    let nanos = opened_at.elapsed().as_nanos().min((u64::MAX - 1) as u128) as u64;
    last_frame_nanos.store(nanos + 1, Ordering::Release);
}

fn since_last_frame_at(opened_at: Instant, last_frame_nanos: &AtomicU64, now: Instant) -> Option<Duration> {
    let raw = last_frame_nanos.load(Ordering::Acquire);
    if raw == 0 {
        return None;
    }
    let last = opened_at + Duration::from_nanos(raw - 1);
    Some(now.saturating_duration_since(last))
}

fn build_timeout_detail(
    opened_at: Instant,
    last_frame_nanos: &AtomicU64,
    op: TimeoutOp,
    phase: TimeoutPhase,
    started: Instant,
    budget: Duration,
    skipped_replies: usize,
) -> TimeoutDetail {
    let now = Instant::now();
    TimeoutDetail {
        op,
        phase,
        waited: now.saturating_duration_since(started),
        budget,
        skipped_replies,
        session_age: now.saturating_duration_since(opened_at),
        since_last_frame: since_last_frame_at(opened_at, last_frame_nanos, now),
    }
}

async fn send<W: AsyncWrite + Unpin>(w: &mut W, bytes: &[u8]) -> Result<()> {
    w.write_all(bytes).await?;
    w.flush().await?;
    Ok(())
}

/// Appends one `ATTRIBUTES` (`request::ATTRIBUTES`) DTX frame directly into `out`, using the cached combined outer
/// `bplist00` template when available and falling back to dynamic encoding on sentinel collision.
fn push_attr_request(out: &mut Vec<u8>, id: u32, object: ObjectRef, attrs: &[i64]) {
    if archive::emit_attr_request_data(request::ATTRIBUTES, 0, object, attrs, CLIENT_TYPE, |len, write| {
        dtx::push_host_data_invocation_with(out, id, len, write);
    }) {
        return;
    }
    let params = [("attributes", Param::Ints(attrs.to_vec()))];
    let req = archive::encode_request(request::ATTRIBUTES, 0, Some(object), &params, CLIENT_TYPE);
    dtx::push_host_data_invocation(out, id, &archive::encode_data(&req));
}

/// The reply a message that wants one gets: `hostAPIVersion` is answered, anything else acknowledged
fn answer(frame: &Frame, selector: Option<&str>) -> Option<Vec<u8>> {
    if !frame.expects_reply {
        return None;
    }
    let value = (selector == Some("hostAPIVersion")).then(|| Value::Integer(HOST_API_VERSION.into()));
    Some(dtx::reply(frame, value))
}

struct PendingEntry<T> {
    object: ObjectRef,
    meta: T,
}

/// O(1) pending-request map keyed by `(pid, id)` with FIFO fallback when a response omits its object
struct PendingMap<T> {
    by_id: HashMap<(i64, u64), PendingEntry<T>>,
    order: VecDeque<(i64, u64)>,
}

impl<T> PendingMap<T> {
    fn new() -> Self {
        Self { by_id: HashMap::new(), order: VecDeque::new() }
    }

    fn len(&self) -> usize {
        self.by_id.len()
    }

    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    fn contains(&self, object: ObjectRef) -> bool {
        self.by_id.contains_key(&(object.pid, object.id))
    }

    fn insert(&mut self, object: ObjectRef, meta: T) {
        let key = (object.pid, object.id);
        if self.by_id.insert(key, PendingEntry { object, meta }).is_none() {
            self.order.push_back(key);
        }
    }

    fn take(&mut self, object: Option<ObjectRef>) -> Option<PendingEntry<T>> {
        if let Some(a) = object {
            return self.by_id.remove(&(a.pid, a.id));
        }
        // Without an object on the response, match the oldest still waiting (answers come in order)
        while let Some(key) = self.order.pop_front() {
            if let Some(entry) = self.by_id.remove(&key) {
                return Some(entry);
            }
        }
        None
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Session<S> {
    /// Handshake on a fresh connection to the service, within `wait`
    pub async fn connect(stream: S, wait: Duration) -> Result<Self> {
        let opened_at = Instant::now();
        let deadline = tokio::time::Instant::now() + wait;
        let last_frame_nanos = Arc::new(AtomicU64::new(0));
        let make_hs_detail = |phase: TimeoutPhase| {
            build_timeout_detail(opened_at, &last_frame_nanos, TimeoutOp::DeviceApiVersion, phase, opened_at, wait, 0)
        };
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::with_capacity(64 * 1024, reader);
        let capabilities = archive::encode_int_dict(&[
            ("com.apple.private.DTXBlockCompression", 0),
            ("com.apple.private.DTXConnection", 1),
        ]);
        let cap_msg = dtx::invocation(1, "_notifyOfPublishedCapabilities:", vec![capabilities], false);
        tokio::time::timeout_at(deadline, send(&mut writer, &cap_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
        let ver_msg = dtx::invocation(2, "deviceAPIVersion", Vec::new(), true);
        tokio::time::timeout_at(deadline, send(&mut writer, &ver_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
        loop {
            let f = tokio::time::timeout_at(deadline, dtx::read_frame(&mut reader))
                .await
                .map_err(|_| AxError::Timeout(make_hs_detail(TimeoutPhase::Reply)))??;
            record_frame(opened_at, &last_frame_nanos);
            let sel = f.expects_reply.then(|| f.selector()).flatten();
            if let Some(b) = answer(&f, sel.as_deref()) {
                tokio::time::timeout_at(deadline, send(&mut writer, &b))
                    .await
                    .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
            }
            if f.identifier == 2 && f.conversation % 2 == 1 {
                break;
            }
        }
        // The translator answers only a client that needs accessibility; it then pushes the screen's tree after
        // every change
        let yes = archive::encode_scalar(Value::Boolean(true));
        let need_msg = dtx::invocation(3, "clientNeedsAccessibility:", vec![yes], false);
        tokio::time::timeout_at(deadline, send(&mut writer, &need_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;

        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let waiter: Waiter = Arc::default();
        #[cfg(feature = "debug-cmds")]
        let push_tx = Arc::new(watch::Sender::new(None));
        #[cfg(feature = "debug-cmds")]
        let pushes = Arc::downgrade(&push_tx);
        let (closed_tx, closed) = watch::channel(false);
        #[cfg(test)]
        let test_stats = Arc::new(ReadLoopStats::default());
        let reader = tokio::spawn(read_loop(
            reader,
            writer.clone(),
            waiter.clone(),
            #[cfg(feature = "debug-cmds")]
            push_tx,
            closed_tx,
            opened_at,
            last_frame_nanos.clone(),
            #[cfg(test)]
            test_stats.clone(),
        ));
        Ok(Self {
            writer,
            waiter,
            #[cfg(feature = "debug-cmds")]
            pushes,
            closed,
            opened_at,
            last_frame_nanos,
            abandoned: AtomicBool::new(false),
            stale_request_types: Mutex::default(),
            requests: tokio::sync::Mutex::new(()),
            request_timeout: REQUEST_TIMEOUT,
            next_id: AtomicU32::new(4),
            reader,
            #[cfg(test)]
            test_stats,
        })
    }
}

#[cfg_attr(any(test, feature = "debug-cmds"), allow(clippy::too_many_arguments))]
async fn read_loop<S: AsyncRead + AsyncWrite + Unpin + Send>(
    mut reader: BufReader<ReadHalf<S>>,
    writer: Arc<tokio::sync::Mutex<WriteHalf<S>>>,
    waiter: Waiter,
    #[cfg(feature = "debug-cmds")] pushes: Arc<watch::Sender<Option<Arc<PushedAt>>>>,
    closed: watch::Sender<bool>,
    opened_at: Instant,
    last_frame_nanos: Arc<AtomicU64>,
    #[cfg(test)] stats: Arc<ReadLoopStats>,
) {
    loop {
        let f = match dtx::read_frame(&mut reader).await {
            Ok(f) => f,
            Err(e) => {
                tracing::debug!("remoteAXService closed: {e}");
                break;
            }
        };
        record_frame(opened_at, &last_frame_nanos);
        let sel = f.selector();
        // a reply that can't be written in time: the link stopped, the session is done.
        // Always acknowledge before skipping unconsumed frames: the phone requires a DTX ACK for every message with
        // `expects_reply` even when its payload is discarded.
        if let Some(b) = answer(&f, sel.as_deref())
            && !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, async { send(&mut *writer.lock().await, &b).await }).await,
                Ok(Ok(()))
            )
        {
            break;
        }
        if sel.as_deref() != Some("processDataFromRemoteDevice:") {
            continue;
        }
        #[cfg(feature = "debug-cmds")]
        let want_push = pushes.receiver_count() > 0;
        #[cfg(not(feature = "debug-cmds"))]
        let want_push = false;
        let has_waiter = waiter.lock().unwrap_or_else(|p| p.into_inner()).is_some();
        if !want_push && !has_waiter {
            #[cfg(test)]
            stats.idle_skips.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let Some(arg0) = f.aux.first() else { continue };
        let borrowed_inner = archive::probe_root_data(arg0);
        if !want_push {
            // A waiter is active: only fast-drop frames whose top-level bplist fields prove they are unsolicited pushes
            // (`associatedRequestType == TREE_DUMP` or `notification != 0`). Any probe failure falls back to full decode.
            match borrowed_inner.and_then(archive::probe_response_header) {
                Some((request_type, notification)) if request_type == request::TREE_DUMP || notification != 0 => {
                    #[cfg(test)]
                    stats.probe_skips.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        "remoteAXService: skipped unsolicited push (request type {}, notification {})",
                        request_type,
                        notification
                    );
                    continue;
                }
                Some(_) => {}
                None => {
                    #[cfg(test)]
                    stats.probe_fallbacks.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        // an NSData holding the archived response
        let owned_inner;
        let inner: &[u8] = match borrowed_inner {
            Some(slice) => slice,
            None => match f.first_arg() {
                Some(Obj::Data(b)) => {
                    owned_inner = b;
                    &owned_inner
                }
                _ => continue,
            },
        };
        #[cfg(test)]
        stats.full_decodes.fetch_add(1, Ordering::Relaxed);
        let Some(r) = archive::decode(inner).ok().and_then(Response::from_obj) else { continue };
        tracing::debug!(
            "remoteAXService: response to request type {}, notification {}, error {}, result {}",
            r.request_type,
            r.notification,
            r.error,
            describe(&r.result)
        );
        if let Some(dump) = r.result.field("treeDump").and_then(Obj::as_array) {
            #[cfg(feature = "debug-cmds")]
            if pushes.receiver_count() > 0 {
                let kind = r.result.field("treeDumpType").and_then(Obj::as_str).unwrap_or("");
                #[cfg(test)]
                stats.tree_dumps_built.fetch_add(1, Ordering::Relaxed);
                if let Some(tree) = tree::from_dump(dump, kind) {
                    pushes.send_replace(Some(Arc::new(PushedAt { tree, at: Instant::now() })));
                }
            }
            #[cfg(not(feature = "debug-cmds"))]
            let _ = dump;
            continue;
        }
        if r.notification != 0 || r.request_type == request::TREE_DUMP {
            continue;
        }
        if let Some(w) = waiter.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = w.send(r);
        }
    }
    waiter.lock().unwrap_or_else(|p| p.into_inner()).take();
    closed.send_replace(true);
}

/// A result's shape for the debug log: its class and field names (no screen text)
fn describe(o: &Obj) -> String {
    match o {
        Obj::Object { class, fields } => {
            format!("{class}{{{}}}", fields.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(","))
        }
        Obj::Array(a) => format!("[{} items]", a.len()),
        Obj::Dict(d) => format!("{{{} entries}}", d.len()),
        Obj::Null => "null".into(),
        _ => "scalar".into(),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Session<S> {
    /// Registers for the next answers, once the stream is known to be open (checked after registering: a stream
    /// that closed in between would otherwise leave the request waiting out its timeout)
    fn start(&self) -> Result<(mpsc::UnboundedReceiver<Response>, InFlight<'_>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.waiter.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        let flight = InFlight { abandoned: &self.abandoned, waiter: &self.waiter, reader: &self.reader, done: false };
        if self.is_closed() {
            flight.done();
            return Err(AxError::Closed);
        }
        Ok((rx, flight))
    }

    /// Sets the per-request reply timeout for this session (defaults to [`REQUEST_TIMEOUT`]).
    /// A zero duration is ignored so requests always get a non-zero wait.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.request_timeout = timeout;
        }
        self
    }

    /// Configured per-request reply timeout for this session.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.abandoned.load(Ordering::SeqCst)
    }

    fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
        self.reader.abort();
    }

    fn timeout_detail(
        &self,
        op: TimeoutOp,
        phase: TimeoutPhase,
        started: Instant,
        budget: Duration,
        skipped_replies: usize,
    ) -> TimeoutDetail {
        build_timeout_detail(self.opened_at, &self.last_frame_nanos, op, phase, started, budget, skipped_replies)
    }

    /// Waits up to `timeout` for a tree pushed after `since`, preferring a complete one: an initial tree is
    /// returned only when no complete one follows within `timeout`
    #[cfg(feature = "debug-cmds")]
    pub async fn wait_push(&self, since: Instant, timeout: Duration) -> Option<Arc<PushedAt>> {
        if self.is_closed() {
            return None;
        }
        let mut rx = {
            let tx = self.pushes.upgrade()?;
            tx.subscribe()
        };
        let mut closed = self.closed.clone();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let cur = rx.borrow_and_update().clone();
            if let Some(p) = &cur
                && p.at > since
                && !p.tree.initial
            {
                return cur;
            }
            if self.is_closed() {
                return cur.filter(|p| p.at > since);
            }
            let changed = tokio::select! {
                r = tokio::time::timeout_at(deadline, rx.changed()) => r,
                _ = closed.wait_for(|c| *c) => return cur.filter(|p| p.at > since),
            };
            match changed {
                Ok(Ok(())) => continue,
                _ => return cur.filter(|p| p.at > since),
            }
        }
    }

    /// One request, answered within this session's [`Self::request_timeout`]. An answer to another request (one that
    /// came too late for it) is passed over
    pub async fn request(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
    ) -> Result<Response> {
        self.request_within(request_type, object, params, self.request_timeout).await
    }

    /// Like [`Self::request`], bounding lock acquisition, socket send, and reply wait to a single `budget`.
    pub async fn request_within(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
        budget: Duration,
    ) -> Result<Response> {
        self.request_matching_within(request_type, object, params, budget, |_| true).await
    }

    async fn request_matching_within<F>(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
        budget: Duration,
        accept: F,
    ) -> Result<Response>
    where
        F: FnMut(&Response) -> bool,
    {
        self.request_with_action_matching_within(request_type, 0, object, params, budget, accept).await
    }

    async fn request_with_action_matching_within<F>(
        &self,
        request_type: i64,
        action_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
        budget: Duration,
        mut accept: F,
    ) -> Result<Response>
    where
        F: FnMut(&Response) -> bool,
    {
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        let started = Instant::now();
        let started_tokio = tokio::time::Instant::now();
        let deadline = started_tokio + budget;
        let op = TimeoutOp::from_request_type(request_type);
        let _one = match tokio::time::timeout_at(deadline, self.requests.lock()).await {
            Ok(g) => g,
            Err(_) => return Err(AxError::Timeout(self.timeout_detail(op, TimeoutPhase::Lock, started, budget, 0))),
        };
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).contains(&request_type) {
            // A previous request of this exact type timed out on the wire; late replies (especially errors or unkeyed
            // responses like `APP_OBJECT` / `FRONTMOST_APP`) cannot be safely distinguished, so force a clean session.
            self.abandon();
            return Err(AxError::Closed);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AxError::Timeout(self.timeout_detail(op, TimeoutPhase::Budget, started, budget, 0)));
        }
        let (mut rx, flight) = self.start()?;
        let mut closed = self.closed.clone();
        let r = async {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut msg = Vec::new();
            let used_template = if action_type == 0
                && let (Some(o), [("attributes", Param::Ints(attrs))]) = (object, params)
            {
                archive::emit_attr_request_data(request_type, 0, o, attrs, CLIENT_TYPE, |len, write| {
                    dtx::push_host_data_invocation_with(&mut msg, id, len, write);
                })
            } else {
                false
            };
            if !used_template {
                let body = archive::encode_data(&archive::encode_request_with_action(
                    request_type,
                    0,
                    action_type,
                    object,
                    params,
                    CLIENT_TYPE,
                ));
                dtx::push_host_data_invocation(&mut msg, id, &body);
            }
            let per_write = tokio::time::Instant::now() + WRITE_TIMEOUT;
            let write_deadline = per_write.min(deadline);
            let write_budget = write_deadline.saturating_duration_since(started_tokio);
            match tokio::time::timeout_at(write_deadline, async { send(&mut *self.writer.lock().await, &msg).await })
                .await
            {
                Ok(r) => r?,
                Err(_) => {
                    return Err(write_stalled(self.timeout_detail(op, TimeoutPhase::Write, started, write_budget, 0)));
                }
            }
            let mut skipped_replies = 0usize;
            loop {
                let r = tokio::select! {
                    r = tokio::time::timeout_at(deadline, rx.recv()) => match r {
                        Ok(Some(r)) => r,
                        Ok(None) => return Err(AxError::Closed),
                        Err(_) => {
                            self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).insert(request_type);
                            return Ok(Err(AxError::Timeout(self.timeout_detail(
                                op,
                                TimeoutPhase::Reply,
                                started,
                                budget,
                                skipped_replies,
                            ))));
                        }
                    },
                    _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                };
                let same_object = object.is_none_or(|o| r.object.is_none_or(|a| (a.pid, a.id) == (o.pid, o.id)));
                if r.request_type == request_type && same_object && accept(&r) {
                    return Ok(Ok(r));
                }
                skipped_replies += 1;
                tracing::debug!("remoteAXService: passed over a late answer to request type {}", r.request_type);
            }
        }
        .await;
        // written whole: an unanswered request (a timeout) leaves the stream as it was; a late answer is passed over
        let r = match r {
            Ok(r) => {
                flight.done();
                r
            }
            Err(e) => return Err(e),
        };
        let r = r?;
        if r.error != 0 {
            if request_type == request::ACTION {
                return Err(AxError::ActionFailed { action: action_type, code: r.error });
            }
            return Err(AxError::Protocol(format!("request type {request_type} failed: error {}", r.error)));
        }
        Ok(r)
    }

    /// Performs an accessibility action (`request::ACTION = 7`, `actionType = action`) on `object` within
    /// `budget.min(self.request_timeout())`.
    ///
    /// A non-zero `AXPTranslatorResponse.error` (or explicit `Bool(false)` result) returns
    /// [`AxError::ActionFailed`] without closing or tainting the session so subsequent calls continue seamlessly.
    pub async fn perform_action(&self, object: ObjectRef, action: i64, budget: Duration) -> Result<()> {
        let r = self
            .request_with_action_matching_within(
                request::ACTION,
                action,
                Some(object),
                &[],
                budget.min(self.request_timeout),
                |_| true,
            )
            .await?;
        if matches!(r.result, Obj::Bool(false)) {
            return Err(AxError::ActionFailed { action, code: -1 });
        }
        Ok(())
    }

    /// Performs the accessibility press action (`request::ACTION = 7`, `action::PRESS = 5`) on `object` within
    /// `budget.min(self.request_timeout())`.
    pub async fn press_within(&self, object: ObjectRef, budget: Duration) -> Result<()> {
        self.perform_action(object, action::PRESS, budget).await
    }

    /// Performs the accessibility press action (`request::ACTION = 7`, `action::PRESS = 5`) on `object` using this
    /// session's default [`Self::request_timeout`].
    pub async fn press(&self, object: ObjectRef) -> Result<()> {
        self.press_within(object, self.request_timeout).await
    }

    /// The frontmost application's element, bounded to `budget.min(self.request_timeout())`.
    pub async fn frontmost_app_within(&self, budget: Duration) -> Result<ObjectRef> {
        let r = self.request_within(request::FRONTMOST_APP, None, &[], budget.min(self.request_timeout)).await?;
        tree::object_ref(&r.result).ok_or_else(|| AxError::Protocol("no frontmost app".into()))
    }

    /// The application element of process `pid` (in front or not), bounded to `budget.min(self.request_timeout())`.
    pub async fn app_object_within(&self, pid: i64, budget: Duration) -> Result<ObjectRef> {
        let r = self
            .request_matching_within(
                request::APP_OBJECT,
                None,
                &[("pid", Param::Int(pid))],
                budget.min(self.request_timeout),
                // Sessions with a prior timed-out `APP_OBJECT` are already abandoned by `request_matching_within`, so
                // an untainted session safely accepts explicit empty/error answers while still skipping stray objects
                // belonging to another PID.
                |r| r.error != 0 || tree::object_ref(&r.result).is_none_or(|o| o.pid == pid),
            )
            .await
            .map_err(|e| match e {
                AxError::Protocol(msg) => AxError::Protocol(format!("no application element for pid {pid} ({msg})")),
                other => other,
            })?;
        match tree::object_ref(&r.result) {
            Some(o) if o.pid == pid => Ok(o),
            Some(o) => Err(AxError::Protocol(format!("application element pid mismatch: wanted {pid}, got {}", o.pid))),
            None => Err(AxError::Protocol(format!("no application element for pid {pid}"))),
        }
    }

    /// The element on top at the point `(x, y)` of the screen, whichever process draws it (an app's, a web page's,
    /// an alert's, a key's): one request, 10 to 13 ms (iPhone19,4, iOS 27.3, Wi-Fi). `display`: the display to ask
    /// about. Without it this foldable answered for its first display, the cover, also while the inner one was lit.
    /// `None`: the phone's error to this point (nothing there, or it can't tell).
    ///
    /// Request type 6 (`-[AXPTranslator_iOS processHitTest:]`, iOS 27.2 simulator runtime): parameters `point` (an
    /// NSValue of a CGPoint), `displayId` and optionally `contextId`. It names no element: with one named by process
    /// alone the phone answers error 7 (there is no `rawElementData` to hit-test from), with none it asks the
    /// system-wide element (`AXUIElementCopyElementUsingDisplayIdAtPosition`). The element comes back by the same
    /// pid and object ID as the tree walk gives it (native elements, a web page's text fields); for a web page's
    /// checkbox or radio button it is the text element inside the control
    pub async fn element_at_within(
        &self,
        x: f64,
        y: f64,
        display: Option<i64>,
        budget: Duration,
    ) -> Result<Option<ObjectRef>> {
        let mut params = vec![("point", Param::Point(x, y))];
        if let Some(d) = display {
            params.push(("displayId", Param::Int(d)));
        }
        match self.request_within(request::HIT_TEST, None, &params, budget.min(self.request_timeout)).await {
            Ok(r) => Ok(tree::object_ref(&r.result)),
            Err(AxError::Protocol(why)) => {
                tracing::debug!("remoteAXService: no element at ({x}, {y}): {why}");
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// One element's requested attributes in a single round-trip, without walking its children.
    /// Returns `Ok(None)` when the element is gone or could not be read.
    pub async fn element_attrs_within(
        &self,
        object: ObjectRef,
        attrs: &[i64],
        budget: Duration,
    ) -> Result<Option<Element>> {
        let (mut elements, _) = self.walk_report_attrs(object, 1, budget, 0, attrs).await?;
        Ok((!elements.is_empty()).then(|| elements.swap_remove(0)))
    }

    /// Reads a small batch of elements' `attrs` in one pipelined write/receive cycle, preserving order for those that
    /// answered without error.
    async fn fetch_batch_within(
        &self,
        objects: &[ObjectRef],
        attrs: &[i64],
        deadline: tokio::time::Instant,
    ) -> Result<Vec<(Element, Vec<ObjectRef>)>> {
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        let _one = match tokio::time::timeout_at(deadline, self.requests.lock()).await {
            Ok(g) => g,
            Err(_) => {
                return Err(AxError::Timeout(self.timeout_detail(
                    TimeoutOp::Attributes,
                    TimeoutPhase::Lock,
                    Instant::now(),
                    Duration::ZERO,
                    0,
                )));
            }
        };
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).contains(&request::ATTRIBUTES) {
            self.abandon();
            return Err(AxError::Closed);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AxError::Timeout(self.timeout_detail(
                TimeoutOp::Attributes,
                TimeoutPhase::Budget,
                Instant::now(),
                Duration::ZERO,
                0,
            )));
        }
        let (mut rx, flight) = self.start()?;
        let mut closed = self.closed.clone();
        let mut pending: PendingMap<usize> = PendingMap::new();
        let mut write_buf = Vec::new();
        let mut slots: Vec<Option<(Element, Vec<ObjectRef>)>> = vec![None; objects.len()];
        let mut seen = HashSet::new();
        for (idx, &o) in objects.iter().enumerate() {
            if !seen.insert((o.pid, o.id)) {
                continue;
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            push_attr_request(&mut write_buf, id, o, attrs);
            pending.insert(o, idx);
        }
        if pending.is_empty() {
            flight.done();
            return Ok(Vec::new());
        }
        let write_started = Instant::now();
        let now = tokio::time::Instant::now();
        let write_wait = WRITE_TIMEOUT + Duration::from_millis(5) * pending.len() as u32;
        let write_deadline = (now + write_wait).min(deadline);
        let write_budget = write_deadline.saturating_duration_since(now);
        match tokio::time::timeout_at(write_deadline, async { send(&mut *self.writer.lock().await, &write_buf).await })
            .await
        {
            Ok(r) => r?,
            Err(_) => {
                return Err(write_stalled(self.timeout_detail(
                    TimeoutOp::Attributes,
                    TimeoutPhase::Write,
                    write_started,
                    write_budget,
                    0,
                )));
            }
        }
        let recv_started = Instant::now();
        let recv_wait = self.request_timeout + Duration::from_millis(20) * pending.len() as u32;
        let recv_deadline = (tokio::time::Instant::now() + recv_wait).min(deadline);
        let mut skipped = 0usize;
        while !pending.is_empty() {
            let r = tokio::select! {
                r = tokio::time::timeout_at(recv_deadline, rx.recv()) => match r {
                    Ok(Some(r)) => r,
                    Ok(None) => return Err(AxError::Closed),
                    Err(_) => {
                        return Err(AxError::Timeout(self.timeout_detail(
                            TimeoutOp::Attributes,
                            TimeoutPhase::Reply,
                            recv_started,
                            recv_wait,
                            skipped,
                        )));
                    }
                },
                _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
            };
            if r.request_type != request::ATTRIBUTES {
                skipped += 1;
                continue;
            }
            let Some(entry) = pending.take(r.object) else {
                skipped += 1;
                continue;
            };
            if r.error == 0 {
                slots[entry.meta] = Some(tree::element(Some(entry.object), &r.result, None, 1));
            }
        }
        flight.done();
        Ok(slots.into_iter().flatten().collect())
    }

    /// Reads the on-screen keyboard's `space` and return/submit keys without walking the whole screen (2–3 round
    /// trips: `app`'s children list, then a pipelined batch on its trailing children, plus one fallback
    /// container step when the keyboard lives inside a `Keyboard` / `REMOTE_HOST` child).
    pub async fn keyboard_keys_within(&self, app: ObjectRef, budget: Duration) -> Result<KeyboardKeys> {
        let deadline = tokio::time::Instant::now() + budget;
        let root_attrs = [attr::CHILDREN as i64, attr::NAVIGATION_ORDER as i64];
        let root_batch = self.fetch_batch_within(&[app], &root_attrs, deadline).await?;
        let Some((_, kids)) = root_batch.into_iter().next() else {
            return Ok(KeyboardKeys::default());
        };
        if kids.is_empty() {
            return Ok(KeyboardKeys::default());
        }
        let start = kids.len().saturating_sub(KEYBOARD_TAIL);
        let tail = self.fetch_batch_within(&kids[start..], &attr::KEYBOARD_KEY, deadline).await?;
        let els: Vec<Element> = tail.iter().map(|(e, _)| e.clone()).collect();
        let found = extract_keyboard_keys(&els);
        if found.space.is_some() {
            return Ok(found);
        }
        // Keyboard hosted inside a `Keyboard` (`xc_type == 19`) or `REMOTE_HOST` container at the tail of `app`
        for (e, sub_kids) in tail.into_iter().rev() {
            if sub_kids.is_empty() {
                continue;
            }
            let maybe_kb = crate::node::kind(&e) == "Keyboard"
                || e.traits & tree::trait_bit::REMOTE_HOST != 0
                || sub_kids.len() >= 8;
            if !maybe_kb {
                continue;
            }
            let sub_start = sub_kids.len().saturating_sub(KEYBOARD_TAIL);
            let sub = self.fetch_batch_within(&sub_kids[sub_start..], &attr::KEYBOARD_KEY, deadline).await?;
            let sub_els: Vec<Element> = sub.into_iter().map(|(el, _)| el).collect();
            let sub_found = extract_keyboard_keys(&sub_els);
            if sub_found.space.is_some() {
                return Ok(sub_found);
            }
        }
        Ok(KeyboardKeys::default())
    }

    /// `root` and the elements under it, depth first in reading order, each with [`attr::WALK`]: at most `limit` of
    /// them, within `budget`. Requests are pipelined with a sliding window of up to `BATCH` in flight. Elements with
    /// any of the traits `prune` are listed, but not walked into. Returns the specific [`WalkCutoff`] reason when the
    /// walk stopped early.
    ///
    /// This is how the screen is read: the phone pushes a tree by itself only when the frontmost app changes (and on
    /// connecting), not when an app changes its own screen (iPhone 15 Pro Max, iOS 27.2.1, 2026-11-15).
    /// Asking for a tree dump (request type 11) closes the connection
    pub async fn walk_report(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        self.walk_report_attrs(root, limit, budget, prune, &attr::WALK).await
    }

    async fn walk_report_attrs(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
        walk_attrs: &[i64],
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if limit == 0 {
            return Ok((Vec::new(), Some(WalkCutoff::ElementLimit)));
        }
        let deadline = tokio::time::Instant::now() + budget;
        let _one = match tokio::time::timeout_at(deadline, self.requests.lock()).await {
            Ok(g) => g,
            Err(_) => return Ok((Vec::new(), Some(WalkCutoff::Timeout))),
        };
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).contains(&request::ATTRIBUTES) {
            self.abandon();
            return Err(AxError::Closed);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok((Vec::new(), Some(WalkCutoff::Timeout)));
        }

        let mut parsed: HashMap<(i64, u64), (Element, Vec<ObjectRef>)> = HashMap::new();
        let mut seen = HashSet::from([(root.pid, root.id)]);
        let mut frontier: VecDeque<(ObjectRef, usize, Option<ObjectRef>)> = VecDeque::from([(root, 0, None)]);
        let mut nav_fallback_frontier: VecDeque<(ObjectRef, usize, Option<ObjectRef>)> = VecDeque::new();
        let mut used_nav_fallback: HashSet<(i64, u64)> = HashSet::new();
        let mut missing: Vec<(ObjectRef, ObjectRef)> = Vec::new();
        let mut cutoff = None;
        // Set whenever we stop early with in-flight requests or an interrupted write on the wire, so dropping
        // `InFlight` without `done()` marks this session closed and prevents late replies from polluting the next read.
        let mut leave_abandoned = false;

        let (mut rx, flight) = self.start()?;
        let mut closed = self.closed.clone();
        // Metadata: (depth, parent, is_nav_fallback)
        let mut pending: PendingMap<(usize, Option<ObjectRef>, bool)> = PendingMap::new();
        let mut normal_pending: usize = 0;
        let mut write_buf = Vec::new();
        let mut stop_dispatch = false;
        let mut batch_skipped = 0usize;

        let walk_res: Result<Result<()>> = async {
            loop {
                if tokio::time::Instant::now() >= deadline {
                    if !pending.is_empty() || !frontier.is_empty() || !nav_fallback_frontier.is_empty() {
                        cutoff.get_or_insert(WalkCutoff::Timeout);
                        if !pending.is_empty() {
                            leave_abandoned = true;
                        }
                    }
                    break;
                }

                if !stop_dispatch && (!nav_fallback_frontier.is_empty() || !frontier.is_empty()) {
                    let mut sent_any = 0usize;
                    write_buf.clear();
                    if parsed.len() >= limit {
                        if !frontier.is_empty() {
                            cutoff = Some(WalkCutoff::ElementLimit);
                            stop_dispatch = true;
                        } else {
                            // `parsed.len() == limit` with an empty normal frontier, yet a container still has a
                            // deferred `NAVIGATION_ORDER` fallback. Probe it so `WalkCutoff::ElementLimit` is reported
                            // iff unseen children exist behind it (and `None` when genuinely empty).
                            let nav_avail = BATCH.saturating_sub(pending.len());
                            let nav_to_send = nav_fallback_frontier.len().min(nav_avail);
                            for _ in 0..nav_to_send {
                                let Some((o, depth, parent)) = nav_fallback_frontier.pop_front() else { break };
                                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                                push_attr_request(&mut write_buf, id, o, &NAV_ORDER_FALLBACK);
                                pending.insert(o, (depth, parent, true));
                                sent_any += 1;
                            }
                        }
                    } else {
                        // First schedule any conditional `NAVIGATION_ORDER` fallbacks (they refine already-parsed nodes
                        // and do not consume additional `limit` slots). Skip dispatching them while normal slots are
                        // already full and `frontier` already guarantees `ElementLimit` if in-flight nodes succeed.
                        if parsed.len() + normal_pending < limit || frontier.is_empty() {
                            let nav_avail = BATCH.saturating_sub(pending.len());
                            let nav_to_send = nav_fallback_frontier.len().min(nav_avail);
                            for _ in 0..nav_to_send {
                                let Some((o, depth, parent)) = nav_fallback_frontier.pop_front() else { break };
                                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                                push_attr_request(&mut write_buf, id, o, &NAV_ORDER_FALLBACK);
                                pending.insert(o, (depth, parent, true));
                                sent_any += 1;
                            }
                        }
                        if !frontier.is_empty() {
                            let avail_window = BATCH.saturating_sub(pending.len());
                            let avail_limit = limit.saturating_sub(parsed.len() + normal_pending);
                            let to_send = frontier.len().min(avail_window).min(avail_limit);
                            for _ in 0..to_send {
                                let Some((o, depth, parent)) = frontier.pop_front() else { break };
                                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                                push_attr_request(&mut write_buf, id, o, walk_attrs);
                                pending.insert(o, (depth, parent, false));
                                normal_pending += 1;
                                sent_any += 1;
                            }
                        }
                    }
                    if sent_any > 0 {
                        let write_started = Instant::now();
                        let now = tokio::time::Instant::now();
                        let write_wait = WRITE_TIMEOUT + Duration::from_millis(5) * sent_any as u32;
                        let per_write_deadline = now + write_wait;
                        let write_deadline = per_write_deadline.min(deadline);
                        let write_budget = write_deadline.saturating_duration_since(now);
                        match tokio::time::timeout_at(write_deadline, async {
                            send(&mut *self.writer.lock().await, &write_buf).await
                        })
                        .await
                        {
                            Ok(r) => r?,
                            Err(_) if !parsed.is_empty() && deadline <= per_write_deadline => {
                                cutoff.get_or_insert(WalkCutoff::Timeout);
                                leave_abandoned = true;
                                break;
                            }
                            Err(_) => {
                                return Err(write_stalled(self.timeout_detail(
                                    TimeoutOp::Attributes,
                                    TimeoutPhase::Write,
                                    write_started,
                                    write_budget,
                                    0,
                                )));
                            }
                        }
                    }
                }

                if pending.is_empty() {
                    break;
                }

                let now = tokio::time::Instant::now();
                if now >= deadline {
                    cutoff.get_or_insert(WalkCutoff::Timeout);
                    leave_abandoned = true;
                    break;
                }
                let recv_started = Instant::now();
                let recv_wait = self.request_timeout + Duration::from_millis(20) * pending.len() as u32;
                let per_batch_deadline = now + recv_wait;
                let recv_deadline = per_batch_deadline.min(deadline);
                let first = tokio::select! {
                    r = tokio::time::timeout_at(recv_deadline, rx.recv()) => match r {
                        Ok(Some(r)) => r,
                        Ok(None) => return Err(AxError::Closed),
                        Err(_) if deadline <= per_batch_deadline => {
                            cutoff.get_or_insert(WalkCutoff::Timeout);
                            leave_abandoned = true;
                            break;
                        }
                        Err(_) => {
                            return Ok(Err(AxError::Timeout(self.timeout_detail(
                                TimeoutOp::Attributes,
                                TimeoutPhase::Reply,
                                recv_started,
                                recv_wait,
                                batch_skipped,
                            ))));
                        }
                    },
                    _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                };

                let mut process = |r: Response| -> bool {
                    if r.request_type != request::ATTRIBUTES {
                        batch_skipped += 1;
                        return pending.is_empty();
                    }
                    let Some(entry) = pending.take(r.object) else {
                        batch_skipped += 1;
                        return pending.is_empty();
                    };
                    batch_skipped = 0;
                    let (o, (depth, parent, is_nav_fallback)) = (entry.object, entry.meta);
                    if is_nav_fallback {
                        if r.error != 0 {
                            if let Some(parent) = parent {
                                missing.push((parent, o));
                            } else {
                                cutoff.get_or_insert(WalkCutoff::Unreadable);
                            }
                            return pending.is_empty();
                        }
                        let (_, nav_kids) = tree::element(Some(o), &r.result, None, depth);
                        if !nav_kids.is_empty() {
                            used_nav_fallback.insert((o.pid, o.id));
                            for k in &nav_kids {
                                if seen.insert((k.pid, k.id)) {
                                    frontier.push_back((*k, depth + 1, Some(o)));
                                }
                            }
                            if let Some((_, stored_kids)) = parsed.get_mut(&(o.pid, o.id)) {
                                *stored_kids = nav_kids;
                            }
                        }
                        return pending.is_empty();
                    }
                    normal_pending = normal_pending.saturating_sub(1);
                    if r.error != 0 {
                        if let Some(parent) = parent {
                            missing.push((parent, o));
                        } else {
                            cutoff.get_or_insert(WalkCutoff::Unreadable);
                        }
                        return pending.is_empty();
                    }
                    let (e, kids) = tree::element(Some(o), &r.result, None, depth);
                    let pruned = depth > 0 && e.traits & prune != 0;
                    if !pruned {
                        if depth >= 40 {
                            if !kids.is_empty() {
                                cutoff.get_or_insert(WalkCutoff::DepthLimit);
                            }
                        } else if kids.is_empty() && should_fallback_nav_order(depth, &e, limit, walk_attrs) {
                            nav_fallback_frontier.push_back((o, depth, parent));
                        } else {
                            for k in &kids {
                                if seen.insert((k.pid, k.id)) {
                                    frontier.push_back((*k, depth + 1, Some(o)));
                                }
                            }
                        }
                    }
                    parsed.insert((o.pid, o.id), (e, kids));
                    pending.is_empty()
                };

                let mut done = process(first);
                // Drain any already-received replies so newly discovered children flush together
                while !done {
                    match rx.try_recv() {
                        Ok(r) => done = process(r),
                        Err(_) => break,
                    }
                }
            }

            // An attribute error alone cannot distinguish a removed child from an unreadable live one.
            // Re-read each affected parent once under the SAME lock and unified deadline.
            if cutoff.is_none() && !missing.is_empty() {
                if tokio::time::Instant::now() >= deadline {
                    cutoff = Some(WalkCutoff::Timeout);
                } else {
                    let mut recheck_pending: PendingMap<()> = PendingMap::new();
                    write_buf.clear();
                    for &(parent, _) in &missing {
                        if recheck_pending.contains(parent) {
                            continue;
                        }
                        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                        let recheck_attrs = if used_nav_fallback.contains(&(parent.pid, parent.id)) {
                            &RECHECK_CHILDREN_AND_NAV[..]
                        } else {
                            walk_attrs
                        };
                        push_attr_request(&mut write_buf, id, parent, recheck_attrs);
                        recheck_pending.insert(parent, ());
                    }
                    let count = recheck_pending.len() as u32;
                    let write_started = Instant::now();
                    let now = tokio::time::Instant::now();
                    let write_wait = WRITE_TIMEOUT + Duration::from_millis(5) * count;
                    let per_write_deadline = now + write_wait;
                    let write_deadline = per_write_deadline.min(deadline);
                    let write_budget = write_deadline.saturating_duration_since(now);
                    let wrote = match tokio::time::timeout_at(write_deadline, async {
                        send(&mut *self.writer.lock().await, &write_buf).await
                    })
                    .await
                    {
                        Ok(r) => {
                            r?;
                            true
                        }
                        Err(_) if deadline <= per_write_deadline => {
                            cutoff = Some(WalkCutoff::Timeout);
                            leave_abandoned = true;
                            false
                        }
                        Err(_) => {
                            return Err(write_stalled(self.timeout_detail(
                                TimeoutOp::Attributes,
                                TimeoutPhase::Write,
                                write_started,
                                write_budget,
                                0,
                            )));
                        }
                    };
                    if wrote {
                        let mut fresh = HashMap::new();
                        let recheck_started = Instant::now();
                        let recheck_wait = self.request_timeout + Duration::from_millis(20) * count;
                        let per_batch_deadline = tokio::time::Instant::now() + recheck_wait;
                        let recv_deadline = per_batch_deadline.min(deadline);
                        let mut recheck_skipped = 0usize;
                        while !recheck_pending.is_empty() {
                            if tokio::time::Instant::now() >= deadline {
                                cutoff = Some(WalkCutoff::Timeout);
                                leave_abandoned = true;
                                break;
                            }
                            let r = tokio::select! {
                                r = tokio::time::timeout_at(recv_deadline, rx.recv()) => match r {
                                    Ok(Some(r)) => r,
                                    Ok(None) => return Err(AxError::Closed),
                                    Err(_) if deadline <= per_batch_deadline => {
                                        cutoff = Some(WalkCutoff::Timeout);
                                        leave_abandoned = true;
                                        break;
                                    }
                                    Err(_) => {
                                        return Ok(Err(AxError::Timeout(self.timeout_detail(
                                            TimeoutOp::Attributes,
                                            TimeoutPhase::Reply,
                                            recheck_started,
                                            recheck_wait,
                                            recheck_skipped,
                                        ))));
                                    }
                                },
                                _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                            };
                            if r.request_type != request::ATTRIBUTES {
                                recheck_skipped += 1;
                                continue;
                            }
                            let Some(entry) = recheck_pending.take(r.object) else {
                                recheck_skipped += 1;
                                continue;
                            };
                            if r.error == 0 {
                                fresh.insert(entry.object, r.result);
                            }
                        }
                        if cutoff.is_none() {
                            // Children are told apart by (pid, id): a reference's `is_app` flag may differ between reads.
                            let all_gone = missing.iter().all(|(parent, child)| {
                                fresh.get(parent).is_some_and(|a| {
                                    let (_, kids) = tree::element(Some(*parent), a, None, 0);
                                    kids.iter().all(|k| {
                                        (k.pid, k.id) != (child.pid, child.id) && seen.contains(&(k.pid, k.id))
                                    })
                                })
                            });
                            if all_gone {
                                // Drop the edges the re-read showed gone, so a vanished child cannot reach the tree.
                                for (parent, child) in &missing {
                                    if let Some((_, kids)) = parsed.get_mut(&(parent.pid, parent.id)) {
                                        kids.retain(|k| (k.pid, k.id) != (child.pid, child.id));
                                    }
                                }
                            } else {
                                cutoff = Some(WalkCutoff::Unreadable);
                            }
                        }
                    }
                }
            }
            Ok(Ok(()))
        }
        .await;

        match walk_res {
            Ok(Ok(())) => {
                if !leave_abandoned {
                    flight.done();
                }
                Ok((tree::assemble_parsed(root, parsed), cutoff))
            }
            Ok(Err(e)) => {
                // Single-batch timeout leaves unanswered attributes requests in flight: abandon the session so late
                // replies cannot collide with a subsequent walk on the same objects.
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// The elements under `root` as [`Self::walk_report`] reads them, without the root (the `parent` indexes point
    /// into the returned list, `None` for the root's children), returning the specific [`WalkCutoff`] reason when the
    /// walk stopped early.
    ///
    /// Returns [`AxError::Protocol`] when `root` itself could not be read (`els.is_empty()` with
    /// [`WalkCutoff::Unreadable`], e.g. a stale `ObjectRef` for a restarted process), distinguishing an unreadable
    /// root from a live root whose child(ren) failed to read (where `els` still contains the root before it is
    /// stripped).
    pub async fn walk_children_report(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        let (mut els, cutoff) = self.walk_report_attrs(root, limit + 1, budget, prune, &attr::OVERLAY).await?;
        if els.is_empty() && cutoff == Some(WalkCutoff::Unreadable) {
            return Err(AxError::Protocol(format!("unreadable root element for pid {}", root.pid)));
        }
        if !els.is_empty() {
            els.remove(0);
        }
        for e in &mut els {
            e.parent = e.parent.and_then(|p| p.checked_sub(1));
        }
        Ok((els, cutoff))
    }

    /// Tells the phone this client no longer needs accessibility (it then closes the connection)
    pub async fn close(&self) {
        self.close_within(Duration::from_secs(1)).await;
    }

    /// Like [`Self::close`], clamping the final notification write to `budget` so callers operating under an absolute
    /// deadline never stall for a full second when tearing down a slow session.
    ///
    /// Atomically marks the session abandoned before any await so [`Self::is_closed`] is immediately `true` on return
    /// (without waiting for the aborted reader task to be polled) and repeated/concurrent `close` calls never emit a
    /// duplicate teardown frame.
    pub async fn close_within(&self, budget: Duration) {
        // half a request may be on the stream: nothing more is written, the connection just goes
        if self.abandoned.swap(true, Ordering::SeqCst) || budget.is_zero() {
            self.reader.abort();
            return;
        }
        // Ensure the reader task is aborted even if `close_within` is cancelled mid-write.
        struct AbortOnDrop<'a>(&'a tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop<'_> {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _abort = AbortOnDrop(&self.reader);
        let no = archive::encode_scalar(Value::Boolean(false));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = dtx::invocation(id, "clientNeedsAccessibility:", vec![no], false);
        let _ = tokio::time::timeout(budget.min(Duration::from_secs(1)), async {
            send(&mut *self.writer.lock().await, &msg).await
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone that answers the handshake and then reads everything without answering, until `hang_up` fires
    async fn phone(hang_up: tokio::sync::oneshot::Receiver<()>) -> Session<tokio::io::DuplexStream> {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let serve = async {
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    if f.selector().as_deref() == Some("deviceAPIVersion") {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                }
            };
            tokio::select! {
                () = serve => {}
                _ = hang_up => {}
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    /// A request dropped halfway (a background check that gave way to an action) leaves the stream in an unknown
    /// state: the session counts as closed, so the next request opens a new one instead of reading a stale answer
    #[tokio::test]
    async fn a_cancelled_request_abandons_the_session() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        assert!(!s.is_closed());
        let cancelled = tokio::time::timeout(Duration::from_millis(50), s.request(request::FRONTMOST_APP, None, &[]));
        assert!(cancelled.await.is_err());
        assert!(s.is_closed(), "abandoned");
        assert!(matches!(s.request(request::FRONTMOST_APP, None, &[]).await, Err(AxError::Closed)));
        // nothing reads or answers on that stream any more
        tokio::time::timeout(Duration::from_secs(1), async {
            while !s.reader.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the reader stopped");
    }

    /// Not answered in time (the service is stuck, which the daemon may restart it for): the request was written
    /// whole, so the session stays usable
    #[tokio::test]
    async fn an_unanswered_request_keeps_the_session() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        assert!(matches!(s.request(request::FRONTMOST_APP, None, &[]).await, Err(AxError::Timeout(_))));
        assert!(!s.is_closed());
    }

    /// The phone hangs up while a request waits: it ends at once, not when its time is up
    #[tokio::test]
    async fn a_closed_connection_ends_the_wait() {
        let (hang_up, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        let t0 = Instant::now();
        let asked = s.request(request::FRONTMOST_APP, None, &[]);
        let (r, ()) = tokio::join!(asked, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = hang_up.send(());
        });
        assert!(matches!(r, Err(AxError::Closed)), "{r:?}");
        assert!(t0.elapsed() < REQUEST_TIMEOUT, "{:?}", t0.elapsed());
    }

    /// A mock phone backed by a tree map `(pid, id) -> (label, children)` with optional error/response-ordering/attr
    /// recording hooks for testing pipelined walks end-to-end over real DTX framing
    async fn tree_phone<F>(mut handler: F) -> Session<tokio::io::DuplexStream>
    where
        F: FnMut(ObjectRef, Vec<i64>) -> Vec<Vec<u8>> + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::ATTRIBUTES as i128) {
                            continue;
                        }
                        let Some(obj) = req.field("translation").and_then(tree::object_ref) else { continue };
                        let attrs = req
                            .field("parameters")
                            .and_then(|p| match p {
                                Obj::Dict(d) => {
                                    d.iter().find(|(k, _)| k.as_str() == Some("attributes")).map(|(_, v)| v)
                                }
                                _ => None,
                            })
                            .and_then(Obj::as_array)
                            .map(|a| a.iter().filter_map(Obj::as_int).map(|i| i as i64).collect())
                            .unwrap_or_default();
                        for resp in handler(obj, attrs) {
                            let id = next_id;
                            next_id += 1;
                            let msg = dtx::invocation(
                                id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&resp)],
                                false,
                            );
                            if send(&mut w, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    #[tokio::test]
    async fn pipelined_walk_handles_out_of_order_replies_and_element_limit() {
        let obj = |id, is_app| ObjectRef { pid: 42, id, is_app };
        // Build a 3-level tree: root(1) -> [2, 3]; 2 -> [4, 5]; 3 -> [6]
        let mut deferred: Option<Vec<u8>> = None;
        let seen_attrs: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen_attrs_phone = seen_attrs.clone();
        let s = tree_phone(move |o, attrs| {
            seen_attrs_phone.lock().unwrap().push(attrs.len());
            match o.id {
                1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2, false), obj(3, false)])],
                // Hold reply for 2 until 3 arrives, then flush 3 before 2 (out-of-order!)
                2 => {
                    deferred = Some(archive::encode_attr_response(o, 0, Some("n2"), &[obj(4, false), obj(5, false)]));
                    Vec::new()
                }
                3 => {
                    let mut out = vec![archive::encode_attr_response(o, 0, Some("n3"), &[obj(6, false)])];
                    if let Some(d) = deferred.take() {
                        out.push(d);
                    }
                    out
                }
                4 => vec![archive::encode_attr_response(o, 0, Some("n4"), &[])],
                5 => vec![archive::encode_attr_response(o, 0, Some("n5"), &[])],
                6 => vec![archive::encode_attr_response(o, 0, Some("n6"), &[])],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;

        let (els, cutoff) = s.walk_report(obj(1, true), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["root", "n2", "n4", "n5", "n3", "n6"]);
        assert!(seen_attrs.lock().unwrap().iter().all(|&n| n == attr::WALK.len()));

        // Element limit cuts off cleanly without leaving stray responses on the stream
        let (limited, cutoff) = s.walk_report(obj(1, true), 3, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::ElementLimit));
        assert_eq!(limited.len(), 3);

        // walk_children_report uses the OVERLAY attribute set and drops the root
        seen_attrs.lock().unwrap().clear();
        let (kids, cutoff) = s.walk_children_report(obj(1, true), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = kids.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["n2", "n4", "n5", "n3", "n6"]);
        assert_eq!(kids[0].parent, None);
        assert_eq!(kids[1].parent, Some(0));
        assert!(seen_attrs.lock().unwrap().iter().all(|&n| n == attr::OVERLAY.len()));
    }

    #[tokio::test]
    async fn pipelined_walk_reports_depth_limit_and_rechecks_missing_children() {
        let obj = |id| ObjectRef { pid: 7, id, is_app: id == 1 };
        // Chain of 43 elements (depth 0..42) exceeds the depth 40 cap
        let deep = tree_phone(move |o, _| {
            let kids = if o.id < 43 { vec![obj(o.id + 1)] } else { Vec::new() };
            vec![archive::encode_attr_response(o, 0, Some(&format!("d{}", o.id)), &kids)]
        })
        .await;
        let (els, cutoff) = deep.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::DepthLimit));
        assert_eq!(els.len(), 41);

        // Missing child that disappears on parent re-read -> complete walk (cutoff == None)
        let mut root_reads = 0usize;
        let transient = tree_phone(move |o, _| match o.id {
            1 => {
                root_reads += 1;
                let kids = if root_reads == 1 { vec![obj(2), obj(3)] } else { vec![obj(2)] };
                vec![archive::encode_attr_response(o, 0, Some("root"), &kids)]
            }
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = transient.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        assert_eq!(els.len(), 2);

        // Missing child still listed on parent re-read -> WalkCutoff::Unreadable
        let unreadable = tree_phone(move |o, _| match o.id {
            1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2), obj(3)])],
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (_, cutoff) = unreadable.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
    }

    /// A child a re-read still lists under another `is_app` flag is the same unreadable element, not one that went
    /// away: the walk must report a cutoff instead of a complete tree without it.
    #[tokio::test]
    async fn a_recheck_tells_children_apart_by_identity_not_by_the_app_flag() {
        let child = |id, is_app| ObjectRef { pid: 74, id, is_app };
        let mut root_reads = 0usize;
        let tree = tree_phone(move |o, _| match o.id {
            1 => {
                root_reads += 1;
                let unreadable = if root_reads == 1 { child(3, false) } else { child(3, true) };
                vec![archive::encode_attr_response(o, 0, Some("root"), &[child(2, false), unreadable])]
            }
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = tree.walk_report(child(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
        assert_eq!(els.len(), 2);
    }

    #[tokio::test]
    async fn walk_children_report_distinguishes_unreadable_root_from_unreadable_children() {
        let obj = |id| ObjectRef { pid: 77, id, is_app: id == 1 };

        // 1. Root itself returns an AX error (e.g. stale PID after SpringBoard restarted) -> Err(AxError::Protocol)
        let dead_root = tree_phone(move |o, _| vec![archive::encode_attr_response(o, -25202, None, &[])]).await;
        let err = dead_root.walk_children_report(obj(1), 80, Duration::from_secs(2), 0).await.unwrap_err();
        assert!(matches!(err, AxError::Protocol(ref msg) if msg.contains("77")), "expected Protocol error: {err:?}");

        // 2. Live root with one readable child and one unreadable child -> Ok(([alive], Some(WalkCutoff::Unreadable)))
        let partial = tree_phone(move |o, _| match o.id {
            1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2), obj(3)])],
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = partial.walk_children_report(obj(1), 80, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].label, "alive");

        // 3. Live root whose ONLY child is unreadable -> root was still read before stripping, so Ok(([], Unreadable))
        let only_child_bad = tree_phone(move |o, _| match o.id {
            1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2)])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = only_child_bad.walk_children_report(obj(1), 80, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
        assert!(els.is_empty(), "live root with unreadable child must stay Ok(([], Unreadable)), not Err");

        // 4. Root times out before answering -> Ok(([], Some(WalkCutoff::Timeout))) (not misclassified as dead root)
        let slow_root = slow_tree_phone(move |o| {
            (Duration::from_millis(300), archive::encode_attr_response(o, 0, Some("root"), &[]))
        })
        .await;
        let (els, cutoff) = slow_root.walk_children_report(obj(1), 80, Duration::from_millis(80), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(els.is_empty());
    }

    /// A mock phone that delays each reply asynchronously (simulating a slow device whose replies trickle in after
    /// all requests have already been dispatched).
    async fn slow_tree_phone<F>(mut handler: F) -> Session<tokio::io::DuplexStream>
    where
        F: FnMut(ObjectRef) -> (Duration, Vec<u8>) + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::ATTRIBUTES as i128) {
                            continue;
                        }
                        let Some(obj) = req.field("translation").and_then(tree::object_ref) else { continue };
                        let (delay, resp) = handler(obj);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let id = next_id;
                        next_id += 1;
                        let msg = dtx::invocation(
                            id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&resp)],
                            false,
                        );
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    /// P2 regression: a 21-node tree whose replies trickle in slower than the walk budget (even after all 20 child
    /// requests have already been dispatched) must cut off at the budget with `WalkCutoff::Timeout`, return the nodes
    /// already received, and abandon the session so late replies cannot poison the next read.
    #[tokio::test]
    async fn slow_tree_walk_honors_total_budget_and_isolates_late_replies() {
        let obj = |id| ObjectRef { pid: 77, id, is_app: id == 1 };
        let children: Vec<ObjectRef> = (2..=21).map(obj).collect();
        let s = slow_tree_phone(move |o| {
            if o.id == 1 {
                (Duration::ZERO, archive::encode_attr_response(o, 0, Some("root"), &children))
            } else {
                // 20 children * 25ms = 500ms total (> 180ms budget), yet each reply is well below REQUEST_TIMEOUT.
                (Duration::from_millis(25), archive::encode_attr_response(o, 0, Some(&format!("c{}", o.id)), &[]))
            }
        })
        .await;

        let budget = Duration::from_millis(180);
        let t0 = Instant::now();
        let (els, cutoff) = s.walk_report(obj(1), 400, budget, 0).await.unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(cutoff, Some(WalkCutoff::Timeout), "must report Timeout once total budget expires");
        assert!(elapsed < Duration::from_millis(380), "walk overran budget: {elapsed:?}");
        assert!(!els.is_empty() && els.len() < 21, "should return partial tree read before budget, got {}", els.len());
        assert!(s.is_closed(), "session with in-flight late replies must be abandoned to prevent poisoning next read");
        assert!(matches!(s.walk_report(obj(1), 400, budget, 0).await, Err(AxError::Closed)));
    }

    /// Unified deadline covers lock acquisition and parent re-reads as well.
    #[tokio::test]
    async fn walk_budget_bounds_lock_wait_and_parent_reread() {
        let obj = |id| ObjectRef { pid: 88, id, is_app: id == 1 };

        // 1. Waiting on `self.requests` past the budget returns Timeout without abandoning a healthy session.
        let s = tree_phone(move |o, _| vec![archive::encode_attr_response(o, 0, Some("root"), &[])]).await;
        let held = s.requests.lock().await;
        let t0 = Instant::now();
        let (els, cutoff) = s.walk_report(obj(1), 400, Duration::from_millis(60), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(els.is_empty());
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(!s.is_closed(), "no wire traffic occurred, so the session remains reusable");
        drop(held);
        let (els, cutoff) = s.walk_report(obj(1), 400, Duration::from_secs(1), 0).await.unwrap();
        assert_eq!(cutoff, None);
        assert_eq!(els.len(), 1);

        // 2. Parent re-read for a missing child shares the same deadline and abandons on expiry.
        let mut root_hits = 0usize;
        let slow_reread = slow_tree_phone(move |o| match o.id {
            1 => {
                root_hits += 1;
                if root_hits == 1 {
                    (Duration::ZERO, archive::encode_attr_response(o, 0, Some("root"), &[obj(2), obj(3)]))
                } else {
                    // Slow re-read exceeds remaining budget (well below REQUEST_TIMEOUT).
                    (Duration::from_millis(300), archive::encode_attr_response(o, 0, Some("root"), &[obj(2)]))
                }
            }
            2 => (Duration::ZERO, archive::encode_attr_response(o, 0, Some("alive"), &[])),
            _ => (Duration::ZERO, archive::encode_attr_response(o, -25212, None, &[])),
        })
        .await;
        let t0 = Instant::now();
        let (els, cutoff) = slow_reread.walk_report(obj(1), 400, Duration::from_millis(120), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(t0.elapsed() < Duration::from_millis(260), "parent re-read overran budget: {:?}", t0.elapsed());
        assert_eq!(els.len(), 2, "root and alive child preserved");
        assert!(slow_reread.is_closed(), "in-flight parent re-read abandoned session");
    }

    /// P2 regression: `frontmost_app_within`, `app_object_within`, and `close_within` strictly honor caller-supplied
    /// remaining budgets instead of falling back to full `REQUEST_TIMEOUT` (2 s) or `close` (1 s).
    #[tokio::test]
    async fn request_within_and_close_within_honor_caller_budget() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;

        let t0 = Instant::now();
        let err = s.frontmost_app_within(Duration::from_millis(120)).await.unwrap_err();
        assert!(matches!(err, AxError::Timeout(_)), "{err:?}");
        assert!(t0.elapsed() < Duration::from_millis(350), "frontmost_app_within overran: {:?}", t0.elapsed());
        assert!(!s.is_closed(), "read timeout after clean write keeps session open");

        let t1 = Instant::now();
        let err = s.app_object_within(42, Duration::from_millis(120)).await.unwrap_err();
        assert!(matches!(err, AxError::Timeout(_)), "{err:?}");
        assert!(t1.elapsed() < Duration::from_millis(350), "app_object_within overran: {:?}", t1.elapsed());

        // Closing with a zero budget aborts immediately without stalling for 1 s.
        let t2 = Instant::now();
        s.close_within(Duration::ZERO).await;
        assert!(t2.elapsed() < Duration::from_millis(100), "close_within(ZERO) stalled: {:?}", t2.elapsed());
        assert!(s.is_closed(), "close_within(ZERO) must mark session closed synchronously without yield_now");
    }

    /// S6-ax: `close_within` (both `Duration::ZERO` and non-zero budget) marks `is_closed()` synchronously before
    /// returning (no `yield_now` required), refuses further requests immediately, and deduplicates teardown frames on
    /// repeated or post-abandon calls.
    #[tokio::test]
    async fn close_within_marks_session_closed_immediately_and_deduplicates_teardown() {
        use std::sync::atomic::AtomicUsize;

        async fn spawn_counting_phone()
        -> (Session<tokio::io::DuplexStream>, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            let (ours, theirs) = tokio::io::duplex(1 << 20);
            let teardown_frames = Arc::new(AtomicUsize::new(0));
            let teardown_srv = teardown_frames.clone();
            let srv = tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(theirs);
                let mut seen_enable = false;
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    match f.selector().as_deref() {
                        Some("deviceAPIVersion") => {
                            let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                        }
                        Some("clientNeedsAccessibility:") => {
                            if !seen_enable {
                                seen_enable = true;
                            } else {
                                teardown_srv.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        _ => {}
                    }
                }
            });
            let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
            (s, teardown_frames, srv)
        }

        // 1. Normal close_within(non-zero): immediately `is_closed()` on return (no yield_now), rejects further calls,
        //    and a second close_within does not send a duplicate teardown frame.
        let (s, teardowns, srv) = spawn_counting_phone().await;
        assert!(!s.is_closed());
        s.close_within(Duration::from_millis(200)).await;
        assert!(s.is_closed(), "close_within must set abandoned synchronously before returning");
        assert!(matches!(s.frontmost_app_within(Duration::from_millis(50)).await, Err(AxError::Closed)));
        s.close_within(Duration::from_millis(200)).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(teardowns.load(Ordering::SeqCst), 1, "teardown notification must be written exactly once");
        srv.abort();

        // 2. Zero-budget close_within(Duration::ZERO): immediately `is_closed()` with zero teardown writes.
        let (s2, teardowns2, srv2) = spawn_counting_phone().await;
        s2.close_within(Duration::ZERO).await;
        assert!(s2.is_closed(), "close_within(ZERO) must set abandoned synchronously before returning");
        assert!(matches!(s2.frontmost_app_within(Duration::from_millis(50)).await, Err(AxError::Closed)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(teardowns2.load(Ordering::SeqCst), 0, "zero-budget close must not write teardown frame");
        srv2.abort();

        // 3. Already-abandoned session: close_within does not write a teardown frame onto a corrupted stream.
        let (s3, teardowns3, srv3) = spawn_counting_phone().await;
        s3.abandon();
        s3.close_within(Duration::from_millis(200)).await;
        assert!(s3.is_closed());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(teardowns3.load(Ordering::SeqCst), 0, "abandoned session must not write teardown frame");
        srv3.abort();

        // 4. Mid-write cancellation: dropping `close_within` while blocked on `writer` still leaves `is_closed()` true
        //    and aborts `reader` via `AbortOnDrop`.
        let (s4, _, srv4) = spawn_counting_phone().await;
        let writer_guard = s4.writer.lock().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), s4.close_within(Duration::from_secs(1))).await.is_err(),
            "close_within should stall on held writer lock until outer timeout cancels it"
        );
        assert!(s4.is_closed(), "cancelled close_within must still leave session marked closed");
        drop(writer_guard);
        for _ in 0..20 {
            if s4.reader.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(s4.reader.is_finished(), "AbortOnDrop must abort reader task when close_within is cancelled mid-write");
        srv4.abort();
    }

    /// Encodes a synthetic `AXPTranslatorResponse` carrying a single `AXPTranslationObject` as `resultData`.
    fn encode_app_object_reply(obj: ObjectRef) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut cls_obj = Dictionary::new();
        cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
        cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
        let mut cls_resp = Dictionary::new();
        cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
        cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

        let mut trans = Dictionary::new();
        trans.insert("$class".into(), Value::Uid(Uid::new(4)));
        trans.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));
        trans.insert("objectID".into(), Value::Uid(Uid::new(3)));
        trans.insert("pid".into(), Value::Integer(obj.pid.into()));

        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(5)));
        resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));

        let mut archive = Dictionary::new();
        archive.insert("$version".into(), Value::Integer(100_000u64.into()));
        archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        archive.insert("$top".into(), Value::Dictionary(top));
        archive.insert(
            "$objects".into(),
            Value::Array(vec![
                Value::String("$null".into()),
                Value::Dictionary(resp),
                Value::Dictionary(trans),
                Value::Integer(obj.id.into()),
                Value::Dictionary(cls_obj),
                Value::Dictionary(cls_resp),
            ]),
        );
        let mut out = Vec::new();
        Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
        out
    }

    /// P2 regression: (1) after an `app_object` request times out, reusing the session for another `app_object`
    /// abandons the session (`Closed`) instead of delivering the late reply from the previous PID; (2) even on a clean
    /// session, `app_object_within` ignores any stray reply whose `ObjectRef.pid` does not match the requested PID.
    #[tokio::test]
    async fn timed_out_app_object_isolates_late_pid_reply_and_validates_target_pid() {
        // 1. Timeout on PID 11, then reuse for PID 22 while server replies [PID 11, PID 22]: must isolate as Closed.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            let mut pending = Vec::new();
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::APP_OBJECT as i128) {
                            continue;
                        }
                        let pid =
                            req.field("parameters").and_then(|p| p.field("pid")).and_then(Obj::as_int).unwrap_or(0)
                                as i64;
                        pending.push(pid);
                        if pending.len() == 2 {
                            for p in pending.drain(..) {
                                let body = encode_app_object_reply(ObjectRef { pid: p, id: p as u64, is_app: true });
                                let msg = dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if send(&mut w, &msg).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert!(matches!(s.app_object_within(11, Duration::from_millis(60)).await, Err(AxError::Timeout(_))));
        let err = s.app_object_within(22, Duration::from_millis(500)).await.unwrap_err();
        assert!(matches!(err, AxError::Closed), "tainted session must isolate late APP_OBJECT replies: {err:?}");
        assert!(s.is_closed());
        server.abort();

        // 2. Clean session where server emits a mismatched PID 11 before PID 22: only PID 22 is accepted.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        for p in [11i64, 22] {
                            let body = encode_app_object_reply(ObjectRef { pid: p, id: p as u64 * 10, is_app: true });
                            let msg = dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if send(&mut w, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let s2 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let got = s2.app_object_within(22, Duration::from_secs(1)).await.unwrap();
        assert_eq!(got, ObjectRef { pid: 22, id: 220, is_app: true });
        server2.abort();
    }

    /// P2 regression: on a clean (untainted) session, an explicit empty/null `APP_OBJECT` reply with `error == 0`
    /// must return `AxError::Protocol` immediately instead of stalling for the full 2 s `REQUEST_TIMEOUT`.
    #[tokio::test]
    async fn empty_app_object_reply_returns_protocol_error_immediately() {
        use plist::{Dictionary, Uid};
        let encode_null_app_object = || {
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(2)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(0i64.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(0)));
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert(
                "$objects".into(),
                Value::Array(vec![Value::String("$null".into()), Value::Dictionary(resp), Value::Dictionary(cls_resp)]),
            );
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        };

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = encode_null_app_object();
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let t0 = Instant::now();
        let err = s.app_object_within(99, Duration::from_secs(2)).await.unwrap_err();
        let elapsed = t0.elapsed();
        assert!(matches!(err, AxError::Protocol(ref m) if m.contains("99")), "expected Protocol error, got {err:?}");
        assert!(elapsed < Duration::from_millis(300), "empty APP_OBJECT reply stalled for {elapsed:?}");
        assert!(!s.is_closed(), "clean protocol error must keep session open");
        server.abort();
    }

    /// P3 regression: when `APP_OBJECT` for PID 99 returns a non-zero translator error code (e.g. `error = 7`),
    /// `app_object_within` must preserve both the target PID (`99`) and the original error code (`7`) in the returned
    /// `AxError::Protocol` message.
    #[tokio::test]
    async fn nonzero_app_object_error_includes_target_pid_and_error_code() {
        use plist::{Dictionary, Uid};
        let encode_err_app_object = |code: i64| {
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(2)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(code.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(0)));
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert(
                "$objects".into(),
                Value::Array(vec![Value::String("$null".into()), Value::Dictionary(resp), Value::Dictionary(cls_resp)]),
            );
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        };

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = encode_err_app_object(7);
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s.app_object_within(99, Duration::from_secs(2)).await.unwrap_err();
        match err {
            AxError::Protocol(msg) => {
                assert!(msg.contains("99"), "error must mention target PID 99: {msg}");
                assert!(msg.contains("error 7"), "error must preserve original code 7: {msg}");
            }
            other => panic!("expected AxError::Protocol, got {other:?}"),
        }
        server.abort();
    }

    #[test]
    fn extract_keyboard_keys_finds_space_and_submit_across_layouts() {
        let key = |id: &str, label: &str, uils: &[&str]| Element {
            xc_type: 20,
            identifier: id.into(),
            label: label.into(),
            user_input_labels: uils.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        };
        // Safari URL bar has `.` between `space` and `Go`, followed by non-Key buttons
        let els = vec![
            key("emoji", "表情符号", &["表情符号"]),
            key("space", "空格键", &["space"]),
            key("", ".", &["."]),
            key("Go", "前往", &["前往"]),
            Element { xc_type: 9, identifier: "dictation".into(), label: "听写".into(), ..Default::default() },
        ];
        let kb = extract_keyboard_keys(&els);
        assert_eq!(kb.space, Some(KeyboardKey { label: "空格键".into(), user_input_labels: vec!["space".into()] }));
        assert_eq!(kb.submit, Some(KeyboardKey { label: "前往".into(), user_input_labels: vec!["前往".into()] }));

        // Pinyin marked state: space label switches to 选定, Search switches to 确认
        let marked = vec![key("space", "选定", &["空格键"]), key("Search", "确认", &["确认"])];
        let kb = extract_keyboard_keys(&marked);
        assert_eq!(kb.space.as_ref().map(|k| k.label.as_str()), Some("选定"));
        assert_eq!(kb.submit.as_ref().map(|k| k.label.as_str()), Some("确认"));

        // No space key
        assert_eq!(extract_keyboard_keys(&[key("Search", "搜索", &[])]), KeyboardKeys::default());
    }

    #[tokio::test]
    async fn timeout_detail_reports_all_four_request_phases_without_screen_text() {
        assert_eq!(TimeoutOp::from_request_type(request::APP_OBJECT).to_string(), "app_object");
        assert_eq!(TimeoutOp::from_request_type(request::ATTRIBUTE).to_string(), "attribute");
        assert_eq!(TimeoutOp::from_request_type(request::FRONTMOST_APP).to_string(), "frontmost_app");
        assert_eq!(TimeoutOp::from_request_type(request::ATTRIBUTES).to_string(), "attributes");
        assert_eq!(TimeoutOp::from_request_type(request::TREE_DUMP).to_string(), "tree_dump");
        assert_eq!(TimeoutOp::from_request_type(99).to_string(), "request(99)");

        // 1. Lock phase & Budget phase on an idle connected session.
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        {
            let _held = s.requests.lock().await;
            let err = s.frontmost_app_within(Duration::from_millis(60)).await.unwrap_err();
            match err {
                AxError::Timeout(d) => {
                    assert_eq!(d.op, TimeoutOp::FrontmostApp);
                    assert_eq!(d.phase, TimeoutPhase::Lock);
                    assert_eq!(d.budget, Duration::from_millis(60));
                    assert!(d.waited >= Duration::from_millis(45), "{d:?}");
                    assert_eq!(d.skipped_replies, 0);
                    assert!(d.since_last_frame.is_some(), "{d:?}");
                    let text = d.to_string();
                    assert!(text.contains("frontmost_app [phase=lock,"), "{text}");
                    assert!(!text.contains("skipped="), "{text}");
                    assert!(!text.contains("last_frame=none"), "{text}");
                }
                other => panic!("expected Lock Timeout, got {other:?}"),
            }
        }
        let err = s.frontmost_app_within(Duration::ZERO).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::FrontmostApp);
                assert_eq!(d.phase, TimeoutPhase::Budget);
                assert_eq!(d.budget, Duration::ZERO);
                assert_eq!(d.skipped_replies, 0);
                assert!(d.to_string().contains("frontmost_app [phase=budget,"), "{d}");
            }
            other => panic!("expected Budget Timeout, got {other:?}"),
        }

        // 2. Write phase: backpressured stream with budget < WRITE_TIMEOUT must still return Io(TimedOut)
        //    (never AxError::Timeout) and abandon the half-written session.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            // Stop reading while keeping the peer handle open so the 64-byte duplex stalls the next write.
            let _ = park_rx.await;
        });
        let stalled = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = stalled.frontmost_app_within(Duration::from_millis(80)).await.unwrap_err();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                let msg = io.to_string();
                assert!(msg.contains("writing frontmost_app [phase=write,"), "{msg}");
                assert!(msg.contains("waited="), "{msg}");
                assert!(msg.contains("session="), "{msg}");
                assert!(msg.contains("last_frame="), "{msg}");
            }
            other => panic!("expected write-stalled Io(TimedOut), got {other:?}"),
        }
        assert!(stalled.is_closed(), "stalled write must abandon the session");
        drop(park_tx);
        server.abort();

        // 3. Reply phase: counts skipped non-matching replies and never leaks screen text from skipped payloads.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        for id in [1u64, 2] {
                            let body = archive::encode_attr_response(
                                ObjectRef { pid: 10, id, is_app: false },
                                0,
                                Some("SECRET_SCREEN_TEXT_42"),
                                &[],
                            );
                            let msg = dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            let _ = send(&mut w, &msg).await;
                        }
                    }
                    _ => {}
                }
            }
        });
        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        // Wait briefly after handshake so incoming stray replies in `read_loop` demonstrably advance `last_frame`.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let err = s.frontmost_app_within(Duration::from_millis(120)).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::FrontmostApp);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.budget, Duration::from_millis(120));
                assert!(d.waited >= Duration::from_millis(90), "{d:?}");
                assert_eq!(d.skipped_replies, 2);
                assert!(d.session_age >= d.waited + Duration::from_millis(45), "{d:?}");
                let since_last = d.since_last_frame.expect("stray replies must update last_frame");
                assert!(
                    since_last + Duration::from_millis(30) < d.session_age,
                    "read_loop must advance last_frame after connect: {d:?}"
                );
                let text = d.to_string();
                assert!(text.contains("frontmost_app [phase=reply,"), "{text}");
                assert!(text.contains("skipped=2"), "{text}");
                assert!(!text.contains("SECRET_SCREEN_TEXT_42"), "must never log screen text: {text}");
            }
            other => panic!("expected Reply Timeout, got {other:?}"),
        }
        assert!(!s.is_closed(), "clean write + reply timeout keeps session open");
        server.abort();
    }

    #[tokio::test]
    async fn connect_timeout_reports_handshake_phase_and_last_frame() {
        // 1. Silent peer: handshake writes fit in 1 MiB duplex and time out waiting for deviceAPIVersion reply.
        let (ours, _theirs) = tokio::io::duplex(1 << 20);
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected handshake timeout"),
            Err(e) => e,
        };
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::DeviceApiVersion);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.since_last_frame, None);
                let text = d.to_string();
                assert!(text.contains("deviceAPIVersion [phase=reply,"), "{text}");
                assert!(text.contains("last_frame=none"), "{text}");
            }
            other => panic!("expected DeviceApiVersion Reply Timeout, got {other:?}"),
        }

        // 2. Peer sends hostAPIVersion (updating last_frame) then never replies to deviceAPIVersion.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            if dtx::read_frame(&mut r).await.is_ok() {
                let ask = dtx::invocation(50, "hostAPIVersion", Vec::new(), true);
                let _ = send(&mut w, &ask).await;
                let _ = dtx::read_frame(&mut r).await;
                std::future::pending::<()>().await;
            }
        });
        let err = match Session::connect(ours, Duration::from_millis(120)).await {
            Ok(_) => panic!("expected handshake timeout after hostAPIVersion"),
            Err(e) => e,
        };
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::DeviceApiVersion);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert!(d.since_last_frame.is_some(), "{d:?}");
                assert!(!d.to_string().contains("last_frame=none"), "{d}");
            }
            other => panic!("expected DeviceApiVersion Reply Timeout, got {other:?}"),
        }
        server.abort();

        // 3. Backpressured peer during handshake: write stall returns Io(TimedOut), not AxError::Timeout.
        let (ours, _theirs) = tokio::io::duplex(64);
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected handshake write stall"),
            Err(e) => e,
        };
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                assert!(io.to_string().contains("writing deviceAPIVersion [phase=write,"), "{io}");
            }
            other => panic!("expected handshake write-stalled Io(TimedOut), got {other:?}"),
        }

        // 4. Peer answers `deviceAPIVersion` and then stops reading so the final `clientNeedsAccessibility:` write
        //    stalls: `Session::connect` must bound that final write to `wait` and return `Io(TimedOut)` promptly.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                if f.selector().as_deref() == Some("deviceAPIVersion") {
                    let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    break;
                }
            }
            let _ = park_rx.await;
        });
        let t0 = Instant::now();
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected clientNeedsAccessibility write stall"),
            Err(e) => e,
        };
        let elapsed = t0.elapsed();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                let msg = io.to_string();
                assert!(msg.contains("writing deviceAPIVersion [phase=write,"), "{msg}");
                assert!(
                    !msg.contains("last_frame=none"),
                    "deviceAPIVersion reply must be recorded before stall: {msg}"
                );
            }
            other => panic!("expected clientNeedsAccessibility write-stalled Io(TimedOut), got {other:?}"),
        }
        assert!(elapsed < Duration::from_millis(350), "final handshake write overran 80ms budget: {elapsed:?}");
        drop(park_tx);
        server.abort();
    }

    #[tokio::test]
    async fn walk_write_stall_and_attributes_reply_timeout_classify_correctly() {
        let obj = |id: u64| ObjectRef { pid: 10, id, is_app: id == 1 };

        // 1. Empty walk stalled in write with budget < WRITE_TIMEOUT must return Io(TimedOut),
        //    NOT Ok(([], Some(WalkCutoff::Timeout))) which would misclassify as nothing_read / axauditd stuck.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            let _ = park_rx.await;
        });
        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s.walk_report(obj(1), 400, Duration::from_millis(80), 0).await.unwrap_err();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                assert!(io.to_string().contains("writing attributes [phase=write,"), "{io}");
            }
            other => panic!("expected empty walk write stall to return Io(TimedOut), got {other:?}"),
        }
        assert!(s.is_closed(), "stalled write must abandon the session");
        drop(park_tx);
        server.abort();

        // 2. Non-empty walk (root already parsed) stalled on child batch write with budget < WRITE_TIMEOUT
        //    preserves partial elements with WalkCutoff::Timeout and abandons the half-written session.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx2, park_rx2) = tokio::sync::oneshot::channel::<()>();
        let server2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = archive::encode_attr_response(obj(1), 0, Some("root"), &[obj(2), obj(3)]);
                        let msg = dtx::invocation(
                            100,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        let _ = send(&mut w, &msg).await;
                        break;
                    }
                    _ => {}
                }
            }
            let _ = park_rx2.await;
        });
        let s2 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let (els, cutoff) = s2.walk_report(obj(1), 400, Duration::from_millis(120), 0).await.unwrap();
        assert_eq!(els.len(), 1, "root element must be preserved on partial walk write timeout");
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(s2.is_closed(), "aborted child batch write must abandon the session");
        drop(park_tx2);
        server2.abort();

        // 3. Attributes batch reply timeout (budget > REQUEST_TIMEOUT): reports TimeoutOp::Attributes + Reply + skipped.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server3 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        // Send one non-matching APP_OBJECT reply, then leave ATTRIBUTES unanswered.
                        let stray = encode_app_object_reply(obj(1));
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&stray)],
                            false,
                        );
                        next_id += 1;
                        let _ = send(&mut w, &msg).await;
                    }
                    _ => {}
                }
            }
        });
        let s3 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s3.walk_report(obj(1), 400, REQUEST_TIMEOUT + Duration::from_millis(600), 0).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::Attributes);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.skipped_replies, 1);
                assert!(d.waited >= REQUEST_TIMEOUT - Duration::from_millis(50), "{d:?}");
                assert!(d.since_last_frame.is_some(), "{d:?}");
                let text = d.to_string();
                assert!(text.contains("attributes [phase=reply,"), "{text}");
                assert!(text.contains("skipped=1"), "{text}");
            }
            other => panic!("expected Attributes Reply Timeout, got {other:?}"),
        }
        assert!(s3.is_closed(), "batch attributes reply timeout must abandon the session");
        server3.abort();
    }

    /// Encodes a test binary (`bplist00`) `NSKeyedArchiver` plist.
    fn encode_test_archive(objects: Vec<Value>) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut all = vec![Value::String("$null".into())];
        all.extend(objects);
        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));
        let mut d = Dictionary::new();
        d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        d.insert("$version".into(), Value::Integer(100_000u64.into()));
        d.insert("$top".into(), Value::Dictionary(top));
        d.insert("$objects".into(), Value::Array(all));
        let mut out = Vec::new();
        Value::Dictionary(d).to_writer_binary(&mut out).unwrap();
        out
    }

    /// Encodes an XML plist archive whose `$top.root` holds `inner` directly (accepted by `archive::decode`,
    /// rejected by the `bplist00`-only top-level probe to exercise the outer fallback path).
    fn encode_xml_data_wrapper(inner: &[u8]) -> Vec<u8> {
        use plist::Dictionary;
        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Data(inner.to_vec()));
        let mut d = Dictionary::new();
        d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        d.insert("$version".into(), Value::Integer(100_000u64.into()));
        d.insert("$top".into(), Value::Dictionary(top));
        d.insert("$objects".into(), Value::Array(vec![Value::String("$null".into())]));
        let mut out = Vec::new();
        Value::Dictionary(d).to_writer_xml(&mut out).unwrap();
        out
    }

    fn test_class(name: &str) -> Value {
        let mut d = plist::Dictionary::new();
        d.insert("$classname".into(), Value::String(name.into()));
        Value::Dictionary(d)
    }

    /// Encodes a `FRONTMOST_APP` / `APP_OBJECT` `AXPTranslatorResponse` (with optional extra key to exercise fallback).
    fn encode_object_reply(request_type: Value, obj: ObjectRef, extra_key: Option<&str>) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        resp.insert("associatedRequestType".into(), request_type);
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(3)));
        if let Some(k) = extra_key {
            resp.insert(k.into(), Value::String("x".into()));
        }

        let mut app = Dictionary::new();
        app.insert("$class".into(), Value::Uid(Uid::new(4)));
        app.insert("pid".into(), Value::Integer(obj.pid.into()));
        app.insert("objectID".into(), Value::Integer(obj.id.into()));
        app.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));

        encode_test_archive(vec![
            Value::Dictionary(resp),
            test_class("AXPTranslatorResponse"),
            Value::Dictionary(app),
            test_class("AXPTranslationObject"),
        ])
    }

    /// Encodes an `AXPTranslatorResponse` that answers `request_type` with the phone's error `code` and no result.
    fn encode_error_reply(request_type: i64, code: i64) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        resp.insert("associatedRequestType".into(), Value::Integer(request_type.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(code.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(0)));
        encode_test_archive(vec![Value::Dictionary(resp), test_class("AXPTranslatorResponse")])
    }

    /// Encodes a valid `TREE_DUMP` (`associatedRequestType == 11`) push with a real `treeDump` payload.
    fn encode_tree_dump_push(app: ObjectRef, label: &str, dump_type: &str, extra_key: Option<&str>) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        // Object UIDs (1-based after $null at 0):
        // 1: outer AXPTranslatorResponse (type 11)
        // 2: class AXPTranslatorResponse
        // 3: resultData NSDictionary { "treeDump": 6, "treeDumpType": 7 }
        // 4: class NSDictionary
        // 5: "treeDump"
        // 6: NSArray [8, 9]
        // 7: dump_type string
        // 8: inner response (type 4, resultData = 11)
        // 9: inner response (type 5, associatedTranslationObject = 11, resultData = 14)
        // 10: class NSArray
        // 11: app AXPTranslationObject
        // 12: class AXPTranslationObject
        // 13: "treeDumpType"
        // 14: attrs NSDictionary { LABEL: label }
        // 15: LABEL int
        // 16: label string
        let mut outer = Dictionary::new();
        outer.insert("$class".into(), Value::Uid(Uid::new(2)));
        outer.insert("associatedRequestType".into(), Value::Integer(request::TREE_DUMP.into()));
        outer.insert("notification".into(), Value::Integer(0i64.into()));
        outer.insert("error".into(), Value::Integer(0i64.into()));
        outer.insert("resultData".into(), Value::Uid(Uid::new(3)));
        if let Some(k) = extra_key {
            outer.insert(k.into(), Value::String("x".into()));
        }

        let mut result_dict = Dictionary::new();
        result_dict.insert("$class".into(), Value::Uid(Uid::new(4)));
        result_dict.insert("NS.keys".into(), Value::Array(vec![Value::Uid(Uid::new(5)), Value::Uid(Uid::new(13))]));
        result_dict.insert("NS.objects".into(), Value::Array(vec![Value::Uid(Uid::new(6)), Value::Uid(Uid::new(7))]));

        let mut dump_arr = Dictionary::new();
        dump_arr.insert("$class".into(), Value::Uid(Uid::new(10)));
        dump_arr.insert("NS.objects".into(), Value::Array(vec![Value::Uid(Uid::new(8)), Value::Uid(Uid::new(9))]));

        let mut inner4 = Dictionary::new();
        inner4.insert("$class".into(), Value::Uid(Uid::new(2)));
        inner4.insert("associatedRequestType".into(), Value::Integer(request::FRONTMOST_APP.into()));
        inner4.insert("resultData".into(), Value::Uid(Uid::new(11)));

        let mut inner5 = Dictionary::new();
        inner5.insert("$class".into(), Value::Uid(Uid::new(2)));
        inner5.insert("associatedRequestType".into(), Value::Integer(request::ATTRIBUTES.into()));
        inner5.insert("associatedTranslationObject".into(), Value::Uid(Uid::new(11)));
        inner5.insert("resultData".into(), Value::Uid(Uid::new(14)));

        let mut app_obj = Dictionary::new();
        app_obj.insert("$class".into(), Value::Uid(Uid::new(12)));
        app_obj.insert("pid".into(), Value::Integer(app.pid.into()));
        app_obj.insert("objectID".into(), Value::Integer(app.id.into()));
        app_obj.insert("isApplicationElement".into(), Value::Boolean(app.is_app));

        let mut attrs_dict = Dictionary::new();
        attrs_dict.insert("$class".into(), Value::Uid(Uid::new(4)));
        attrs_dict.insert("NS.keys".into(), Value::Array(vec![Value::Uid(Uid::new(15))]));
        attrs_dict.insert("NS.objects".into(), Value::Array(vec![Value::Uid(Uid::new(16))]));

        encode_test_archive(vec![
            Value::Dictionary(outer),
            test_class("AXPTranslatorResponse"),
            Value::Dictionary(result_dict),
            test_class("NSDictionary"),
            Value::String("treeDump".into()),
            Value::Dictionary(dump_arr),
            Value::String(dump_type.into()),
            Value::Dictionary(inner4),
            Value::Dictionary(inner5),
            test_class("NSArray"),
            Value::Dictionary(app_obj),
            test_class("AXPTranslationObject"),
            Value::String("treeDumpType".into()),
            Value::Dictionary(attrs_dict),
            Value::Integer((attr::LABEL as i64).into()),
            Value::String(label.into()),
        ])
    }

    /// Encodes a `TREE_DUMP` (`associatedRequestType == 11`) or notification push whose `resultData` is a 2^60 DAG
    /// explosion bomb (refused by `archive::decode`, untouched by `archive::probe_response_header`).
    fn encode_bomb_push(request_type: i64, notification: i64) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        const LEVELS: u64 = 60;
        let arr_class_uid = 2 + LEVELS + 1;
        let resp_class_uid = 2 + LEVELS + 2;
        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(resp_class_uid)));
        resp.insert("associatedRequestType".into(), Value::Integer(request_type.into()));
        resp.insert("notification".into(), Value::Integer(notification.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

        let mut objects = vec![Value::Dictionary(resp)];
        for i in 0..LEVELS {
            let next = 2 + i + 1;
            let mut arr = Dictionary::new();
            arr.insert("$class".into(), Value::Uid(Uid::new(arr_class_uid)));
            arr.insert("NS.objects".into(), Value::Array(vec![Value::Uid(Uid::new(next)), Value::Uid(Uid::new(next))]));
            objects.push(Value::Dictionary(arr));
        }
        objects.push(Value::String("leaf".into()));
        objects.push(test_class("NSArray"));
        objects.push(test_class("AXPTranslatorResponse"));
        encode_test_archive(objects)
    }

    /// A hit test names no element (the phone refuses one named by process alone), sends the point as an NSValue
    /// and the display only when one is given, and takes the phone's error for "nothing there": the session stays
    /// usable.
    #[tokio::test]
    async fn a_hit_test_names_no_element_and_takes_the_phones_error_for_nothing_there() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (asked_tx, mut asked) = mpsc::unbounded_channel::<Obj>();
        let on_top = ObjectRef { pid: 51, id: 4242, is_app: false };
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        // the first point has an element on it, the second gets the phone's error
                        let body = if next_id == 100 {
                            encode_object_reply(Value::Integer(request::HIT_TEST.into()), on_top, None)
                        } else {
                            encode_error_reply(request::HIT_TEST, 8)
                        };
                        let _ = asked_tx.send(req);
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert_eq!(s.element_at_within(44.0, 48.5, Some(2), Duration::from_secs(2)).await.unwrap(), Some(on_top));
        let req = asked.recv().await.unwrap();
        assert_eq!(req.field("requestType"), Some(&Obj::Int(request::HIT_TEST.into())));
        assert_eq!(req.field("translation"), Some(&Obj::Null));
        let params = req.field("parameters").unwrap();
        assert_eq!(params.field("point"), Some(&Obj::Point(44.0, 48.5)));
        assert_eq!(params.field("displayId"), Some(&Obj::Int(2)));

        assert_eq!(s.element_at_within(300.0, 500.0, None, Duration::from_secs(2)).await.unwrap(), None);
        let req = asked.recv().await.unwrap();
        assert_eq!(req.field("parameters").and_then(|p| p.field("displayId")), None);
        assert!(!s.is_closed(), "the phone's error to one point must leave the session usable");
        server.abort();
    }

    #[tokio::test]
    async fn idle_tree_dump_is_acknowledged_and_skipped_without_decoding() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<dtx::Frame>();
        let target_app = ObjectRef { pid: 51, id: 101, is_app: true };
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut ack_tx = Some(ack_tx);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                if f.msg_type == dtx::MSG_ACK && f.identifier == 700 {
                    if let Some(tx) = ack_tx.take() {
                        let _ = tx.send(f);
                    }
                    continue;
                }
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => {
                        // Immediately push a TREE_DUMP with `expects_reply = true` while the host is idle.
                        let dump = encode_tree_dump_push(target_app, "Settings", "AXPTreeDumpTypeAdditionalData", None);
                        let push = dtx::invocation(
                            700,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&dump)],
                            true,
                        );
                        if send(&mut w, &push).await.is_err() {
                            return;
                        }
                    }
                    Some("processDataFromHost:") => {
                        let reply_body =
                            encode_object_reply(Value::Integer(request::FRONTMOST_APP.into()), target_app, None);
                        let msg = dtx::invocation(
                            701,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&reply_body)],
                            false,
                        );
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(2), ack_rx)
            .await
            .expect("idle treeDump with expects_reply=true must still receive DTX ACK")
            .unwrap();
        assert_eq!((ack.identifier, ack.conversation, ack.channel, ack.msg_type), (700, 1, 0, dtx::MSG_ACK));

        // Wait briefly for `read_loop` to record the idle skip after sending the ACK.
        tokio::time::timeout(Duration::from_secs(1), async {
            while s.test_stats.idle_skips.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("idle treeDump must be skipped");
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 0, "idle push must not trigger archive::decode");
        assert_eq!(s.test_stats.tree_dumps_built.load(Ordering::Relaxed), 0, "idle push must not run tree::from_dump");

        // Session stays completely healthy for real requests.
        assert_eq!(s.frontmost_app_within(Duration::from_secs(2)).await.unwrap(), target_app);
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn waiter_active_probe_skips_tree_dump_and_notification_pushes_without_full_decode() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let target_app = ObjectRef { pid: 61, id: 201, is_app: true };
        let (acks_tx, acks_rx) = tokio::sync::oneshot::channel::<Vec<u32>>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut acks_tx = Some(acks_tx);
            let mut got_acks = Vec::new();
            while let Ok(f) = dtx::read_frame(&mut r).await {
                if f.msg_type == dtx::MSG_ACK {
                    got_acks.push(f.identifier);
                    if got_acks.len() == 2 {
                        // Only send the real FRONTMOST_APP reply after BOTH unsolicited pushes were ACKed!
                        let reply_body =
                            encode_object_reply(Value::Integer(request::FRONTMOST_APP.into()), target_app, None);
                        let msg = dtx::invocation(
                            803,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&reply_body)],
                            false,
                        );
                        let _ = send(&mut w, &msg).await;
                        if let Some(tx) = acks_tx.take() {
                            let _ = tx.send(std::mem::take(&mut got_acks));
                        }
                    }
                    continue;
                }
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        // Host has waiter=Some now. Send a TREE_DUMP (type 11) bomb AND a notification (notif=9) bomb,
                        // both requiring DTX ACKs, before answering the actual request.
                        let tree_bomb = encode_bomb_push(request::TREE_DUMP, 0);
                        assert!(archive::decode(&tree_bomb).is_err(), "fixture must blow up full decode");
                        let m1 = dtx::invocation(
                            801,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&tree_bomb)],
                            true,
                        );
                        let notif_bomb = encode_bomb_push(0, 9);
                        assert!(archive::decode(&notif_bomb).is_err(), "fixture must blow up full decode");
                        let m2 = dtx::invocation(
                            802,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&notif_bomb)],
                            true,
                        );
                        if send(&mut w, &m1).await.is_err() || send(&mut w, &m2).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let got = s.frontmost_app_within(Duration::from_secs(2)).await.unwrap();
        assert_eq!(got, target_app);

        let acks = tokio::time::timeout(Duration::from_secs(2), acks_rx)
            .await
            .expect("both probed pushes with expects_reply=true must receive DTX ACKs")
            .unwrap();
        assert_eq!(acks, vec![801, 802]);
        assert_eq!(s.test_stats.probe_skips.load(Ordering::Relaxed), 2);
        assert_eq!(s.test_stats.probe_fallbacks.load(Ordering::Relaxed), 0);
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 1, "only the real reply may be fully decoded");
        assert_eq!(s.test_stats.tree_dumps_built.load(Ordering::Relaxed), 0);
        server.abort();
    }

    /// Verifies that any top-level probe failure while `waiter = Some` (XML outer plist, UTF-16 dict key in inner
    /// `bplist00`, `Real`-encoded `associatedRequestType`, or non-probeable `treeDump` push) cleanly falls back to
    /// full `archive::decode`, keeps DTX ACKs intact, skips `tree::from_dump` when unsubscribed, and delivers real
    /// replies to the waiter.
    #[tokio::test]
    async fn probe_failure_falls_back_to_full_decode_for_waiter() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let app_a = ObjectRef { pid: 77, id: 1, is_app: true };
        let app_b = ObjectRef { pid: 88, id: 2, is_app: true };
        let app_c = ObjectRef { pid: 99, id: 3, is_app: true };
        let app_d = ObjectRef { pid: 111, id: 4, is_app: true };
        let (dump_ack_tx, dump_ack_rx) = tokio::sync::oneshot::channel::<u32>();

        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut req_no = 0u32;
            let mut dump_ack_tx = Some(dump_ack_tx);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                if f.msg_type == dtx::MSG_ACK && f.identifier == 904 {
                    // Send real FRONTMOST_APP reply after the fallback treeDump push was ACKed.
                    let real_reply = encode_object_reply(Value::Integer(request::FRONTMOST_APP.into()), app_d, None);
                    let msg = dtx::invocation(
                        905,
                        "processDataFromRemoteDevice:",
                        vec![archive::encode_data(&real_reply)],
                        false,
                    );
                    let _ = send(&mut w, &msg).await;
                    if let Some(tx) = dump_ack_tx.take() {
                        let _ = tx.send(f.identifier);
                    }
                    continue;
                }
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        req_no += 1;
                        let msg = match req_no {
                            // 1. XML outer NSData wrapper -> probe_root_data returns None -> falls back to full decode.
                            1 => {
                                let inner =
                                    encode_object_reply(Value::Integer(request::FRONTMOST_APP.into()), app_a, None);
                                let outer_xml = encode_xml_data_wrapper(&inner);
                                assert_eq!(archive::probe_root_data(&outer_xml), None);
                                dtx::invocation(901, "processDataFromRemoteDevice:", vec![outer_xml], false)
                            }
                            // 2. bplist00 outer + inner with UTF-16 dict key -> probe_response_header returns None.
                            2 => {
                                let inner_utf16 = encode_object_reply(
                                    Value::Integer(request::APP_OBJECT.into()),
                                    app_b,
                                    Some("备注"),
                                );
                                assert_eq!(archive::probe_response_header(&inner_utf16), None);
                                dtx::invocation(
                                    902,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&inner_utf16)],
                                    false,
                                )
                            }
                            // 3. bplist00 outer + bplist00 inner with Real(4.0) associatedRequestType -> probe returns None.
                            3 => {
                                let inner_real =
                                    encode_object_reply(Value::Real(request::FRONTMOST_APP as f64), app_c, None);
                                assert_eq!(archive::probe_response_header(&inner_real), None);
                                dtx::invocation(
                                    903,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&inner_real)],
                                    false,
                                )
                            }
                            // 4. bplist00 outer + non-probeable treeDump push (UTF-16 key, expects_reply=true) before real reply.
                            4 => {
                                let dump_fallback = encode_tree_dump_push(
                                    app_d,
                                    "SpringBoard",
                                    "AXPTreeDumpTypeAdditionalData",
                                    Some("备注"),
                                );
                                assert_eq!(archive::probe_response_header(&dump_fallback), None);
                                dtx::invocation(
                                    904,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&dump_fallback)],
                                    true,
                                )
                            }
                            _ => continue,
                        };
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert_eq!(s.frontmost_app_within(Duration::from_secs(2)).await.unwrap(), app_a);
        assert_eq!(s.app_object_within(88, Duration::from_secs(2)).await.unwrap(), app_b);
        assert_eq!(s.frontmost_app_within(Duration::from_secs(2)).await.unwrap(), app_c);
        assert_eq!(s.frontmost_app_within(Duration::from_secs(2)).await.unwrap(), app_d);
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), dump_ack_rx).await.unwrap().unwrap(), 904);

        assert_eq!(s.test_stats.probe_fallbacks.load(Ordering::Relaxed), 4);
        assert_eq!(s.test_stats.probe_skips.load(Ordering::Relaxed), 0);
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 5);
        assert_eq!(
            s.test_stats.tree_dumps_built.load(Ordering::Relaxed),
            0,
            "fallback treeDump without push subscribers must still skip tree::from_dump"
        );
        server.abort();
    }

    #[cfg(feature = "debug-cmds")]
    #[tokio::test]
    async fn wait_push_decodes_tree_dump_only_while_subscribed_and_exits_on_close() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let app = ObjectRef { pid: 120, id: 1, is_app: true };
        let (stage_tx, mut stage_rx) = mpsc::unbounded_channel::<u8>();
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<u32>();

        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            // Complete handshake first.
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            let read_ack = tokio::spawn(async move {
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    if f.msg_type == dtx::MSG_ACK {
                        let _ = ack_tx.send(f.identifier);
                    }
                }
            });
            while let Some(stage) = stage_rx.recv().await {
                match stage {
                    1 => {
                        // Send initial dump followed by complete additional dump while wait_push is active.
                        let d1 = encode_tree_dump_push(app, "Initial", "AXPTreeDumpTypeInitialDump", None);
                        let m1 = dtx::invocation(
                            1001,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&d1)],
                            true,
                        );
                        let _ = send(&mut w, &m1).await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let d2 = encode_tree_dump_push(app, "Ready", "AXPTreeDumpTypeAdditionalData", None);
                        let m2 = dtx::invocation(
                            1002,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&d2)],
                            true,
                        );
                        let _ = send(&mut w, &m2).await;
                    }
                    2 => {
                        // Send another dump after wait_push dropped its subscriber.
                        let d3 = encode_tree_dump_push(app, "Ignored", "AXPTreeDumpTypeAdditionalData", None);
                        let m3 = dtx::invocation(
                            1003,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&d3)],
                            true,
                        );
                        let _ = send(&mut w, &m3).await;
                    }
                    3 => {
                        // Close the stream while a second wait_push is awaiting.
                        read_ack.abort();
                        drop(w);
                        return;
                    }
                    _ => {}
                }
            }
            read_ack.abort();
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let since = Instant::now();
        let wait_fut = s.wait_push(since, Duration::from_secs(2));
        let trigger = async {
            // Wait until wait_push has subscribed on `s.pushes`.
            tokio::time::timeout(Duration::from_secs(1), async {
                while s.pushes.upgrade().is_none_or(|tx| tx.receiver_count() == 0) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("wait_push must subscribe to pushes");
            stage_tx.send(1).unwrap();
        };
        let (pushed, ()) = tokio::join!(wait_fut, trigger);
        let pushed = pushed.expect("subscribed wait_push must receive decoded treeDump");
        assert!(!pushed.tree.initial, "wait_push should prefer complete additional dump over initial dump");
        assert_eq!(pushed.tree.elements[0].label, "Ready");
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), ack_rx.recv()).await.unwrap(), Some(1001));
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), ack_rx.recv()).await.unwrap(), Some(1002));
        assert_eq!(s.test_stats.tree_dumps_built.load(Ordering::Relaxed), 2);
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 2);

        // Once wait_push returned, receiver_count must drop back to 0 so further pushes are skipped cleanly.
        assert_eq!(s.pushes.upgrade().unwrap().receiver_count(), 0);
        stage_tx.send(2).unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), ack_rx.recv()).await.unwrap(), Some(1003));
        tokio::time::timeout(Duration::from_secs(1), async {
            while s.test_stats.idle_skips.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unsubscribed push must hit idle_skips");
        assert_eq!(s.test_stats.tree_dumps_built.load(Ordering::Relaxed), 2);
        assert_eq!(s.test_stats.full_decodes.load(Ordering::Relaxed), 2);

        // Closing the stream while wait_push is awaiting must wake it immediately (not wait out the 5s timeout).
        let t0 = Instant::now();
        let wait_close = s.wait_push(Instant::now(), Duration::from_secs(5));
        let trigger_close = async {
            tokio::time::timeout(Duration::from_secs(1), async {
                while s.pushes.upgrade().is_none_or(|tx| tx.receiver_count() == 0) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            stage_tx.send(3).unwrap();
        };
        let (closed_res, ()) = tokio::join!(wait_close, trigger_close);
        assert!(closed_res.is_none());
        assert!(t0.elapsed() < Duration::from_secs(2), "wait_push hung on close: {:?}", t0.elapsed());
        server.abort();
    }

    #[tokio::test]
    async fn malformed_dtx_frames_close_read_loop_promptly_without_panicking_or_hanging() {
        let make_raw = |frag_id: u16, frag_count: u16, body: &[u8]| {
            let mut buf = Vec::with_capacity(32 + body.len());
            buf.extend_from_slice(&0x1F3D_5B79u32.to_le_bytes());
            buf.extend_from_slice(&32u32.to_le_bytes());
            buf.extend_from_slice(&frag_id.to_le_bytes());
            buf.extend_from_slice(&frag_count.to_le_bytes());
            buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
            buf.extend_from_slice(&99u32.to_le_bytes()); // identifier
            buf.extend_from_slice(&0u32.to_le_bytes()); // conversation
            buf.extend_from_slice(&0i32.to_le_bytes()); // channel
            buf.extend_from_slice(&0u32.to_le_bytes()); // expects_reply
            buf.extend_from_slice(body);
            buf
        };
        let make_ph = |aux_len: u32, total_len: u32| {
            let mut h = [0u8; 16];
            h[0] = dtx::MSG_INVOCATION;
            h[4..8].copy_from_slice(&aux_len.to_le_bytes());
            h[8..12].copy_from_slice(&total_len.to_le_bytes());
            h
        };
        let valid_ph = make_ph(0, 0);
        let mut total_lt_aux = make_ph(8, 4).to_vec();
        total_lt_aux.resize(24, 0);
        let total_exceeds = make_ph(0, 64).to_vec();

        let cases: &[(&str, Vec<u8>)] = &[
            ("short_payload_header", make_raw(0, 1, &[0u8; 4])),
            ("total_length_lt_aux_length", make_raw(0, 1, &total_lt_aux)),
            ("total_length_exceeds_body", make_raw(0, 1, &total_exceeds)),
            ("fragment_count_zero", make_raw(0, 0, &valid_ph)),
            ("fragment_id_eq_count", make_raw(1, 1, &valid_ph)),
            ("fragment_id_gt_count", make_raw(2, 1, &valid_ph)),
        ];

        for (label, malformed) in cases {
            let malformed = malformed.clone();
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            let server = tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(theirs);
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    match f.selector().as_deref() {
                        Some("deviceAPIVersion") => {
                            let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                        }
                        Some("clientNeedsAccessibility:") => break,
                        _ => {}
                    }
                }
                // Wait for the client's first request, then answer with the malformed DTX frame
                // while keeping the socket open so the read loop can only exit by rejecting the frame.
                let _ = dtx::read_frame(&mut r).await;
                let _ = send(&mut w, &malformed).await;
                std::future::pending::<()>().await;
            });

            let s = tokio::time::timeout(Duration::from_secs(2), Session::connect(ours, Duration::from_secs(2)))
                .await
                .expect("handshake timed out")
                .expect("handshake failed");
            let res = tokio::time::timeout(Duration::from_secs(2), s.frontmost_app_within(Duration::from_secs(5)))
                .await
                .unwrap_or_else(|_| panic!("{label}: read_loop hung instead of closing on malformed frame"));
            assert!(
                matches!(res, Err(AxError::Closed)),
                "{label}: expected AxError::Closed when read_loop rejects malformed frame, got {res:?}"
            );
            assert!(s.is_closed(), "{label}: session must report is_closed() after rejecting malformed frame");
            server.abort();
        }
    }

    #[tokio::test]
    async fn with_request_timeout_controls_single_requests_and_walk_batch_reply() {
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(4));

        // 1. Custom timeout governs `frontmost_app_within` even when caller passes a larger budget,
        //    and `Duration::ZERO` is ignored.
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let custom = Duration::from_millis(120);
        let s = phone(rx).await.with_request_timeout(custom).with_request_timeout(Duration::ZERO);
        assert_eq!(s.request_timeout(), custom);

        let t0 = Instant::now();
        let err = s.frontmost_app_within(Duration::from_secs(5)).await.unwrap_err();
        let elapsed = t0.elapsed();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::FrontmostApp);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.budget, custom);
            }
            other => panic!("expected FrontmostApp reply timeout, got {other:?}"),
        }
        assert!(elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(1), "{elapsed:?}");

        // 2. Custom timeout also governs `walk_report` per-batch reply timeout (reporting Attributes Timeout,
        //    not empty WalkCutoff::Timeout, when walk budget exceeds custom timeout).
        let obj = ObjectRef { pid: 10, id: 1, is_app: true };
        let (_keep2, rx2) = tokio::sync::oneshot::channel();
        let s2 = phone(rx2).await.with_request_timeout(custom);
        let t1 = Instant::now();
        let err2 = s2.walk_report(obj, 400, Duration::from_secs(2), 0).await.unwrap_err();
        let elapsed2 = t1.elapsed();
        match err2 {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::Attributes);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.budget, custom + Duration::from_millis(20));
            }
            other => panic!("expected Attributes reply timeout, got {other:?}"),
        }
        assert!(elapsed2 >= Duration::from_millis(120) && elapsed2 < Duration::from_secs(1), "{elapsed2:?}");
    }

    #[tokio::test]
    async fn push_attr_request_matches_generic_dtx_invocation_byte_for_byte() {
        const SENTINEL_COLLIDING: [i64; 2] = [-0x517C_C1B7_2722_0A95, 8];
        let attr_sets: &[&[i64]] =
            &[&attr::WALK, &attr::OVERLAY, &attr::TYPING_FIELD, &attr::KEYBOARD_KEY, &SENTINEL_COLLIDING];
        let pids = [0i64, -1, 39, i64::MIN, i64::MAX];
        let ids = [0u64, 1, i64::MAX as u64, (i64::MAX as u64) + 1, u64::MAX];
        let msg_ids = [0u32, 4, u32::MAX];

        let mut batched = Vec::new();
        let mut expected_count = 0usize;
        for &attrs in attr_sets {
            let params = [("attributes", Param::Ints(attrs.to_vec()))];
            for &pid in &pids {
                for &oid in &ids {
                    for is_app in [false, true] {
                        let o = ObjectRef { pid, id: oid, is_app };
                        let msg_id = msg_ids[expected_count % msg_ids.len()];
                        let expected = dtx::invocation(
                            msg_id,
                            "processDataFromHost:",
                            vec![archive::encode_data(&archive::encode_request(
                                request::ATTRIBUTES,
                                0,
                                Some(o),
                                &params,
                                CLIENT_TYPE,
                            ))],
                            false,
                        );
                        let mut got = Vec::new();
                        push_attr_request(&mut got, msg_id, o, attrs);
                        assert_eq!(
                            got, expected,
                            "push_attr_request must match generic dtx::invocation byte-for-byte for {o:?} attrs={attrs:?}"
                        );
                        if expected_count < 16 {
                            push_attr_request(&mut batched, msg_id, o, attrs);
                        }
                        expected_count += 1;
                    }
                }
            }
        }

        // Verify batched frames decode back cleanly in order.
        let mut cursor = &batched[..];
        for i in 0..16 {
            let frame = dtx::read_frame(&mut cursor).await.unwrap();
            assert_eq!(frame.identifier, msg_ids[i % msg_ids.len()]);
            assert_eq!(frame.selector().as_deref(), Some("processDataFromHost:"));
            assert_eq!(frame.aux.len(), 1);
            let Obj::Data(inner) = archive::decode(&frame.aux[0]).unwrap() else {
                panic!("aux[0] must decode to Obj::Data");
            };
            let decoded = archive::decode(&inner).unwrap();
            assert_eq!(decoded.class(), Some("AXPTranslatorRequest"));
            assert_eq!(decoded.field("requestType"), Some(&Obj::Int(i128::from(request::ATTRIBUTES))));
        }
        assert!(cursor.is_empty());
    }

    #[test]
    fn response_from_obj_moves_result_data_without_cloning() {
        // Non-object or non-AXPTranslatorResponse classes return None.
        assert!(Response::from_obj(Obj::Null).is_none());
        assert!(Response::from_obj(Obj::Dict(Vec::new())).is_none());
        assert!(Response::from_obj(Obj::Object { class: "SomeOtherClass".into(), fields: Vec::new() }).is_none());

        // Missing fields default to 0 / None / Obj::Null.
        let empty = Response::from_obj(Obj::Object { class: "AXPTranslatorResponse".into(), fields: Vec::new() })
            .expect("empty AXPTranslatorResponse must parse");
        assert_eq!((empty.request_type, empty.notification, empty.error), (0, 0, 0));
        assert_eq!(empty.object, None);
        assert_eq!(empty.result, Obj::Null);

        // Duplicate keys preserve first-wins semantics even when the first duplicate has an invalid type.
        let valid_trans = Obj::Object {
            class: "AXPTranslationObject".into(),
            fields: vec![
                ("pid".into(), Obj::Int(42)),
                ("objectID".into(), Obj::Int(99)),
                ("isApplicationElement".into(), Obj::Bool(true)),
            ],
        };
        let dup = Response::from_obj(Obj::Object {
            class: "AXPTranslatorResponse".into(),
            fields: vec![
                ("associatedRequestType".into(), Obj::Str("not-an-int".into())),
                ("associatedRequestType".into(), Obj::Int(request::ATTRIBUTES as i128)),
                ("notification".into(), Obj::Int(7)),
                ("notification".into(), Obj::Int(99)),
                ("error".into(), Obj::Int(3)),
                ("error".into(), Obj::Int(0)),
                ("associatedTranslationObject".into(), Obj::Null),
                ("associatedTranslationObject".into(), valid_trans),
                ("resultData".into(), Obj::Str("first".into())),
                ("resultData".into(), Obj::Str("second".into())),
            ],
        })
        .unwrap();
        assert_eq!(dup.request_type, 0, "first associatedRequestType (non-int) must win");
        assert_eq!(dup.notification, 7);
        assert_eq!(dup.error, 3);
        assert_eq!(dup.object, None, "first associatedTranslationObject (Null) must win");
        assert_eq!(dup.result, Obj::Str("first".into()));

        // Moving `resultData` preserves exact heap buffer pointers for Data, Str, and Array (zero cloning).
        let payload_bytes = vec![0x5Au8; 4096];
        let data_ptr = payload_bytes.as_ptr();
        let data_resp = Response::from_obj(Obj::Object {
            class: "AXPTranslatorResponse".into(),
            fields: vec![
                ("associatedRequestType".into(), Obj::Int(request::ATTRIBUTES as i128)),
                ("resultData".into(), Obj::Data(payload_bytes)),
            ],
        })
        .unwrap();
        let Obj::Data(moved_bytes) = data_resp.result else { panic!("expected Obj::Data") };
        assert_eq!(moved_bytes.as_ptr(), data_ptr, "Obj::Data buffer must be moved, not cloned");

        let payload_str = String::from("zero-copy-label-payload");
        let str_ptr = payload_str.as_ptr();
        let str_resp = Response::from_obj(Obj::Object {
            class: "AXPTranslatorResponse".into(),
            fields: vec![("resultData".into(), Obj::Str(payload_str))],
        })
        .unwrap();
        let Obj::Str(moved_str) = str_resp.result else { panic!("expected Obj::Str") };
        assert_eq!(moved_str.as_ptr(), str_ptr, "Obj::Str buffer must be moved, not cloned");

        let payload_arr = vec![Obj::Int(1), Obj::Int(2), Obj::Int(3)];
        let arr_ptr = payload_arr.as_ptr();
        let arr_resp = Response::from_obj(Obj::Object {
            class: "AXPTranslatorResponse".into(),
            fields: vec![("resultData".into(), Obj::Array(payload_arr))],
        })
        .unwrap();
        let Obj::Array(moved_arr) = arr_resp.result else { panic!("expected Obj::Array") };
        assert_eq!(moved_arr.as_ptr(), arr_ptr, "Obj::Array buffer must be moved, not cloned");
    }

    #[tokio::test]
    async fn request_within_with_attributes_param_preserves_custom_request_type_on_wire() {
        const CUSTOM_REQUEST_TYPE: i64 = 99;
        let target = ObjectRef { pid: 42, id: 777, is_app: false };
        let attrs = vec![attr::CHILDREN as i64, attr::FRAME as i64];

        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (wire_tx, wire_rx) = tokio::sync::oneshot::channel::<(u32, Vec<u8>)>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut wire_tx = Some(wire_tx);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let aux0 = f.aux.first().cloned().unwrap_or_default();
                        if let Some(tx) = wire_tx.take() {
                            let _ = tx.send((f.identifier, aux0));
                        }
                        let resp_body = encode_object_reply(Value::Integer(CUSTOM_REQUEST_TYPE.into()), target, None);
                        let msg = dtx::invocation(
                            200,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&resp_body)],
                            false,
                        );
                        let _ = send(&mut w, &msg).await;
                    }
                    _ => {}
                }
            }
        });

        let session = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let params = [("attributes", Param::Ints(attrs.clone()))];
        let resp =
            session.request_within(CUSTOM_REQUEST_TYPE, Some(target), &params, Duration::from_secs(2)).await.unwrap();
        assert_eq!(resp.request_type, CUSTOM_REQUEST_TYPE);

        let (sent_id, sent_aux) = wire_rx.await.unwrap();
        let expected_aux =
            archive::encode_data(&archive::encode_request(CUSTOM_REQUEST_TYPE, 0, Some(target), &params, CLIENT_TYPE));
        assert_eq!(
            sent_aux, expected_aux,
            "request_matching_within must preserve caller request_type in combined outer template (msg id={sent_id})"
        );
        let Obj::Data(inner) = archive::decode(&sent_aux).unwrap() else {
            panic!("aux[0] must decode to Obj::Data");
        };
        let decoded = archive::decode(&inner).unwrap();
        assert_eq!(decoded.field("requestType"), Some(&Obj::Int(i128::from(CUSTOM_REQUEST_TYPE))));
        server.abort();
    }

    fn encode_custom_attr_response(
        object: ObjectRef,
        label: Option<&str>,
        xc_type: Option<i64>,
        traits: Option<u64>,
        raw_value: Option<&str>,
        children: &[ObjectRef],
        nav_order: &[ObjectRef],
    ) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut objects: Vec<Value> = Vec::new();
        let mut push = |v: Value| -> Uid {
            objects.push(v);
            Uid::new(objects.len() as u64)
        };
        let trans_cls = push(test_class("AXPTranslationObject"));
        let resp_cls = push(test_class("AXPTranslatorResponse"));
        let dict_cls = push(test_class("NSDictionary"));
        let arr_cls = push(test_class("NSArray"));

        let encode_obj = |o: ObjectRef, objs: &mut Vec<Value>| -> Uid {
            objs.push(Value::Integer(o.id.into()));
            let id_uid = Uid::new(objs.len() as u64);
            let mut t = Dictionary::new();
            t.insert("$class".into(), Value::Uid(trans_cls));
            t.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
            t.insert("objectID".into(), Value::Uid(id_uid));
            t.insert("pid".into(), Value::Integer(o.pid.into()));
            objs.push(Value::Dictionary(t));
            Uid::new(objs.len() as u64)
        };

        let assoc = encode_obj(object, &mut objects);
        let mut keys = Vec::new();
        let mut vals = Vec::new();

        let add_kv = |k: i128, v: Value, keys: &mut Vec<Value>, vals: &mut Vec<Value>, objs: &mut Vec<Value>| {
            objs.push(Value::Integer((k as i64).into()));
            keys.push(Value::Uid(Uid::new(objs.len() as u64)));
            objs.push(v);
            vals.push(Value::Uid(Uid::new(objs.len() as u64)));
        };

        if let Some(l) = label {
            add_kv(attr::LABEL, Value::String(l.into()), &mut keys, &mut vals, &mut objects);
        }
        if let Some(t) = xc_type {
            add_kv(attr::AUTOMATION_TYPE, Value::Integer(t.into()), &mut keys, &mut vals, &mut objects);
        }
        if let Some(tr) = traits {
            add_kv(attr::TRAITS, Value::Integer((tr as i64).into()), &mut keys, &mut vals, &mut objects);
        }
        if let Some(rv) = raw_value {
            add_kv(attr::RAW_VALUE, Value::String(rv.into()), &mut keys, &mut vals, &mut objects);
        }
        if !children.is_empty() {
            let kids: Vec<Value> = children.iter().map(|c| Value::Uid(encode_obj(*c, &mut objects))).collect();
            let mut arr = Dictionary::new();
            arr.insert("$class".into(), Value::Uid(arr_cls));
            arr.insert("NS.objects".into(), Value::Array(kids));
            add_kv(attr::CHILDREN, Value::Dictionary(arr), &mut keys, &mut vals, &mut objects);
        }
        if !nav_order.is_empty() {
            let kids: Vec<Value> = nav_order.iter().map(|c| Value::Uid(encode_obj(*c, &mut objects))).collect();
            let mut arr = Dictionary::new();
            arr.insert("$class".into(), Value::Uid(arr_cls));
            arr.insert("NS.objects".into(), Value::Array(kids));
            add_kv(attr::NAVIGATION_ORDER, Value::Dictionary(arr), &mut keys, &mut vals, &mut objects);
        }

        let mut dict = Dictionary::new();
        dict.insert("$class".into(), Value::Uid(dict_cls));
        dict.insert("NS.keys".into(), Value::Array(keys));
        dict.insert("NS.objects".into(), Value::Array(vals));
        objects.push(Value::Dictionary(dict));
        let dict_uid = Uid::new(objects.len() as u64);

        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(resp_cls));
        resp.insert("associatedRequestType".into(), Value::Integer(request::ATTRIBUTES.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("associatedTranslationObject".into(), Value::Uid(assoc));
        resp.insert("resultData".into(), Value::Uid(dict_uid));
        objects.insert(0, Value::Dictionary(resp));
        // Shift every UID in objects[1..] by +1 since resp was inserted at index 0 (UID 1).
        fn shift_uids(v: &mut Value) {
            match v {
                Value::Uid(u) if u.get() > 0 => *u = Uid::new(u.get() + 1),
                Value::Array(a) => a.iter_mut().for_each(shift_uids),
                Value::Dictionary(d) => d.values_mut().for_each(shift_uids),
                _ => {}
            }
        }
        for obj in &mut objects {
            shift_uids(obj);
        }
        encode_test_archive(objects)
    }

    #[tokio::test]
    async fn walk_falls_back_to_navigation_order_only_when_children_empty() {
        type RecordedQueries = Vec<(u64, Vec<i64>)>;
        let obj = |id, is_app| ObjectRef { pid: 55, id, is_app };
        let queries: Arc<Mutex<RecordedQueries>> = Arc::default();
        let queries_srv = queries.clone();

        // Root(1) exposes children ONLY via NAVIGATION_ORDER -> [WebView(2)];
        // WebView(2) exposes children ONLY via NAVIGATION_ORDER -> [Button(3)];
        // Button(3) is a disabled+selected leaf returning RAW_VALUE="42" and empty CHILDREN (must NOT trigger fallback).
        let s = tree_phone(move |o, attrs| {
            queries_srv.lock().unwrap().push((o.id, attrs.clone()));
            let wants_nav = attrs.contains(&(attr::NAVIGATION_ORDER as i64));
            match o.id {
                1 => {
                    let nav = if wants_nav { vec![obj(2, false)] } else { vec![] };
                    vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[], &nav)]
                }
                2 => {
                    let nav = if wants_nav { vec![obj(3, false)] } else { vec![] };
                    vec![encode_custom_attr_response(o, Some("Web"), Some(58), Some(0), None, &[], &nav)]
                }
                3 => vec![encode_custom_attr_response(
                    o,
                    Some("Submit"),
                    Some(9),
                    Some(tree::trait_bit::BUTTON | tree::trait_bit::NOT_ENABLED | tree::trait_bit::SELECTED),
                    Some("42"),
                    &[],
                    &[],
                )],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;

        let (els, cutoff) = s.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["App", "Web", "Submit"]);
        assert_eq!(els[1].parent, Some(0));
        assert_eq!(els[2].parent, Some(1));
        assert!(!els[2].enabled, "NOT_ENABLED trait bit must derive enabled=false");
        assert!(els[2].selected, "SELECTED trait bit must derive selected=true");
        assert_eq!(els[2].value, "42", "RAW_VALUE must populate Element::value");

        let recorded = queries.lock().unwrap().clone();
        // Root(1) and WebView(2) each had 1 WALK query + 1 NAV_ORDER_FALLBACK query; leaf Button(3) had ONLY 1 WALK query.
        let nav_ids: Vec<u64> =
            recorded.iter().filter(|(_, a)| a.as_slice() == NAV_ORDER_FALLBACK).map(|(id, _)| *id).collect();
        assert_eq!(nav_ids, vec![1, 2], "fallback must fire only on root/WebView containers, never on leaf Button(3)");

        // Single-element query (`limit == 1`, as used by `ax_element`) must NEVER issue a NAVIGATION_ORDER fallback.
        queries.lock().unwrap().clear();
        let (single, _) = s.walk_report(obj(1, true), 1, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(queries.lock().unwrap().len(), 1, "limit=1 must stay strictly 1 RTT without fallback");
    }

    #[tokio::test]
    async fn walk_pipeline_caps_in_flight_requests_at_batch() {
        const { assert!(BATCH <= 12) };
        let obj = |id| ObjectRef { pid: 66, id, is_app: id == 1 };
        let children: Vec<ObjectRef> = (2..=41).map(obj).collect();
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let max_srv = max_in_flight.clone();

        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            let mut buffered: Vec<ObjectRef> = Vec::new();
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::ATTRIBUTES as i128) {
                            continue;
                        }
                        let Some(o) = req.field("translation").and_then(tree::object_ref) else { continue };
                        if o.id == 1 {
                            let body = archive::encode_attr_response(o, 0, Some("root"), &children);
                            let msg = dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if send(&mut w, &msg).await.is_err() {
                                return;
                            }
                        } else {
                            buffered.push(o);
                            max_srv.fetch_max(buffered.len(), Ordering::SeqCst);
                            // Reply only once a full window (or the tail) has accumulated so we measure peak window size.
                            if buffered.len() >= BATCH || o.id == 41 {
                                for pending_o in buffered.drain(..) {
                                    let body = archive::encode_attr_response(
                                        pending_o,
                                        0,
                                        Some(&format!("c{}", pending_o.id)),
                                        &[],
                                    );
                                    let msg = dtx::invocation(
                                        next_id,
                                        "processDataFromRemoteDevice:",
                                        vec![archive::encode_data(&body)],
                                        false,
                                    );
                                    next_id += 1;
                                    if send(&mut w, &msg).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let (els, cutoff) = s.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        assert_eq!(els.len(), 41);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), BATCH);
        server.abort();
    }

    #[tokio::test]
    async fn walk_nav_fallback_covers_remote_host_and_rechecks_missing_children() {
        type RecordedQueries = Vec<(u64, Vec<i64>)>;
        let obj = |id, is_app| ObjectRef { pid: 71, id, is_app };

        // 1. Transient missing child under a REMOTE_HOST parent that discovered children via NAV_ORDER_FALLBACK:
        //    recheck must request RECHECK_CHILDREN_AND_NAV and report complete walk (cutoff == None).
        let queries: Arc<Mutex<RecordedQueries>> = Arc::default();
        let queries_srv = queries.clone();
        let mut host_nav_reads = 0usize;
        let transient = tree_phone(move |o, attrs| {
            queries_srv.lock().unwrap().push((o.id, attrs.clone()));
            let wants_nav = attrs.contains(&(attr::NAVIGATION_ORDER as i64));
            match o.id {
                1 => vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[obj(2, false)], &[])],
                2 => {
                    let nav = if wants_nav {
                        host_nav_reads += 1;
                        if host_nav_reads == 1 { vec![obj(3, false), obj(4, false)] } else { vec![obj(3, false)] }
                    } else {
                        vec![]
                    };
                    vec![encode_custom_attr_response(
                        o,
                        Some("Host"),
                        Some(1),
                        Some(tree::trait_bit::REMOTE_HOST),
                        None,
                        &[],
                        &nav,
                    )]
                }
                3 => vec![encode_custom_attr_response(o, Some("Alive"), Some(9), Some(1), None, &[], &[])],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;
        let (els, cutoff) = transient.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["App", "Host", "Alive"]);
        let host_queries: Vec<Vec<i64>> =
            queries.lock().unwrap().iter().filter(|(id, _)| *id == 2).map(|(_, a)| a.clone()).collect();
        assert_eq!(
            host_queries,
            vec![attr::WALK.to_vec(), NAV_ORDER_FALLBACK.to_vec(), RECHECK_CHILDREN_AND_NAV.to_vec()]
        );

        // 2. Persistent unreadable child still listed in REMOTE_HOST's NAVIGATION_ORDER on recheck -> Unreadable.
        let persistent = tree_phone(move |o, attrs| {
            let wants_nav = attrs.contains(&(attr::NAVIGATION_ORDER as i64));
            match o.id {
                1 => vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[obj(2, false)], &[])],
                2 => {
                    let nav = if wants_nav { vec![obj(3, false), obj(4, false)] } else { vec![] };
                    vec![encode_custom_attr_response(
                        o,
                        Some("Host"),
                        Some(1),
                        Some(tree::trait_bit::REMOTE_HOST),
                        None,
                        &[],
                        &nav,
                    )]
                }
                3 => vec![encode_custom_attr_response(o, Some("Alive"), Some(9), Some(1), None, &[], &[])],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;
        let (els, cutoff) = persistent.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
        assert_eq!(els.len(), 3);
    }

    #[tokio::test]
    async fn walk_nav_fallback_reports_element_limit_accurately_when_limit_reached_on_container() {
        let obj = |id, is_app| ObjectRef { pid: 72, id, is_app };

        // Limit=2 hits exactly on WebView(2) whose CHILDREN=[] and NAVIGATION_ORDER=[Button(3), Button(4)]:
        // must probe fallback and report ElementLimit rather than falsely claiming cutoff == None.
        let non_empty_web = tree_phone(move |o, attrs| {
            let wants_nav = attrs.contains(&(attr::NAVIGATION_ORDER as i64));
            match o.id {
                1 => vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[obj(2, false)], &[])],
                2 => {
                    let nav = if wants_nav { vec![obj(3, false), obj(4, false)] } else { vec![] };
                    vec![encode_custom_attr_response(o, Some("Web"), Some(58), Some(0), None, &[], &nav)]
                }
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;
        let (els, cutoff) = non_empty_web.walk_report(obj(1, true), 2, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(els.len(), 2);
        assert_eq!(cutoff, Some(WalkCutoff::ElementLimit));

        // Same limit=2 when WebView(2) is genuinely empty in NAVIGATION_ORDER too -> cutoff == None.
        let empty_web = tree_phone(move |o, _| match o.id {
            1 => vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[obj(2, false)], &[])],
            2 => vec![encode_custom_attr_response(o, Some("Web"), Some(58), Some(0), None, &[], &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = empty_web.walk_report(obj(1, true), 2, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(els.len(), 2);
        assert_eq!(cutoff, None);
    }

    #[tokio::test]
    async fn walk_nav_fallback_propagates_errors_and_honors_budget_timeout() {
        let obj = |id, is_app| ObjectRef { pid: 73, id, is_app };

        // 1. Root NAV_ORDER_FALLBACK error -> WalkCutoff::Unreadable (never silently swallowed).
        let bad_root_fb = tree_phone(move |o, attrs| {
            if attrs.as_slice() == NAV_ORDER_FALLBACK {
                vec![archive::encode_attr_response(o, -25204, None, &[])]
            } else {
                vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[], &[])]
            }
        })
        .await;
        let (els, cutoff) = bad_root_fb.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(els.len(), 1);
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));

        // 2. Child WebView NAV_ORDER_FALLBACK error while still listed by root -> WalkCutoff::Unreadable.
        let bad_child_fb = tree_phone(move |o, attrs| match o.id {
            1 => vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[obj(2, false)], &[])],
            2 if attrs.as_slice() == NAV_ORDER_FALLBACK => vec![archive::encode_attr_response(o, -25204, None, &[])],
            2 => vec![encode_custom_attr_response(o, Some("Web"), Some(58), Some(0), None, &[], &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = bad_child_fb.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(els.len(), 2);
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));

        // 3. Child WebView vanished between WALK and NAV_ORDER_FALLBACK (root recheck no longer lists it) -> cutoff == None.
        let mut root_reads = 0usize;
        let vanished_child_fb = tree_phone(move |o, attrs| match o.id {
            1 => {
                root_reads += 1;
                let kids = if root_reads == 1 { vec![obj(2, false)] } else { vec![] };
                vec![encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &kids, &[])]
            }
            2 if attrs.as_slice() == NAV_ORDER_FALLBACK => vec![archive::encode_attr_response(o, -25202, None, &[])],
            2 => vec![encode_custom_attr_response(o, Some("Web"), Some(58), Some(0), None, &[], &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = vanished_child_fb.walk_report(obj(1, true), 50, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        // the recheck confirmed the WebView is gone: it must not stay in the tree as a stale element
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].label, "App");

        // 4. Slow NAV_ORDER_FALLBACK exceeding walk budget -> WalkCutoff::Timeout and session abandoned.
        let mut root_calls = 0usize;
        let slow_fb = slow_tree_phone(move |o| {
            root_calls += 1;
            if root_calls == 1 {
                (Duration::ZERO, encode_custom_attr_response(o, Some("App"), Some(2), Some(0), None, &[], &[]))
            } else {
                (
                    Duration::from_millis(300),
                    encode_custom_attr_response(o, None, None, None, None, &[], &[obj(2, false)]),
                )
            }
        })
        .await;
        let (els, cutoff) = slow_fb.walk_report(obj(1, true), 50, Duration::from_millis(90), 0).await.unwrap();
        assert_eq!(els.len(), 1);
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(slow_fb.is_closed(), "timed-out nav fallback must abandon session");
    }

    #[tokio::test]
    async fn perform_action_press_succeeds_and_non_zero_error_keeps_session_alive() {
        let target_ok = ObjectRef { pid: 99, id: 1001, is_app: false };
        let target_fail = ObjectRef { pid: 99, id: 1002, is_app: false };
        let target_false = ObjectRef { pid: 99, id: 1003, is_app: false };
        let seen = Arc::new(Mutex::new(Vec::<(i64, i64, Option<ObjectRef>)>::new()));
        let seen_srv = seen.clone();

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 200u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(raw)) = f.first_arg() else { continue };
                        let req = archive::decode(&raw).unwrap();
                        let req_type = req.field("requestType").and_then(Obj::as_int).unwrap_or(0) as i64;
                        let action_type = req.field("actionType").and_then(Obj::as_int).unwrap_or(0) as i64;
                        let obj = req.field("translation").and_then(tree::object_ref);
                        seen_srv.lock().unwrap().push((req_type, action_type, obj));
                        if req_type == request::ACTION {
                            let (err_code, result_bool) = match obj.map(|o| o.id) {
                                Some(1001) => (0i64, Some(true)),
                                Some(1002) => (-25206i64, None),
                                Some(1003) => (0i64, Some(false)),
                                _ => (-1i64, None),
                            };
                            let mut wr = plist::Dictionary::new();
                            let mut objects = vec![Value::String("$null".into())];
                            let res_uid = match result_bool {
                                Some(b) => {
                                    let idx = objects.len() as u64;
                                    objects.push(Value::Boolean(b));
                                    plist::Uid::new(idx)
                                }
                                None => plist::Uid::new(0),
                            };
                            let obj_uid = if let Some(o) = obj {
                                let id_idx = objects.len() as u64;
                                objects.push(Value::Integer(o.id.into()));
                                let cls_idx = objects.len() as u64;
                                let mut cls = plist::Dictionary::new();
                                cls.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
                                objects.push(Value::Dictionary(cls));
                                let tr_idx = objects.len() as u64;
                                let mut tr = plist::Dictionary::new();
                                tr.insert("$class".into(), Value::Uid(plist::Uid::new(cls_idx)));
                                tr.insert("pid".into(), Value::Integer(o.pid.into()));
                                tr.insert("objectID".into(), Value::Uid(plist::Uid::new(id_idx)));
                                tr.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
                                objects.push(Value::Dictionary(tr));
                                plist::Uid::new(tr_idx)
                            } else {
                                plist::Uid::new(0)
                            };
                            let resp_cls_idx = objects.len() as u64;
                            let mut rcls = plist::Dictionary::new();
                            rcls.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
                            objects.push(Value::Dictionary(rcls));
                            let root_idx = objects.len() as u64;
                            let mut resp = plist::Dictionary::new();
                            resp.insert("$class".into(), Value::Uid(plist::Uid::new(resp_cls_idx)));
                            resp.insert("associatedRequestType".into(), Value::Integer(request::ACTION.into()));
                            resp.insert("notification".into(), Value::Integer(0.into()));
                            resp.insert("error".into(), Value::Integer(err_code.into()));
                            resp.insert("associatedTranslationObject".into(), Value::Uid(obj_uid));
                            resp.insert("resultData".into(), Value::Uid(res_uid));
                            objects.push(Value::Dictionary(resp));
                            let mut top = plist::Dictionary::new();
                            top.insert("root".into(), Value::Uid(plist::Uid::new(root_idx)));
                            wr.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
                            wr.insert("$objects".into(), Value::Array(objects));
                            wr.insert("$top".into(), Value::Dictionary(top));
                            let mut payload = Vec::new();
                            Value::Dictionary(wr).to_writer_binary(&mut payload).unwrap();
                            let body = archive::encode_data(&payload);
                            next_id += 1;
                            let msg = dtx::invocation(next_id, "processDataFromRemoteDevice:", vec![body], false);
                            let _ = send(&mut w, &msg).await;
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert_eq!(TimeoutOp::from_request_type(request::ACTION), TimeoutOp::Action);
        assert_eq!(TimeoutOp::Action.to_string(), "action");

        // 1. Successful press returns Ok(()) and encodes requestType=7, actionType=5.
        session.press(target_ok).await.unwrap();
        assert!(!session.is_closed());

        // 2. Non-zero device error returns ActionFailed { action: 5, code: -25206 } without closing session.
        let err = session.press(target_fail).await.unwrap_err();
        assert!(matches!(err, AxError::ActionFailed { action: action::PRESS, code: -25206 }), "{err:?}");
        assert!(!session.is_closed(), "ActionFailed must not close or abandon the AX session");

        // 3. Explicit Bool(false) result returns ActionFailed without closing session.
        let err_false = session.press(target_false).await.unwrap_err();
        assert!(matches!(err_false, AxError::ActionFailed { action: action::PRESS, code: -1 }), "{err_false:?}");
        assert!(!session.is_closed());

        // 4. Subsequent press on the same session still succeeds cleanly.
        session.press(target_ok).await.unwrap();
        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (request::ACTION, action::PRESS, Some(target_ok)),
                (request::ACTION, action::PRESS, Some(target_fail)),
                (request::ACTION, action::PRESS, Some(target_false)),
                (request::ACTION, action::PRESS, Some(target_ok)),
            ]
        );
    }
}
