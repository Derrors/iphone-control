use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// Opaque authenticated caller identity attached to HTTP `/mcp` request extensions by the host server
/// (e.g. `ictl-viewer` injects a domain-separated SHA-256 fingerprint of the verified login token).
/// Keeps `ictl-mcp` completely decoupled from auth storage, token secrets, and daemon/device crates.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Principal(pub String);

/// Response header advertised on non-task HTTP `/mcp` replies when server-side per-principal device memory
/// ([`http_service_with_state`]) is active, allowing `iphone-control mcp --url` to distinguish guarded servers
/// from older pre-guard viewers after an HTTP 404 session rebuild.
pub const SESSION_GUARD_HEADER: &str = "x-iphone-control-session-guard";

/// Response header advertised on HTTP `/mcp` replies confirming the viewer honors [`protocol::CONTROL_MODE_HEADER`]
/// (`2E`), allowing `iphone-control mcp --url --mode <non-drive>` to fail closed against pre-2E viewers.
pub const MODE_GUARD_HEADER: &str = "x-iphone-control-mode-guard";

tokio::task_local! {
    static CALL_CONTROL_MODE: protocol::ControlMode;
}

/// Maximum per-principal device entries retained in memory and persisted to disk.
const MAX_PRINCIPAL_DEVICES: usize = 256;

struct Target {
    udid: String,
    endpoint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredDevice {
    udid: String,
    label: String,
    updated: u64,
}

#[derive(Debug)]
struct PrincipalDevices {
    state: Mutex<PrincipalMap>,
    io_lock: Mutex<()>,
    path: Option<PathBuf>,
    #[cfg(test)]
    persist_count: AtomicU64,
}

#[derive(Debug, Default)]
struct PrincipalMap {
    entries: HashMap<String, StoredDevice>,
    clock: u64,
}

impl PrincipalDevices {
    fn load(path: Option<PathBuf>) -> Self {
        let mut state = PrincipalMap::default();
        if let Some(p) = &path
            && let Ok(bytes) = std::fs::read(p)
            && let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(&bytes)
        {
            let mut loaded: Vec<(String, StoredDevice)> = root
                .into_iter()
                .filter_map(|(k, v)| {
                    let udid = v.get("udid")?.as_str()?.trim();
                    let label = v.get("label")?.as_str()?.trim();
                    if k.is_empty() || udid.is_empty() {
                        return None;
                    }
                    let updated = v.get("updated").and_then(Value::as_u64).unwrap_or(0);
                    Some((
                        k,
                        StoredDevice {
                            udid: udid.to_owned(),
                            label: if label.is_empty() { udid.to_owned() } else { label.to_owned() },
                            updated,
                        },
                    ))
                })
                .collect();
            if loaded.len() > MAX_PRINCIPAL_DEVICES {
                loaded.sort_by_key(|a| std::cmp::Reverse(a.1.updated));
                loaded.truncate(MAX_PRINCIPAL_DEVICES);
            }
            for (k, dev) in loaded {
                state.clock = state.clock.max(dev.updated);
                state.entries.insert(k, dev);
            }
        }
        Self {
            state: Mutex::new(state),
            io_lock: Mutex::new(()),
            path,
            #[cfg(test)]
            persist_count: AtomicU64::new(0),
        }
    }

    fn get(&self, principal: &str) -> Option<BoundDevice> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.entries.get(principal).map(|d| BoundDevice { udid: d.udid.clone(), label: d.label.clone() })
    }

    fn set(&self, principal: &str, dev: &BoundDevice) {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.entries.get(principal).is_some_and(|cur| cur.udid == dev.udid && cur.label == dev.label) {
                false
            } else {
                if !guard.entries.contains_key(principal)
                    && guard.entries.len() >= MAX_PRINCIPAL_DEVICES
                    && let Some(oldest_key) =
                        guard.entries.iter().min_by_key(|(_, v)| v.updated).map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&oldest_key);
                }
                guard.clock = guard.clock.saturating_add(1);
                let updated = guard.clock;
                guard.entries.insert(
                    principal.to_owned(),
                    StoredDevice { udid: dev.udid.clone(), label: dev.label.clone(), updated },
                );
                true
            }
        };
        if changed {
            self.persist();
        }
    }

    fn clear(&self, principal: &str) {
        let removed = self.state.lock().unwrap_or_else(|p| p.into_inner()).entries.remove(principal).is_some();
        if removed {
            self.persist();
        }
    }

    fn retain(&self, active: &HashSet<String>) {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let before = guard.entries.len();
            guard.entries.retain(|k, _| active.contains(k));
            guard.entries.len() != before
        };
        if changed {
            self.persist();
        }
    }

    fn persist(&self) {
        let Some(path) = &self.path else { return };
        let _io = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let payload = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let mut root = Map::with_capacity(guard.entries.len());
            for (k, v) in &guard.entries {
                root.insert(k.clone(), json!({ "udid": v.udid, "label": v.label, "updated": v.updated }));
            }
            let mut bytes = match serde_json::to_vec_pretty(&Value::Object(root)) {
                Ok(b) => b,
                Err(_) => return,
            };
            bytes.push(b'\n');
            bytes
        };
        #[cfg(test)]
        self.persist_count.fetch_add(1, Ordering::SeqCst);
        let _ = ictl_fs::write_atomic_path(path, &payload, 0o600);
    }
}

/// Handle to the HTTP `/mcp` per-principal device store ([`http_service_with_state`]), allowing the host server
/// to prune orphaned entries when login tokens are rotated or removed.
#[derive(Debug, Clone)]
pub struct PrincipalStore(Arc<PrincipalDevices>);

impl PrincipalStore {
    /// Drops any stored principal whose identifier is not in `active` and persists the cleanup if anything changed.
    pub fn retain(&self, active: &HashSet<String>) {
        self.0.retain(active);
    }
}

#[derive(Debug, Clone)]
pub struct McpServer {
    pub socket: PathBuf,
    /// This process works for a task (`IPHONE_CONTROL_TASK_TOKEN`, see [`task`]); over HTTP a request may instead
    /// carry a task's token in [`protocol::TASK_TOKEN_HEADER`] (`request_token`)
    pub task: bool,
    /// Held for the length of each tool call ([`serve_stdio`]); `None` where the process holds one of its own
    pub lease: Option<Lease>,
    /// The last device this MCP session observed or acted on; cleared by an explicit `iphone_select_device`.
    /// Prevents blind taps/swipes/inputs from landing on a different phone after an external device switch.
    session_device: Arc<Mutex<DeviceBinding>>,
    /// Shared per-principal device store for HTTP `/mcp` sessions; `None` over stdio.
    principal_devices: Option<Arc<PrincipalDevices>>,
    /// Authenticated principal captured for this HTTP session (non-task calls only).
    principal: Arc<Mutex<Option<String>>>,
    /// Progressive safety control mode configured for this MCP server (`--mode` / `IPHONE_CONTROL_MODE`).
    control_mode: protocol::ControlMode,
    /// Test-only override for `IPHONE_CONTROL_DEV_TOOLS` so tests can exercise dev tools without racing on process env.
    #[cfg(test)]
    dev_tools_override: Option<bool>,
}

impl McpServer {
    pub fn new(socket: PathBuf, task: bool, lease: Option<Lease>) -> Self {
        Self::new_with_mode(socket, task, lease, protocol::ControlMode::Drive)
    }

    pub fn new_with_mode(
        socket: PathBuf,
        task: bool,
        lease: Option<Lease>,
        control_mode: protocol::ControlMode,
    ) -> Self {
        Self {
            socket,
            task,
            lease,
            session_device: Arc::new(Mutex::new(DeviceBinding::default())),
            principal_devices: None,
            principal: Arc::new(Mutex::new(None)),
            control_mode,
            #[cfg(test)]
            dev_tools_override: None,
        }
    }

    pub fn with_control_mode(mut self, mode: protocol::ControlMode) -> Self {
        self.control_mode = self.control_mode.stricter(mode);
        self
    }

    fn effective_control_mode(&self) -> Option<protocol::ControlMode> {
        let req_mode = CALL_CONTROL_MODE.try_with(|m| *m).unwrap_or(protocol::ControlMode::Drive);
        let eff = self.control_mode.stricter(req_mode);
        (!eff.is_drive()).then_some(eff)
    }

    #[cfg(test)]
    pub(crate) fn with_dev_tools(mut self, enabled: bool) -> Self {
        self.dev_tools_override = Some(enabled);
        self
    }

    fn dev_tools_allowed(&self) -> bool {
        #[cfg(test)]
        if let Some(enabled) = self.dev_tools_override {
            return enabled;
        }
        dev_tools_enabled()
    }

    fn new_http(socket: PathBuf, principal_devices: Arc<PrincipalDevices>) -> Self {
        Self {
            socket,
            task: false,
            lease: None,
            session_device: Arc::new(Mutex::new(DeviceBinding::default())),
            principal_devices: Some(principal_devices),
            principal: Arc::new(Mutex::new(None)),
            control_mode: protocol::ControlMode::Drive,
            #[cfg(test)]
            dev_tools_override: None,
        }
    }
}

/// Takes the host's shared maintenance lease (`ictl_daemon::maintenance::shared`): an update waits while it is held
pub type Lease = fn() -> std::io::Result<ictl_fs::FileLock>;

/// How long a tool call waits for an update that holds the maintenance lock before it goes on without the lease
/// (the daemon then answers, or `protocol::connect` waits for it to be back)
pub(crate) const LEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The lease for one tool call: taken, waited for while an update runs, or `None` (going on without)
pub(crate) async fn hold(take: Lease) -> Option<ictl_fs::FileLock> {
    let started = std::time::Instant::now();
    loop {
        match take() {
            Ok(f) => return Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && started.elapsed() < LEASE_WAIT => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(_) => return None,
        }
    }
}

/// The task token an HTTP request carries ([`protocol::TASK_TOKEN_HEADER`]); `None` over stdio
pub(crate) fn request_token(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<http::request::Parts>()?;
    let t = parts.headers.get(protocol::TASK_TOKEN_HEADER)?.to_str().ok()?.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// Optional [`protocol::ControlMode`] carried on an HTTP `/mcp` request via [`protocol::CONTROL_MODE_HEADER`].
/// Returns `Some(Err(...))` when the header is present with an invalid value (fail-closed).
pub(crate) fn request_control_mode(
    context: &RequestContext<RoleServer>,
) -> Option<Result<protocol::ControlMode, String>> {
    let parts = context.extensions.get::<http::request::Parts>()?;
    let raw = parts.headers.get(protocol::CONTROL_MODE_HEADER)?;
    let Ok(s) = raw.to_str() else {
        return Some(Err(ictl_l10n::tr!(
            "无效的控制模式请求头（x-ictl-mode）",
            "Invalid control mode header (x-ictl-mode)"
        )
        .into()));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(protocol::ControlMode::parse(trimmed).ok_or_else(|| {
        ictl_l10n::trf!(
            "无效的控制模式 \"{trimmed}\"（仅支持 drive / dry_run / guide / read_only）",
            "Invalid control mode \"{trimmed}\" (expected one of drive, dry_run, guide, read_only)"
        )
    }))
}

/// Opaque authenticated principal injected by the HTTP host into `Parts::extensions`; `None` over stdio or tasks.
pub(crate) fn request_principal(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<http::request::Parts>()?;
    parts.extensions.get::<Principal>().map(|p| p.0.clone()).filter(|p| !p.is_empty())
}

/// MCP over HTTP (Streamable HTTP, one session per client) for the viewer's `/mcp`
pub type HttpService = rmcp::transport::streamable_http_server::StreamableHttpService<McpServer, BoundedSessionManager>;

/// Idle lifetime for Streamable HTTP MCP sessions. `rmcp`'s 300 s default evicts idle agent clients and long-wait
/// calls (`iphone_confirm`, paused tasks, slow installs); 6 hours covers extended sessions while still cleaning up
/// abandoned zombies.
pub(crate) const HTTP_SESSION_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
/// Periodic SSE comment/ping interval to keep reverse proxies and idle client streams alive.
pub(crate) const HTTP_SSE_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(20);
/// Maximum concurrent Streamable HTTP `/mcp` sessions retained in memory before evicting the least-recently-used one.
pub const MAX_HTTP_SESSIONS: usize = 64;

/// Maximum number of recently closed task keys remembered to reject late post-end bindings (S4).
const MAX_CLOSED_TASKS: usize = 256;

#[derive(Debug, Default)]
struct SessionMeta {
    clock: u64,
    last_used: HashMap<rmcp::transport::streamable_http_server::session::SessionId, u64>,
    by_task: HashMap<String, HashSet<rmcp::transport::streamable_http_server::session::SessionId>>,
    task_of: HashMap<rmcp::transport::streamable_http_server::session::SessionId, Vec<String>>,
    /// Bounded tombstone set of task keys already closed via `close_task_sessions`, preventing a concurrent `/mcp`
    /// request that raced with task end from creating an orphan eviction-protected task binding.
    closed_tasks: HashSet<String>,
    closed_order: VecDeque<String>,
}

impl SessionMeta {
    fn touch(&mut self, id: &rmcp::transport::streamable_http_server::session::SessionId) {
        if let Some(ts) = self.last_used.get_mut(id) {
            self.clock = self.clock.saturating_add(1);
            *ts = self.clock;
        }
    }

    fn record_new(&mut self, id: rmcp::transport::streamable_http_server::session::SessionId) {
        self.clock = self.clock.saturating_add(1);
        self.last_used.insert(id, self.clock);
    }

    fn mark_task_closed(&mut self, task_key: &str) {
        if self.closed_tasks.insert(task_key.to_owned()) {
            self.closed_order.push_back(task_key.to_owned());
            if self.closed_order.len() > MAX_CLOSED_TASKS
                && let Some(oldest) = self.closed_order.pop_front()
            {
                self.closed_tasks.remove(&oldest);
            }
        }
    }

    fn bind_task_keys(&mut self, session_id: &str, task_keys: &[String]) -> bool {
        if task_keys.iter().any(|k| !k.is_empty() && self.closed_tasks.contains(k.as_str())) {
            return false;
        }
        let Some(id) = self.last_used.keys().find(|k| k.as_ref() == session_id).cloned() else {
            return true;
        };
        let keys = self.task_of.entry(id.clone()).or_default();
        for task_key in task_keys {
            if task_key.is_empty() {
                continue;
            }
            if !keys.iter().any(|k| k == task_key) {
                keys.push(task_key.clone());
            }
            self.by_task.entry(task_key.clone()).or_default().insert(id.clone());
        }
        if keys.is_empty() {
            self.task_of.remove(&id);
        }
        true
    }

    fn take_task_sessions(
        &mut self,
        task_key: &str,
    ) -> Vec<rmcp::transport::streamable_http_server::session::SessionId> {
        self.mark_task_closed(task_key);
        let Some(ids) = self.by_task.remove(task_key) else {
            return Vec::new();
        };
        let list: Vec<_> = ids.into_iter().collect();
        for id in &list {
            if let Some(sibling_keys) = self.task_of.get(id).cloned() {
                for key in sibling_keys {
                    self.mark_task_closed(&key);
                }
            }
            self.remove(id);
        }
        list
    }

    fn remove(&mut self, id: &rmcp::transport::streamable_http_server::session::SessionId) {
        self.last_used.remove(id);
        if let Some(keys) = self.task_of.remove(id) {
            for k in keys {
                if let Some(set) = self.by_task.get_mut(&k) {
                    set.remove(id);
                    if set.is_empty() {
                        self.by_task.remove(&k);
                    }
                }
            }
        }
    }
}

/// Session manager wrapping `rmcp`'s `LocalSessionManager` with a hard session cap (LRU eviction) and
/// explicit task-bound session teardown when an AI task finishes or stops.
#[derive(Debug)]
pub struct BoundedSessionManager {
    pub(crate) inner: rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
    max_sessions: usize,
    create_lock: tokio::sync::Mutex<()>,
    meta: Mutex<SessionMeta>,
}

impl BoundedSessionManager {
    pub(crate) fn new(max_sessions: usize) -> Self {
        use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
        let mut session_config = SessionConfig::default();
        session_config.keep_alive = Some(HTTP_SESSION_KEEP_ALIVE);
        let mut inner = LocalSessionManager::default();
        inner.session_config = session_config;
        Self {
            inner,
            max_sessions: max_sessions.max(1),
            create_lock: tokio::sync::Mutex::new(()),
            meta: Mutex::new(SessionMeta::default()),
        }
    }

    pub(crate) fn touch(&self, id: &rmcp::transport::streamable_http_server::session::SessionId) {
        self.meta.lock().unwrap_or_else(|p| p.into_inner()).touch(id);
    }

    async fn evict_to_fit(&self) {
        // Bound iterations defensively so termination never relies solely on rmcp's internal remove-before-close order.
        for _ in 0..=self.max_sessions {
            let active_ids: Vec<rmcp::transport::streamable_http_server::session::SessionId> = {
                let sessions = self.inner.sessions.read().await;
                if sessions.len() < self.max_sessions {
                    return;
                }
                sessions.keys().cloned().collect()
            };
            let evict = {
                let mut meta = self.meta.lock().unwrap_or_else(|p| p.into_inner());
                let live: HashSet<&rmcp::transport::streamable_http_server::session::SessionId> =
                    active_ids.iter().collect();
                let stale: Vec<_> = meta.last_used.keys().filter(|id| !live.contains(id)).cloned().collect();
                for id in stale {
                    meta.remove(&id);
                }
                // S4: prefer evicting the least-recently-used session that is NOT bound to an active task so quiet
                // task sessions waiting on human confirmation survive ordinary session churn; fall back to global LRU
                // only when every live session is bound to a task.
                active_ids
                    .iter()
                    .min_by_key(|id| {
                        let bound = meta.task_of.get(*id).is_some_and(|keys| !keys.is_empty());
                        (bound, meta.last_used.get(*id).copied().unwrap_or(0))
                    })
                    .cloned()
            };
            let Some(evict) = evict else { return };
            self.meta.lock().unwrap_or_else(|p| p.into_inner()).remove(&evict);
            let _ =
                rmcp::transport::streamable_http_server::session::SessionManager::close_session(&self.inner, &evict)
                    .await;
        }
    }

    /// Associates an active HTTP MCP session with an opaque `task_key` so [`Self::close_task_sessions`] can close it
    /// immediately when the task ends. Returns `false` without binding if `task_key` was already closed.
    pub fn bind_task(&self, session_id: &str, task_key: &str) -> bool {
        if session_id.is_empty() || task_key.is_empty() {
            return true;
        }
        self.bind_task_keys(session_id, &[task_key.to_owned()])
    }

    /// Atomically binds `session_id` to all `task_keys` unless any key has already been closed via
    /// [`Self::close_task_sessions`], in which case no bindings are recorded and `false` is returned.
    pub fn bind_task_keys(&self, session_id: &str, task_keys: &[String]) -> bool {
        if session_id.is_empty() || task_keys.is_empty() {
            return true;
        }
        self.meta.lock().unwrap_or_else(|p| p.into_inner()).bind_task_keys(session_id, task_keys)
    }

    /// Closes a specific active HTTP MCP session by its string ID, returning `true` if a live session was closed.
    pub async fn close_session_by_id(&self, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let target: rmcp::transport::streamable_http_server::session::SessionId = Arc::from(session_id);
        let existed = self.inner.sessions.read().await.contains_key(&target);
        self.meta.lock().unwrap_or_else(|p| p.into_inner()).remove(&target);
        if existed {
            let _ =
                rmcp::transport::streamable_http_server::session::SessionManager::close_session(&self.inner, &target)
                    .await;
        }
        existed
    }

    /// Closes all active HTTP MCP sessions bound to `task_key`, returning the number of sessions closed.
    pub async fn close_task_sessions(&self, task_key: &str) -> usize {
        if task_key.is_empty() {
            return 0;
        }
        let ids = self.meta.lock().unwrap_or_else(|p| p.into_inner()).take_task_sessions(task_key);
        let count = ids.len();
        for id in ids {
            let _ =
                rmcp::transport::streamable_http_server::session::SessionManager::close_session(&self.inner, &id).await;
        }
        count
    }

    /// Number of sessions currently held by the underlying session map.
    pub async fn active_sessions(&self) -> usize {
        self.inner.sessions.read().await.len()
    }
}

impl rmcp::transport::streamable_http_server::session::SessionManager for BoundedSessionManager {
    type Error = rmcp::transport::streamable_http_server::session::local::LocalSessionManagerError;
    type Transport = rmcp::transport::streamable_http_server::session::local::SessionTransport;

    async fn create_session(
        &self,
    ) -> Result<(rmcp::transport::streamable_http_server::session::SessionId, Self::Transport), Self::Error> {
        let _guard = self.create_lock.lock().await;
        self.evict_to_fit().await;
        let (id, transport) = self.inner.create_session().await?;
        self.meta.lock().unwrap_or_else(|p| p.into_inner()).record_new(id.clone());
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<rmcp::model::ServerJsonRpcMessage, Self::Error> {
        self.touch(id);
        self.inner.initialize_session(id, message).await
    }

    async fn has_session(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
    ) -> Result<bool, Self::Error> {
        self.inner.has_session(id).await
    }

    async fn close_session(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
    ) -> Result<(), Self::Error> {
        self.meta.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
        self.inner.close_session(id).await
    }

    async fn create_stream(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<
        impl futures_core::Stream<Item = rmcp::transport::streamable_http_server::session::ServerSseMessage>
        + Send
        + Sync
        + 'static,
        Self::Error,
    > {
        self.touch(id);
        self.inner.create_stream(id, message).await
    }

    async fn accept_message(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.touch(id);
        self.inner.accept_message(id, message).await
    }

    async fn create_standalone_stream(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
    ) -> Result<
        impl futures_core::Stream<Item = rmcp::transport::streamable_http_server::session::ServerSseMessage>
        + Send
        + Sync
        + 'static,
        Self::Error,
    > {
        self.touch(id);
        self.inner.create_standalone_stream(id).await
    }

    async fn resume(
        &self,
        id: &rmcp::transport::streamable_http_server::session::SessionId,
        last_event_id: String,
    ) -> Result<
        impl futures_core::Stream<Item = rmcp::transport::streamable_http_server::session::ServerSseMessage>
        + Send
        + Sync
        + 'static,
        Self::Error,
    > {
        self.touch(id);
        self.inner.resume(id, last_event_id).await
    }

    async fn restore_session(
        &self,
        id: rmcp::transport::streamable_http_server::session::SessionId,
    ) -> Result<rmcp::transport::streamable_http_server::session::RestoreOutcome<Self::Transport>, Self::Error> {
        let _guard = self.create_lock.lock().await;
        if !self.inner.has_session(&id).await? {
            self.evict_to_fit().await;
        }
        let outcome = self.inner.restore_session(id.clone()).await?;
        if matches!(outcome, rmcp::transport::streamable_http_server::session::RestoreOutcome::Restored(_)) {
            self.meta.lock().unwrap_or_else(|p| p.into_inner()).record_new(id);
        }
        Ok(outcome)
    }

    fn event_store(&self) -> Option<Arc<dyn rmcp::transport::streamable_http_server::session::EventStore>> {
        self.inner.event_store()
    }
}

/// Handle to the bounded HTTP `/mcp` session registry, allowing the host server to bind task sessions and close
/// them immediately when a task finishes or is stopped.
#[derive(Debug, Clone)]
pub struct HttpSessions(Arc<BoundedSessionManager>);

impl HttpSessions {
    /// Associates an active HTTP MCP session ID with an opaque task key (e.g. task ID or hashed task token).
    /// Returns `false` without binding if `task_key` has already been closed.
    pub fn bind_task(&self, session_id: &str, task_key: &str) -> bool {
        self.0.bind_task(session_id, task_key)
    }

    /// Atomically binds `session_id` to all `task_keys` unless any key has already been closed, returning `false`
    /// without recording partial bindings if closed.
    pub fn bind_task_keys(&self, session_id: &str, task_keys: &[String]) -> bool {
        self.0.bind_task_keys(session_id, task_keys)
    }

    /// Closes a specific active HTTP MCP session by its string ID, returning `true` if it was open.
    pub async fn close_session(&self, session_id: &str) -> bool {
        self.0.close_session_by_id(session_id).await
    }

    /// Closes all active HTTP MCP sessions bound to `task_key`, returning how many were closed.
    pub async fn close_task(&self, task_key: &str) -> usize {
        self.0.close_task_sessions(task_key).await
    }

    /// Returns the number of currently open HTTP MCP sessions.
    pub async fn active_count(&self) -> usize {
        self.0.active_sessions().await
    }

    /// Configured hard cap on concurrent HTTP MCP sessions.
    pub fn max_sessions(&self) -> usize {
        self.0.max_sessions
    }
}

#[cfg(test)]
pub(crate) fn http_session_manager() -> BoundedSessionManager {
    BoundedSessionManager::new(MAX_HTTP_SESSIONS)
}

/// The service behind `/mcp`, without on-disk principal device persistence (in-memory only).
pub fn http_service(socket: PathBuf) -> HttpService {
    http_service_with_sessions(socket, None, MAX_HTTP_SESSIONS).0
}

/// The service behind `/mcp` with per-principal last-observed-device memory, optionally persisted atomically (`0600`)
/// to `state_path` (each instance's own `data_dir/mcp-devices.json`) so device-switch protection survives both
/// idle session eviction and viewer restarts.
pub fn http_service_with_state(socket: PathBuf, state_path: Option<PathBuf>) -> (HttpService, PrincipalStore) {
    let (svc, store, _) = http_service_with_sessions(socket, state_path, MAX_HTTP_SESSIONS);
    (svc, store)
}

/// Like [`http_service_with_state`], also returning [`HttpSessions`] for task-end cleanup and allowing callers/tests
/// to set `max_sessions`.
pub fn http_service_with_sessions(
    socket: PathBuf,
    state_path: Option<PathBuf>,
    max_sessions: usize,
) -> (HttpService, PrincipalStore, HttpSessions) {
    use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
    let mut config = StreamableHttpServerConfig::default().with_allowed_hosts(Vec::<String>::new());
    config.sse_keep_alive = Some(HTTP_SSE_KEEP_ALIVE);
    let store = Arc::new(PrincipalDevices::load(state_path));
    let store_factory = store.clone();
    let sessions = Arc::new(BoundedSessionManager::new(max_sessions));
    let svc = StreamableHttpService::new(
        move || Ok(McpServer::new_http(socket.clone(), store_factory.clone())),
        sessions.clone(),
        config,
    );
    (svc, PrincipalStore(store), HttpSessions(sessions))
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(instructions())
    }

    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        if let Err(msg) = self.verify_or_seed_principal(&context) {
            return Err(ErrorData::invalid_request(msg, None));
        }
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut t = tools_with(self.dev_tools_allowed());
        if self.task || request_token(&context).is_some() {
            t.push(confirm_tool());
        }
        Ok(ListToolsResult::with_all_items(t))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // an idle server holds nothing (an update can go ahead between calls); a call holds the lease to its end
        let _lease = match self.lease {
            Some(take) => hold(take).await,
            None => None,
        };
        let req_mode = match request_control_mode(&context) {
            Some(Ok(m)) => m,
            Some(Err(msg)) => {
                return Ok(input_error(msg, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into());
            }
            None => protocol::ControlMode::Drive,
        };
        let eff_mode = self.control_mode.stricter(req_mode);
        let token = request_token(&context);
        if !self.task && token.is_none() {
            if let Err(msg) = self.verify_or_seed_principal(&context) {
                return Ok(input_error(msg, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into());
            }
            return CALL_CONTROL_MODE.scope(eff_mode, self.call_tool_cancellable(request, &context)).await;
        }
        // every request of this call goes out with the HTTP request's token (over stdio: the process's)
        CALL_CONTROL_MODE
            .scope(eff_mode, protocol::as_task(token, None, self.call_tool_in_task(request, context)))
            .await
    }
}

impl McpServer {
    /// [`ServerHandler::call_tool`] for a task's agent
    async fn call_tool_in_task(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.call_tool_in_task_until(request, context.ct.cancelled()).await
    }

    pub(crate) async fn call_tool_in_task_until(
        &self,
        request: CallToolRequestParams,
        cancel: impl std::future::Future<Output = ()>,
    ) -> Result<CallToolResponse, ErrorData> {
        tokio::pin!(cancel);
        // working for a task: the daemon holds or refuses the calls; announce each so the page shows the tool
        let name = request.name.clone();
        let args = request.arguments.clone().unwrap_or_default();
        if request.name == task::CONFIRM_TOOL {
            if let Err(e) = check_args(&request.name, &args, &[], false) {
                return Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into());
            }
            let r = tokio::select! {
                r = task::confirm(&self.socket, &args) => match r {
                    Ok(m) => CallToolResult::success(vec![ContentBlock::text(m)]),
                    Err(m) => CallToolResult::error(vec![ContentBlock::text(m)]),
                },
                _ = &mut cancel => {
                    input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None)
                }
            };
            return Ok(r.into());
        }
        // a password or code typed with `secret`: hidden in the task's log and on the page, typed as it is
        let (secrets, logged) = (task::secrets(&request.name, &args), task::redact(&request.name, &args));
        let t0 = std::time::Instant::now();
        let before = tokio::select! {
            b = task::before(&self.socket, &request.name, &logged) => b,
            _ = &mut cancel => {
                return Ok(
                    input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None).into()
                );
            }
        };
        match before {
            task::Before::Go(step, mut said) => {
                let outcome = tokio::select! {
                    r = protocol::as_task(None, Some(step), self.call_tool_inner(request)) => Some(r),
                    _ = &mut cancel => None,
                };
                match outcome {
                    Some(mut r) => {
                        if let Ok(CallToolResponse::Complete(c)) = &mut r {
                            let v = serde_json::to_value(&*c).unwrap_or_default();
                            // before the tool, and while it ran
                            said.extend(
                                task::after(&self.socket, step, &v, t0.elapsed().as_millis() as u64, &secrets).await,
                            );
                            // the user's words first: the agent reads them before what the tool found
                            if !said.is_empty() {
                                c.content.insert(0, ContentBlock::text(task::said_text(&said)));
                            }
                        }
                        r
                    }
                    None => {
                        // Tool was cancelled after `task::before` opened `step` and drained user steering messages:
                        // always emit `TaskStepDone { ok: false }` (bounded so a dead daemon cannot stall cancel)
                        // and preserve `said` in the cancelled result.
                        let mut c =
                            input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None);
                        let v = serde_json::to_value(&c).unwrap_or_default();
                        if let Ok(more) = tokio::time::timeout(
                            Duration::from_secs(2),
                            task::after(&self.socket, step, &v, t0.elapsed().as_millis() as u64, &secrets),
                        )
                        .await
                        {
                            said.extend(more);
                        }
                        if !said.is_empty() {
                            c.content.insert(0, ContentBlock::text(task::said_text(&said)));
                        }
                        Ok(c.into())
                    }
                }
            }
            task::Before::Refuse(m) => {
                Ok(input_error(m, &name, Delivery::NotSent, Some(FailureStage::Preflight)).into())
            }
        }
    }

    async fn call_tool_cancellable(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // rmcp 收到取消通知只是置这个令牌，不会中止处理：自己停下。丢掉进行中的调用会断开到守护进程的连接，
        // 守护进程那边还在排队的请求随之放弃（protocol::call），iphone_batch 剩下的步骤也不再执行
        let name = request.name.clone();
        tokio::select! {
            r = self.call_tool_inner(request) => r,
            _ = context.ct.cancelled() => Ok(input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None).into()),
        }
    }

    pub(crate) async fn call_tool_inner(&self, request: CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        if let Err(e) = check_args(&request.name, &args, &[], true) {
            return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into());
        }
        let then = match parse_then(&args) {
            Ok(t) => t,
            Err(e) => return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into()),
        };
        let expect_screen_gen = match parse_expect_screen_gen(&args) {
            Ok(g) => g,
            Err(e) => return Ok(structured_preflight_error(e, &request.name).into()),
        };
        let expect = match parse_expect(&args) {
            Ok(e) => e,
            Err(e) => return Ok(structured_preflight_error(e, &request.name).into()),
        };
        if request.name == "iphone_batch" {
            return Ok(self.batch(&args, then, expect_screen_gen, expect).await.into());
        }
        if DEV_TOOLS.contains(&&*request.name) && !self.dev_tools_allowed() {
            let name = &request.name;
            return Ok(to_result(Response::error(ictl_l10n::trf!(
                "{name} 是开发者工具,要先设 IPHONE_CONTROL_DEV_TOOLS=1",
                "{name} is a developer tool; set IPHONE_CONTROL_DEV_TOOLS=1 first"
            )))
            .into());
        }
        let req = match to_request(&request.name, &args) {
            Ok(r) => r,
            Err(e) => return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into()),
        };
        // Pin the whole action, including an implicit alert check or a requested screen.
        // A task's token binds it to a phone, which can still change attachments mid-call.
        let takes_then = ARG_NAMES.get(request.name.as_ref()).is_some_and(|args| args.iter().any(|a| a == "then"));
        let pin_endpoint = takes_then || matches!(req, Request::ScrollCollect(_) | Request::Annotate(_));
        let pin_device = matches!(
            req,
            Request::InstallApp { .. }
                | Request::UninstallApp { .. }
                | Request::WebEval { .. }
                | Request::AfcPull { .. }
                | Request::AfcPush { .. }
        );
        let target = if pin_endpoint || pin_device {
            match self.controlled_target().await {
                Ok(mut id) => {
                    if !pin_endpoint {
                        id.endpoint = None;
                    }
                    Some(id)
                }
                Err((message, stage)) => {
                    return Ok(input_error(message, &request.name, Delivery::NotSent, Some(stage)).into());
                }
            }
        } else {
            None
        };
        let target = target.as_ref();
        let mut resp = self.call_on_guarded(&req, target, None, expect_screen_gen).await;
        if matches!(req, Request::SelectDevice { .. }) && !matches!(resp, Response::Error { .. }) && !resp.is_dry_run()
        {
            self.clear_session_device();
        } else if observes_controlled_device(&req) && !matches!(resp, Response::Error { .. }) {
            let cur = match resp.device() {
                Some(d) => Some(BoundDevice::from_response(d)),
                None => self.snapshot_device().await,
            };
            if let Some(cur) = cur
                && let Some(prev) = self.observe_session_device(cur.clone())
            {
                prepend_switch_notice(&mut resp, &prev.label, &cur.label);
            }
        }
        let resp_screen_gen = resp.screen_gen();
        let is_dry_run = resp.is_dry_run();
        let input = if resp.is_stale_screen() {
            Some(InputResult::stale(resp_screen_gen, expect_screen_gen))
        } else if req.reports_delivery() {
            Some(InputResult {
                delivery: resp.delivery(&req),
                stage: resp.failure_stage(),
                field: resp.field_readback(&req),
                paste_prompt_unconfirmed: resp.paste_prompt_unconfirmed(),
                stale_screen: false,
                dry_run: is_dry_run,
                expected_screen_gen: None,
                screen_gen: resp_screen_gen,
                expectation: None,
                batch: None,
            })
        } else if is_dry_run || (!expect.is_empty() && req.is_device_action()) {
            let delivery = if is_dry_run {
                Delivery::NotSent
            } else if matches!(resp, Response::Text { .. }) {
                Delivery::Sent
            } else {
                resp.delivery(&req)
            };
            Some(InputResult {
                delivery,
                stage: resp.failure_stage(),
                field: None,
                paste_prompt_unconfirmed: false,
                stale_screen: false,
                dry_run: is_dry_run,
                expected_screen_gen: None,
                screen_gen: resp_screen_gen,
                expectation: None,
                batch: None,
            })
        } else {
            None
        };
        if matches!(req, Request::ScrollCollect(_) | Request::AfcPull { .. } | Request::AfcPush { .. }) {
            return Ok(to_result(resp).into());
        }
        Ok(match (resp, input) {
            (Response::Error { mut message, .. }, Some(input)) => {
                if input.stale_screen {
                    self.finish(
                        Err(message),
                        ThenOpts { then: Then::None, settle_ms: 0 },
                        ExpectOpts::default(),
                        false,
                        false,
                        Some(input),
                        resp_screen_gen,
                        target,
                    )
                    .await
                } else {
                    add_delivery_hint(&mut message, input.delivery);
                    self.finish(
                        Err(message),
                        then,
                        ExpectOpts::default(),
                        false,
                        false,
                        Some(input),
                        resp_screen_gen,
                        target,
                    )
                    .await
                }
            }
            (Response::Text { text, outcome, .. }, mut input) if req.is_device_action() => {
                let missed = tap_missed(outcome.as_deref());
                let dry_run = outcome.as_deref().is_some_and(|o| o.dry_run);
                if missed && !expect.is_empty() {
                    let mut inp = input.unwrap_or(InputResult {
                        delivery: Delivery::NotSent,
                        stage: Some(FailureStage::Preflight),
                        field: None,
                        paste_prompt_unconfirmed: false,
                        stale_screen: false,
                        dry_run,
                        expected_screen_gen: None,
                        screen_gen: resp_screen_gen,
                        expectation: None,
                        batch: None,
                    });
                    inp.delivery = Delivery::NotSent;
                    inp.stage = Some(FailureStage::Preflight);
                    inp.dry_run = dry_run;
                    inp.expectation = Some(ExpectationReport {
                        passed: false,
                        expect_text: expect.expect_text,
                        expect_disappeared: expect.expect_disappeared,
                        reason: None,
                        skipped: Some("tapped_nothing"),
                    });
                    self.finish(
                        Err(text),
                        then,
                        ExpectOpts::default(),
                        false,
                        false,
                        Some(inp),
                        resp_screen_gen,
                        target,
                    )
                    .await
                } else if dry_run {
                    if !expect.is_empty() {
                        let inp = input.get_or_insert(InputResult {
                            delivery: Delivery::NotSent,
                            stage: None,
                            field: None,
                            paste_prompt_unconfirmed: false,
                            stale_screen: false,
                            dry_run: true,
                            expected_screen_gen: None,
                            screen_gen: resp_screen_gen,
                            expectation: None,
                            batch: None,
                        });
                        inp.dry_run = true;
                        inp.delivery = Delivery::NotSent;
                        inp.expectation = Some(ExpectationReport {
                            passed: false,
                            expect_text: expect.expect_text,
                            expect_disappeared: expect.expect_disappeared,
                            reason: None,
                            skipped: Some("dry_run"),
                        });
                    }
                    // Dry-run never moved the screen: skip post-action Settle, AlertCheck, and expect polling.
                    self.finish(Ok(text), then, ExpectOpts::default(), false, false, input, resp_screen_gen, target)
                        .await
                } else {
                    // 结果里已经说了有弹窗（启动 App 被挡）、守护进程已完成完整弹窗核对且确认无弹窗，或盲贴已通过
                    // `paste_prompt_unconfirmed` 告知调用方自行确认，就不再追加阻塞式弹窗检查
                    let check = needs_alert_check(&req, outcome.as_deref());
                    // 按名字没点到东西：界面没动过，不用等它稳定，直接给界面（按名字点击刚读过的树）
                    let settle = !missed;
                    self.finish(Ok(text), then, expect, check, settle, input, resp_screen_gen, target).await
                }
            }
            (resp, _) => to_result(resp),
        }
        .into())
    }

    async fn call(&self, req: &Request) -> Response {
        self.call_on(req, None).await
    }

    /// `expect_udid`：守护进程正在控制的不是这台就不执行（见 [`protocol::EXPECT_UDID`]）
    async fn call_on(&self, req: &Request, target: Option<&Target>) -> Response {
        self.call_on_guarded(req, target, None, None).await
    }

    async fn call_on_guarded(
        &self,
        req: &Request,
        target: Option<&Target>,
        expect_app: Option<&str>,
        expect_screen_gen: Option<u64>,
    ) -> Response {
        // 守护进程正忙（例如在自动解锁）时会排队；最多等 150 秒，免得 agent 一直挂着。An install uploads the package and
        // can take several minutes on its own
        // in a task the daemon holds calls while the user has paused or taken over, as long as that takes
        let wait = (!protocol::in_task()).then(|| req.client_timeout(Duration::from_secs(150)));
        protocol::exchange_on_endpoint_mode_guarded(
            &self.socket,
            req,
            wait,
            target.map(|t| t.udid.as_str()),
            None,
            expect_app,
            expect_screen_gen,
            self.effective_control_mode(),
            None,
            target.and_then(|t| t.endpoint.as_deref()),
        )
        .await
        .unwrap_or_else(|e| {
            let reason = e.source;
            let message = if e.failure.stage == FailureStage::Connect {
                ictl_l10n::trf!(
                    "连不上守护进程({}):{reason};确认守护进程在运行(iphone-control status)",
                    "Can't reach the daemon ({}): {reason}; make sure the daemon is running (iphone-control status)",
                    self.socket.display()
                )
            } else {
                ictl_l10n::trf!("守护进程请求失败: {reason}", "Daemon request failed: {reason}")
            };
            Response::error(message).with_failure(e.failure.delivery, e.failure.stage)
        })
    }

    /// 操作完成后：按需执行 `expect` 断言，再按 `then` 等界面稳定并附上元素列表或截图（等稳定时顺带提醒弹窗）。
    /// 不带 then 时，`alert_check` 为真就查一下有没有系统弹窗挡着。`settle` 为假（什么都没点）时不等稳定
    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &self,
        result: Result<String, String>,
        opts: ThenOpts,
        expect: ExpectOpts,
        mut alert_check: bool,
        mut settle: bool,
        mut input: Option<InputResult>,
        initial_screen_gen: Option<u64>,
        target: Option<&Target>,
    ) -> CallToolResult {
        let (mut text, mut failed) = match result {
            Ok(text) => (text, false),
            Err(text) => (text, true),
        };
        let mut latest_screen_gen = initial_screen_gen.or_else(|| input.as_ref().and_then(|i| i.screen_gen));
        let mut expect_passed = false;
        if !failed && !expect.is_empty() {
            let deadline = std::time::Instant::now() + Duration::from_millis(expect.timeout_ms);
            let mut notes = Vec::new();
            let mut failure_reason: Option<String> = None;

            if let Some(ref dis) = expect.expect_disappeared {
                let rem_ms = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
                let req = Request::WaitForDisappearance {
                    text: dis.clone(),
                    timeout_ms: rem_ms,
                    selector: Default::default(),
                };
                let r = self.call_on(&req, target).await;
                if let Some(sg) = r.screen_gen() {
                    latest_screen_gen = Some(sg);
                }
                match r {
                    Response::Text { text: msg, .. } => notes.push(msg),
                    Response::Error { message, .. } => failure_reason = Some(message),
                    Response::Image { .. } => {
                        failure_reason = Some(
                            ictl_l10n::tr!("断言检查返回了意外响应", "Expectation check returned an unexpected reply")
                                .to_owned(),
                        );
                    }
                }
            }
            if failure_reason.is_none()
                && let Some(ref txt) = expect.expect_text
            {
                let rem_ms = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
                let req = Request::WaitFor { text: txt.clone(), timeout_ms: rem_ms, selector: Default::default() };
                let r = self.call_on(&req, target).await;
                if let Some(sg) = r.screen_gen() {
                    latest_screen_gen = Some(sg);
                }
                match r {
                    Response::Text { text: msg, .. } => notes.push(msg),
                    Response::Error { message, .. } => failure_reason = Some(message),
                    Response::Image { .. } => {
                        failure_reason = Some(
                            ictl_l10n::tr!("断言检查返回了意外响应", "Expectation check returned an unexpected reply")
                                .to_owned(),
                        );
                    }
                }
            }

            if let Some(reason) = failure_reason {
                failed = true;
                settle = false;
                let delivery = input.as_ref().map_or(Delivery::Sent, |i| i.delivery);
                text += &ictl_l10n::trf!("\n后置断言失败：{reason}", "\nPost-action expectation failed: {reason}");
                if delivery != Delivery::NotSent {
                    text += ictl_l10n::tr!(
                        "\n操作已发送，但后置断言未通过；请先查看当前界面，切勿盲目重复有副作用的操作。",
                        "\nAction was sent, but the post-action expectation failed; inspect the current screen before retrying any side-effecting action."
                    );
                }
                let report = ExpectationReport {
                    passed: false,
                    expect_text: expect.expect_text,
                    expect_disappeared: expect.expect_disappeared,
                    reason: Some(reason),
                    skipped: None,
                };
                if let Some(inp) = input.as_mut() {
                    inp.stage = Some(FailureStage::Readback);
                    inp.expectation = Some(report);
                    if let Some(b) = inp.batch.as_mut() {
                        b.stopped_reason = Some("expect_failed");
                    }
                }
            } else {
                expect_passed = true;
                if !notes.is_empty() {
                    let joined = notes.join(ictl_l10n::tr!("；", "; "));
                    text += &ictl_l10n::trf!("\n断言通过：{joined}", "\nExpectation met: {joined}");
                }
                if let Some(inp) = input.as_mut() {
                    inp.expectation = Some(ExpectationReport {
                        passed: true,
                        expect_text: expect.expect_text,
                        expect_disappeared: expect.expect_disappeared,
                        reason: None,
                        skipped: None,
                    });
                }
                if opts.then == Then::None {
                    alert_check = false;
                } else if matches!(opts.then, Then::Elements(_)) {
                    settle = false;
                }
            }
        }

        let mut elements = None;
        let mut readback = json!({"settle": "not_requested", "screen": "not_requested"});
        let mut image = None;
        if opts.then == Then::None {
            if alert_check {
                let r = self.call_on(&Request::AlertCheck, target).await;
                if let Some(sg) = r.screen_gen() {
                    latest_screen_gen = Some(sg);
                }
                match r {
                    Response::Text { text: t, .. } => {
                        text += &t;
                        readback["alert"] = "ok".into();
                    }
                    Response::Error { message, .. } if input.is_some() => {
                        text += &ictl_l10n::trf!("\n(检查弹窗失败:{message})", "\n(alert check failed: {message})");
                        readback["alert"] = "failed".into();
                    }
                    _ => readback["alert"] = "failed".into(),
                }
            }
        } else {
            let mut settled_ok = false;
            let effective_settle_ms = if expect_passed && matches!(opts.then, Then::Screenshot(_)) {
                opts.settle_ms.min(800)
            } else {
                opts.settle_ms
            };
            if settle && effective_settle_ms > 0 {
                let r = self.call_on(&Request::Settle { max_ms: effective_settle_ms }, target).await;
                if let Some(sg) = r.screen_gen() {
                    latest_screen_gen = Some(sg);
                }
                match r {
                    Response::Text { text: t, .. } => {
                        text += &format!("\n{t}");
                        readback["settle"] = "ok".into();
                        settled_ok = true;
                    }
                    Response::Error { message, .. } => {
                        text += &ictl_l10n::trf!(
                            "\n(等界面稳定失败:{message})",
                            "\n(waiting for the screen to settle failed: {message})"
                        );
                        readback["settle"] = "failed".into();
                    }
                    _ => readback["settle"] = "failed".into(),
                }
            }
            let read = match opts.then {
                Then::Elements(filter) => Request::ListElements {
                    filter,
                    limit: THEN_LIMIT,
                    max_age_ms: if expect_passed { 500 } else { THEN_SETTLE_MS },
                    keep_locked: false,
                },
                Then::Screenshot(region) => Request::Screenshot {
                    region,
                    max_age_ms: if settled_ok { THEN_SETTLE_MS } else { 0 },
                    grid: false,
                    mark_last_tap: false,
                },
                Then::None => unreachable!(),
            };
            let screen_resp = self.call_on(&read, target).await;
            if let Some(sg) = screen_resp.screen_gen() {
                latest_screen_gen = Some(sg);
            }
            let screen = match screen_resp {
                Response::Text { text: t, data, .. } if matches!(read, Request::ListElements { .. }) => {
                    elements = data;
                    text += &ictl_l10n::trf!("\n--- 操作后的界面 ---\n{t}", "\n--- Screen after the action ---\n{t}");
                    "ok"
                }
                Response::Image { jpeg_base64, caption, geometry, .. }
                    if matches!(read, Request::Screenshot { .. }) =>
                {
                    image = Some((jpeg_base64, caption, geometry));
                    "ok"
                }
                Response::Error { message, .. } => {
                    text += &ictl_l10n::trf!("\n(读界面失败:{message})", "\n(reading the screen failed: {message})");
                    "failed"
                }
                _ => {
                    text += ictl_l10n::tr!("\n(未收到请求的界面)", "\n(The requested screen was not returned.)");
                    "failed"
                }
            };
            readback["screen"] = screen.into();
        }
        let read_failed = readback.as_object().unwrap().values().any(|v| v == "failed");
        if input.is_some() && read_failed && !failed {
            text += ictl_l10n::tr!(
                "\n请单独读取屏幕确认结果，避免重复之前的输入。",
                "\nRead the screen separately before repeating any input."
            );
        }
        let mut blocks = vec![ContentBlock::text(text)];
        let mut image_geometry = None;
        if let Some((jpeg, caption, geometry)) = image {
            blocks.push(ContentBlock::image(jpeg, "image/jpeg"));
            blocks.push(ContentBlock::text(caption));
            image_geometry = geometry;
        }
        let mut result = if failed { CallToolResult::error(blocks) } else { CallToolResult::success(blocks) };
        result = with_element_data(result, elements);
        if let Some(g) = image_geometry {
            let data = result.structured_content.get_or_insert_with(|| json!({}));
            data["screenshot"] = json!(g);
        }
        if let Some(input) = input {
            let data = result.structured_content.get_or_insert_with(|| json!({}));
            data["delivery"] = json!(input.delivery);
            data["readback"] = readback;
            if let Some(field) = input.field {
                data["readback"]["field"] = field.into();
            }
            if input.paste_prompt_unconfirmed {
                data["paste_prompt_unconfirmed"] = json!(true);
            }
            if input.stale_screen {
                data["stale_screen"] = json!(true);
            }
            if input.dry_run {
                data["dry_run"] = json!(true);
            }
            if let Some(expected_sg) = input.expected_screen_gen {
                data["expected_screen_gen"] = json!(expected_sg);
            }
            if let Some(expectation) = input.expectation {
                data["expectation"] = expectation.to_json();
            }
            if let Some(batch) = input.batch {
                data["batch"] = batch.to_json();
            }
            if let Some(stage) = input.stage.or_else(|| (read_failed && !failed).then_some(FailureStage::Readback)) {
                data["stage"] = json!(stage);
            }
        }
        if let Some(sg) = latest_screen_gen {
            let data = result.structured_content.get_or_insert_with(|| json!({}));
            data["screen_gen"] = json!(sg);
        }
        result
    }

    /// A pre-handoff daemon only reports the UDID. A daemon that supports handoff must
    /// supply a live endpoint even when its snapshot still names the same phone.
    async fn controlled_target(&self) -> Result<Target, (String, FailureStage)> {
        match self.call(&Request::Daemon).await {
            Response::Text { text, .. } => {
                if let Ok(snapshot) = serde_json::from_str::<ictl_protocol::DaemonSnapshot>(&text)
                    && let Some(cur) = BoundDevice::from_snapshot(&snapshot)
                {
                    self.check_session_device(&cur)?;
                    let endpoint = match snapshot.attachment_endpoint() {
                        ictl_protocol::AttachmentEndpoint::Live(ep) => Some(ep.to_owned()),
                        ictl_protocol::AttachmentEndpoint::Legacy => None,
                        ictl_protocol::AttachmentEndpoint::Unavailable => {
                            return Err((
                                ictl_l10n::tr!(
                                    "设备连接不可用，操作未执行。请等设备就绪后重新查看屏幕",
                                    "The attachment is unavailable. Wait for the device and observe the screen before acting"
                                )
                                .into(),
                                FailureStage::Preflight,
                            ));
                        }
                    };
                    self.bind_session_device(cur.clone());
                    return Ok(Target { udid: cur.udid, endpoint });
                }
            }
            Response::Error { message, failure, .. } => {
                return Err((message, failure.map_or(FailureStage::Preflight, |f| f.stage)));
            }
            Response::Image { .. } => {}
        }
        Err((
            ictl_l10n::tr!(
                "无法确定当前控制的设备，操作未执行",
                "Cannot identify the controlled device; action not sent"
            )
            .into(),
            FailureStage::Preflight,
        ))
    }

    async fn snapshot_device(&self) -> Option<BoundDevice> {
        let Response::Text { text, .. } = self.call(&Request::Daemon).await else { return None };
        let snapshot = serde_json::from_str::<ictl_protocol::DaemonSnapshot>(&text).ok()?;
        BoundDevice::from_snapshot(&snapshot)
    }

    fn verify_or_seed_principal(&self, context: &RequestContext<RoleServer>) -> Result<(), String> {
        if self.task || request_token(context).is_some() {
            return Ok(());
        }
        let Some(store) = &self.principal_devices else { return Ok(()) };
        let Some(p) = request_principal(context) else { return Ok(()) };
        let mut p_guard = self.principal.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = p_guard.as_deref() {
            if existing != p {
                return Err(ictl_l10n::tr!(
                    "该 MCP 会话属于其他登录令牌，操作未执行。请用当前令牌重新初始化新的 MCP 会话",
                    "This MCP session belongs to a different login token; action not sent. Initialize a new MCP session with the current token"
                )
                .into());
            }
            return Ok(());
        }
        *p_guard = Some(p.clone());
        drop(p_guard);
        if let Some(inherited) = store.get(&p) {
            self.session_device.lock().unwrap_or_else(|e| e.into_inner()).seed_inherited(inherited);
        }
        Ok(())
    }

    fn current_principal(&self) -> Option<String> {
        if self.task || protocol::in_task() {
            return None;
        }
        self.principal.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn check_session_device(&self, current: &BoundDevice) -> Result<(), (String, FailureStage)> {
        self.session_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .check_known(current)
            .map_err(|msg| (msg, FailureStage::Preflight))
    }

    fn bind_session_device(&self, current: BoundDevice) {
        if let (Some(store), Some(p)) = (&self.principal_devices, self.current_principal()) {
            store.set(&p, &current);
        }
        self.session_device.lock().unwrap_or_else(|p| p.into_inner()).bind_known(current);
    }

    fn observe_session_device(&self, current: BoundDevice) -> Option<BoundDevice> {
        if let (Some(store), Some(p)) = (&self.principal_devices, self.current_principal()) {
            store.set(&p, &current);
        }
        self.session_device.lock().unwrap_or_else(|p| p.into_inner()).observe_known(current)
    }

    fn clear_session_device(&self) {
        if let (Some(store), Some(p)) = (&self.principal_devices, self.current_principal()) {
            store.clear(&p);
        }
        self.session_device.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    /// The app in front, the daemon's line about it (which says when the phone was unlocked first), and its `screen_gen`.
    async fn query_foreground_app(
        &self,
        target: &Target,
        keep_locked: bool,
    ) -> Result<(String, String, Option<u64>), String> {
        match self.call_on(&Request::ForegroundApp { keep_locked }, Some(target)).await {
            Response::Text { text, outcome, .. } => {
                let screen_gen = outcome.as_deref().and_then(|o| o.screen_gen);
                match outcome.and_then(|o| o.foreground_app) {
                    Some(app) => Ok((app, text, screen_gen)),
                    None => Err(ictl_l10n::tr!("无法确定当前前台 App", "Can't determine the foreground app").into()),
                }
            }
            Response::Error { message, .. } => Err(message),
            Response::Image { .. } => {
                Err(ictl_l10n::tr!("前台 App 查询返回了意外的响应", "Unexpected response from foreground app query")
                    .into())
            }
        }
    }

    /// 按顺序执行；某一步出错或投递状态不确定就停，说明是第几步、后面几步没执行。出错时也按 then 附上当前界面，方便看停在哪
    async fn batch(
        &self,
        args: &Map<String, Value>,
        then: ThenOpts,
        expect_screen_gen: Option<u64>,
        expect: ExpectOpts,
    ) -> CallToolResult {
        let steps = match batch_steps(args) {
            Ok(s) => s,
            Err(e) => return input_error(e, "iphone_batch", Delivery::NotSent, Some(FailureStage::Preflight)),
        };
        let reuse = match Args(args).b_or("reuse_elements", false) {
            Ok(b) => b,
            Err(e) => return input_error(e, "iphone_batch", Delivery::NotSent, Some(FailureStage::Preflight)),
        };
        let one_gesture = match Args(args).b_or("one_gesture", false) {
            Ok(b) => b,
            Err(e) => return input_error(e, "iphone_batch", Delivery::NotSent, Some(FailureStage::Preflight)),
        };
        let stop_on_app_change = match Args(args).b_or("stop_on_app_change", false) {
            Ok(b) => b,
            Err(e) => return input_error(e, "iphone_batch", Delivery::NotSent, Some(FailureStage::Preflight)),
        };
        let total = batch::count_steps(&steps);
        // 每一步都要求还是开始时控制的那台：自动选设备时拔掉它会改控另一台，剩下的步骤不能落到那台上
        let target = match self.controlled_target().await {
            Ok(t) if t.endpoint.is_some() => t,
            Ok(_) => {
                return input_error(
                    ictl_l10n::tr!(
                        "无法确定当前设备连接，请等设备就绪并确认守护进程支持连接代次后重试",
                        "Cannot identify the current attachment. Wait for the device and use a daemon with endpoint-aware batches"
                    ),
                    "iphone_batch",
                    Delivery::NotSent,
                    Some(FailureStage::Preflight),
                );
            }
            Err((message, stage)) => return input_error(message, "iphone_batch", Delivery::NotSent, Some(stage)),
        };
        let mut lines = Vec::new();
        let mut latest_screen_gen: Option<u64> = None;
        let mut pending_screen_gen = expect_screen_gen;
        let all_wait = steps.iter().all(|s| matches!(s, Step::Wait(_) | Step::TemplatedWait { .. }));
        let starts_with_lock = matches!(steps.first(), Some(Step::Request { req, .. }) if batch::is_lock_button(req));
        let mut guard = match stop_on_app_change {
            false => None,
            // not unlocked only to be locked
            true if starts_with_lock => Some(batch::AppGuard::default()),
            true => {
                // Verify `expect_screen_gen` before the baseline ForegroundApp read (which may auto-unlock),
                // so a stale screen fails closed with zero unlock side effects while a valid unlock cleanly
                // carries the updated generation forward to step 1.
                let resp = self
                    .call_on_guarded(
                        &Request::ForegroundApp { keep_locked: false },
                        Some(&target),
                        None,
                        pending_screen_gen,
                    )
                    .await;
                if let Some(sg) = resp.screen_gen() {
                    latest_screen_gen = Some(sg);
                }
                if resp.is_stale_screen() {
                    let msg = match resp {
                        Response::Error { message, .. } => message,
                        _ => unreachable!("is_stale_screen only matches Error"),
                    };
                    let mut inp = InputResult::stale(latest_screen_gen, pending_screen_gen);
                    inp.batch = Some(BatchSummary {
                        total_steps: total,
                        completed_steps: 0,
                        skipped_steps: total,
                        failed_step: None,
                        stopped_reason: Some("stale_screen"),
                        one_gesture,
                        steps: Vec::new(),
                        vars: std::collections::BTreeMap::new(),
                    });
                    return self
                        .finish(
                            Err(msg),
                            ThenOpts { then: Then::None, settle_ms: 0 },
                            ExpectOpts::default(),
                            false,
                            false,
                            Some(inp),
                            latest_screen_gen,
                            Some(&target),
                        )
                        .await;
                }
                let parsed = match resp {
                    Response::Text { text, outcome, .. } => {
                        let sg = outcome.as_deref().and_then(|o| o.screen_gen);
                        match outcome.and_then(|o| o.foreground_app) {
                            Some(app) => Ok((app, text, sg)),
                            None => {
                                Err(ictl_l10n::tr!("无法确定当前前台 App", "Can't determine the foreground app").into())
                            }
                        }
                    }
                    Response::Error { message, .. } => Err(message),
                    Response::Image { .. } => Err(ictl_l10n::tr!(
                        "前台 App 查询返回了意外的响应",
                        "Unexpected response from foreground app query"
                    )
                    .into()),
                };
                match parsed {
                    Ok((app, text, sg)) => {
                        if pending_screen_gen.is_some() {
                            pending_screen_gen = if all_wait { None } else { sg.or(pending_screen_gen) };
                        }
                        lines.push(text);
                        Some(batch::AppGuard::on(app))
                    }
                    Err(message) => {
                        return input_error(
                            ictl_l10n::trf!(
                                "无法获取基线前台 App({message}),批量操作未执行",
                                "Failed to read baseline foreground app ({message}); batch did not run"
                            ),
                            "iphone_batch",
                            Delivery::NotSent,
                            Some(FailureStage::Preflight),
                        );
                    }
                }
            }
        };
        // All-wait batches have no device step to carry `expect_screen_gen`; verify it once before waiting so it is
        // never silently ignored.
        if pending_screen_gen.is_some() && all_wait {
            let expected_sg = pending_screen_gen.take();
            let resp = self.call_on_guarded(&Request::Status, Some(&target), None, expected_sg).await;
            if let Some(sg) = resp.screen_gen() {
                latest_screen_gen = Some(sg);
            }
            if resp.is_stale_screen() {
                let msg = match resp {
                    Response::Error { message, .. } => message,
                    _ => unreachable!("is_stale_screen only matches Error"),
                };
                let mut inp = InputResult::stale(latest_screen_gen, expected_sg);
                inp.batch = Some(BatchSummary {
                    total_steps: total,
                    completed_steps: 0,
                    skipped_steps: total,
                    failed_step: None,
                    stopped_reason: Some("stale_screen"),
                    one_gesture,
                    steps: Vec::new(),
                    vars: std::collections::BTreeMap::new(),
                });
                return self
                    .finish(
                        Err(msg),
                        ThenOpts { then: Then::None, settle_ms: 0 },
                        ExpectOpts::default(),
                        false,
                        false,
                        Some(inp),
                        latest_screen_gen,
                        Some(&target),
                    )
                    .await;
            }
            if let Response::Error { message, failure, .. } = resp {
                let inp = InputResult {
                    delivery: Delivery::NotSent,
                    stage: failure.map(|f| f.stage).or(Some(FailureStage::Preflight)),
                    field: None,
                    paste_prompt_unconfirmed: false,
                    stale_screen: false,
                    dry_run: false,
                    expected_screen_gen: None,
                    screen_gen: latest_screen_gen,
                    expectation: None,
                    batch: Some(BatchSummary {
                        total_steps: total,
                        completed_steps: 0,
                        skipped_steps: total,
                        failed_step: None,
                        stopped_reason: Some("step_error"),
                        one_gesture,
                        steps: Vec::new(),
                        vars: std::collections::BTreeMap::new(),
                    }),
                };
                return self
                    .finish(
                        Err(message),
                        ThenOpts { then: Then::None, settle_ms: 0 },
                        ExpectOpts::default(),
                        false,
                        false,
                        Some(inp),
                        latest_screen_gen,
                        Some(&target),
                    )
                    .await;
            }
        }
        // 最后一步是不是需要查弹窗的操作
        let mut check = false;
        let mut step_reports: Vec<BatchStepReport> = Vec::with_capacity(total);
        let mut completed_steps: usize = 0;
        let mut branch_skipped: usize = 0;
        let mut vars: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        let mut tree_clean = false;
        let mut screen_may_move = false;
        let mut any_dry_run = false;

        let mut stack: Vec<batch::IndexedStep> = batch::index_steps(steps).into_iter().rev().collect();
        let remaining_count =
            |s: &[batch::IndexedStep]| -> usize { s.iter().map(batch::IndexedStep::node_count).sum() };

        #[allow(clippy::too_many_arguments)]
        let build_stop_input = |step_reports: Vec<BatchStepReport>,
                                vars: std::collections::BTreeMap<String, String>,
                                completed_steps: usize,
                                skipped_steps: usize,
                                failed_step: usize,
                                stopped_reason: &'static str,
                                stage: Option<FailureStage>,
                                stale_screen: bool,
                                expected_screen_gen: Option<u64>,
                                latest_screen_gen: Option<u64>|
         -> InputResult {
            debug_assert_eq!(completed_steps + 1 + skipped_steps, total);
            let delivery = aggregate_batch_delivery(&step_reports);
            let dry_run = delivery == Delivery::NotSent && step_reports.iter().any(|s| s.status == "dry_run");
            InputResult {
                delivery,
                stage,
                field: None,
                paste_prompt_unconfirmed: false,
                stale_screen,
                dry_run,
                expected_screen_gen,
                screen_gen: latest_screen_gen,
                expectation: None,
                batch: Some(BatchSummary {
                    total_steps: total,
                    completed_steps,
                    skipped_steps,
                    failed_step: Some(failed_step),
                    stopped_reason: Some(stopped_reason),
                    one_gesture,
                    steps: step_reports,
                    vars,
                }),
            }
        };

        while let Some(indexed) = stack.pop() {
            let n = indexed.id;
            let rem = remaining_count(&stack);
            match indexed.kind {
                batch::IndexedStepKind::Wait(d) => {
                    if let Some(expected) = guard.as_ref().filter(|g| !g.fresh).and_then(|g| g.app.as_deref()) {
                        // looks only: a phone that locked itself meanwhile isn't unlocked for a wait
                        let stopped = match self.query_foreground_app(&target, true).await {
                            Ok((current, _, sg)) if current.eq_ignore_ascii_case(expected) => {
                                if let Some(sg) = sg {
                                    latest_screen_gen = Some(sg);
                                }
                                None
                            }
                            Ok((current, _, sg)) => {
                                if let Some(sg) = sg {
                                    latest_screen_gen = Some(sg);
                                }
                                Some((
                                    "app_changed",
                                    ictl_l10n::trf!(
                                        "第 {n} 步前检测到前台 App 已变为 {current}(原为 {expected}),已中止,包括第 {n} 步在内共 {} 步没有执行",
                                        "Foreground app changed to {current} (was {expected}) before step {n}; stopped, {} remaining step(s) didn't run",
                                        rem + 1
                                    ),
                                ))
                            }
                            Err(message) => Some((
                                "step_error",
                                ictl_l10n::trf!(
                                    "第 {n} 步前检查前台 App 失败({message}),已中止,包括第 {n} 步在内共 {} 步没有执行",
                                    "Failed to check foreground app before step {n} ({message}); stopped, {} remaining step(s) didn't run",
                                    rem + 1
                                ),
                            )),
                        };
                        if let Some((reason, line)) = stopped {
                            lines.push(line);
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "wait".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                reason,
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    true,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    }
                    tokio::time::sleep(d).await;
                    completed_steps += 1;
                    tree_clean = false;
                    if !d.is_zero() {
                        screen_may_move = true;
                    }
                    step_reports.push(BatchStepReport {
                        step: n,
                        tool: "wait".into(),
                        status: "ok",
                        delivery: Delivery::NotSent,
                        screen_gen: None,
                    });
                    lines.push(ictl_l10n::trf!("{n}. wait → 等了 {} 秒", "{n}. wait → waited {} s", d.as_secs_f64()));
                    // it gives an app time to crash or redirect
                    if let Some(g) = &mut guard {
                        g.fresh = false;
                    }
                }
                batch::IndexedStepKind::TemplatedWait { args: raw_args } => {
                    let d = match batch::resolve_wait_step(&raw_args, &vars) {
                        Ok(d) => d,
                        Err(err) => {
                            let msg = err.message();
                            lines.push(ictl_l10n::trf!("{n}. wait → 出错:{msg}", "{n}. wait → error: {msg}"));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "wait".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                err.stopped_reason(),
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    };
                    stack.push(batch::IndexedStep { id: n, kind: batch::IndexedStepKind::Wait(d) });
                }
                batch::IndexedStepKind::Assert(assert_step) => {
                    let (selector, el_state, timeout_ms) = match batch::resolve_assert_step(&assert_step, &vars) {
                        Ok(v) => v,
                        Err(err) => {
                            let msg = err.message();
                            lines.push(ictl_l10n::trf!("{n}. assert → 出错:{msg}", "{n}. assert → error: {msg}"));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "assert".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                err.stopped_reason(),
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    };
                    let req = if timeout_ms == 0 {
                        let max_age_ms = if reuse && tree_clean { BATCH_REUSE_MS } else { 0 };
                        selector.to_query_request(max_age_ms)
                    } else {
                        match el_state {
                            batch::ElementState::Present => Request::WaitFor {
                                text: selector.text.clone(),
                                timeout_ms,
                                selector: selector.selector.clone(),
                            },
                            batch::ElementState::Absent => Request::WaitForDisappearance {
                                text: selector.text.clone(),
                                timeout_ms,
                                selector: selector.selector.clone(),
                            },
                        }
                    };
                    if guard.as_ref().is_some_and(|g| g.refuses_after_lock(&req)) {
                        lines.push(ictl_l10n::trf!(
                            "锁屏后无法保证第 {n} 步(assert)仍在预期前台 App 中,已中止,包括第 {n} 步在内共 {} 步没有执行",
                            "Cannot guarantee the foreground app for step {n} (assert) after locking the phone; stopped, {} remaining step(s) didn't run",
                            rem + 1
                        ));
                        step_reports.push(BatchStepReport {
                            step: n,
                            tool: "assert".into(),
                            status: "error",
                            delivery: Delivery::NotSent,
                            screen_gen: None,
                        });
                        let inp = build_stop_input(
                            step_reports,
                            vars,
                            completed_steps,
                            branch_skipped + rem,
                            n,
                            "after_lock",
                            Some(FailureStage::Preflight),
                            false,
                            None,
                            latest_screen_gen,
                        );
                        return self
                            .finish(
                                Err(lines.join("\n")),
                                then,
                                ExpectOpts::default(),
                                false,
                                false,
                                Some(inp),
                                latest_screen_gen,
                                Some(&target),
                            )
                            .await;
                    }
                    let expect_app = guard.as_ref().and_then(|g| g.expect_for(&req, n == 1));
                    let step_expect_sg = pending_screen_gen.take();
                    let resp = self.call_on_guarded(&req, Some(&target), expect_app, step_expect_sg).await;
                    let step_sg = resp.screen_gen();
                    if let Some(sg) = step_sg {
                        latest_screen_gen = Some(sg);
                    }
                    if timeout_ms == 0 {
                        match resp {
                            Response::Text {
                                text,
                                data: Some(protocol::Data::Element { element, absence_unverified }),
                                ..
                            } => {
                                tree_clean = true;
                                if let Some(g) = &mut guard {
                                    g.fresh = false;
                                }
                                let passed = match el_state {
                                    batch::ElementState::Present => element.is_some(),
                                    batch::ElementState::Absent => element.is_none() && !absence_unverified,
                                };
                                if passed {
                                    if step_expect_sg.is_some() {
                                        pending_screen_gen = step_sg;
                                    }
                                    completed_steps += 1;
                                    step_reports.push(BatchStepReport {
                                        step: n,
                                        tool: "assert".into(),
                                        status: "ok",
                                        delivery: Delivery::NotSent,
                                        screen_gen: step_sg,
                                    });
                                    lines.push(ictl_l10n::trf!(
                                        "{n}. assert({}) → 通过 ({text})",
                                        "{n}. assert({}) → passed ({text})",
                                        el_state.as_str()
                                    ));
                                } else {
                                    lines.push(ictl_l10n::trf!(
                                        "{n}. assert({}) → 断言失败 ({text})",
                                        "{n}. assert({}) → assertion failed ({text})",
                                        el_state.as_str()
                                    ));
                                    if rem > 0 {
                                        lines.push(ictl_l10n::trf!(
                                            "第 {n} 步断言失败,后面 {rem} 步没有执行",
                                            "Step {n} assertion failed, the remaining {rem} step(s) didn't run"
                                        ));
                                    }
                                    step_reports.push(BatchStepReport {
                                        step: n,
                                        tool: "assert".into(),
                                        status: "assertion_failed",
                                        delivery: Delivery::NotSent,
                                        screen_gen: step_sg,
                                    });
                                    let inp = build_stop_input(
                                        step_reports,
                                        vars,
                                        completed_steps,
                                        branch_skipped + rem,
                                        n,
                                        "assertion_failed",
                                        Some(FailureStage::Readback),
                                        false,
                                        None,
                                        latest_screen_gen,
                                    );
                                    return self
                                        .finish(
                                            Err(lines.join("\n")),
                                            then,
                                            ExpectOpts::default(),
                                            false,
                                            screen_may_move,
                                            Some(inp),
                                            latest_screen_gen,
                                            Some(&target),
                                        )
                                        .await;
                                }
                            }
                            Response::Error { message, failure, .. } => {
                                let stale = failure.is_some_and(|f| f.stale_screen);
                                let stopped_reason = if stale {
                                    "stale_screen"
                                } else if is_app_changed_error(expect_app, failure, &message) {
                                    "app_changed"
                                } else {
                                    "step_error"
                                };
                                lines.push(ictl_l10n::trf!(
                                    "{n}. assert → 出错:{message}",
                                    "{n}. assert → error: {message}"
                                ));
                                if rem > 0 {
                                    lines.push(ictl_l10n::trf!(
                                        "第 {n} 步出错,后面 {rem} 步没有执行",
                                        "Step {n} failed, the remaining {rem} step(s) didn't run"
                                    ));
                                }
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "assert".into(),
                                    status: "error",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem,
                                    n,
                                    stopped_reason,
                                    failure.map(|f| f.stage).or(Some(FailureStage::Reply)),
                                    stale,
                                    stale.then_some(step_expect_sg).flatten(),
                                    latest_screen_gen,
                                );
                                let (finish_then, finish_alert, finish_settle) = if stale {
                                    (ThenOpts { then: Then::None, settle_ms: 0 }, false, false)
                                } else {
                                    (then, false, screen_may_move)
                                };
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        finish_then,
                                        ExpectOpts::default(),
                                        finish_alert,
                                        finish_settle,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                            _ => {
                                let msg = ictl_l10n::tr!(
                                    "守护进程返回了缺少元素数据的意外响应",
                                    "Daemon returned an unexpected response without element data"
                                );
                                lines.push(ictl_l10n::trf!("{n}. assert → 出错:{msg}", "{n}. assert → error: {msg}"));
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "assert".into(),
                                    status: "error",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem,
                                    n,
                                    "step_error",
                                    Some(FailureStage::Reply),
                                    false,
                                    None,
                                    latest_screen_gen,
                                );
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        then,
                                        ExpectOpts::default(),
                                        false,
                                        screen_may_move,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                        }
                    } else {
                        match resp {
                            Response::Text { text, .. } => {
                                tree_clean = true;
                                if let Some(g) = &mut guard {
                                    g.fresh = false;
                                }
                                if step_expect_sg.is_some() {
                                    pending_screen_gen = step_sg;
                                }
                                completed_steps += 1;
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "assert".into(),
                                    status: "ok",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                lines.push(format!("{n}. assert → {text}"));
                            }
                            Response::Error { message, failure, .. } => {
                                let stale = failure.is_some_and(|f| f.stale_screen);
                                let app_changed = is_app_changed_error(expect_app, failure, &message);
                                let preflight_or_connect = failure.is_some_and(|f| {
                                    matches!(f.stage, FailureStage::Preflight | FailureStage::Connect)
                                });
                                let (status, stopped_reason, stage) = if stale {
                                    ("error", "stale_screen", Some(FailureStage::Preflight))
                                } else if app_changed {
                                    ("error", "app_changed", Some(FailureStage::Preflight))
                                } else if preflight_or_connect {
                                    ("error", "step_error", failure.map(|f| f.stage))
                                } else {
                                    ("assertion_failed", "assertion_failed", Some(FailureStage::Readback))
                                };
                                lines.push(if status == "assertion_failed" {
                                    ictl_l10n::trf!(
                                        "{n}. assert({}) → 断言失败:{message}",
                                        "{n}. assert({}) → assertion failed: {message}",
                                        el_state.as_str()
                                    )
                                } else {
                                    ictl_l10n::trf!("{n}. assert → 出错:{message}", "{n}. assert → error: {message}")
                                });
                                if rem > 0 {
                                    lines.push(ictl_l10n::trf!(
                                        "第 {n} 步中止,后面 {rem} 步没有执行",
                                        "Step {n} stopped, the remaining {rem} step(s) didn't run"
                                    ));
                                }
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "assert".into(),
                                    status,
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem,
                                    n,
                                    stopped_reason,
                                    stage,
                                    stale,
                                    stale.then_some(step_expect_sg).flatten(),
                                    latest_screen_gen,
                                );
                                let (finish_then, finish_alert, finish_settle) = if stale {
                                    (ThenOpts { then: Then::None, settle_ms: 0 }, false, false)
                                } else {
                                    (then, false, screen_may_move)
                                };
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        finish_then,
                                        ExpectOpts::default(),
                                        finish_alert,
                                        finish_settle,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                            Response::Image { .. } => {
                                let msg = ictl_l10n::tr!(
                                    "断言等待返回了意外的图像响应",
                                    "Unexpected image response from assert wait"
                                );
                                lines.push(ictl_l10n::trf!("{n}. assert → 出错:{msg}", "{n}. assert → error: {msg}"));
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "assert".into(),
                                    status: "error",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem,
                                    n,
                                    "step_error",
                                    Some(FailureStage::Reply),
                                    false,
                                    None,
                                    latest_screen_gen,
                                );
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        then,
                                        ExpectOpts::default(),
                                        false,
                                        screen_may_move,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                        }
                    }
                }
                batch::IndexedStepKind::When { condition, then_steps, else_steps } => {
                    let then_count: usize = then_steps.iter().map(batch::IndexedStep::node_count).sum();
                    let else_count: usize = else_steps.iter().map(batch::IndexedStep::node_count).sum();
                    let rem_with_branches = rem + then_count + else_count;
                    let (selector, el_state) = match batch::resolve_when_condition(&condition, &vars) {
                        Ok(v) => v,
                        Err(err) => {
                            let msg = err.message();
                            lines.push(ictl_l10n::trf!("{n}. when → 出错:{msg}", "{n}. when → error: {msg}"));
                            if rem_with_branches > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem_with_branches} 步没有执行",
                                    "Step {n} failed, the remaining {rem_with_branches} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "when".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem_with_branches,
                                n,
                                err.stopped_reason(),
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    };
                    let max_age_ms = if reuse && tree_clean { BATCH_REUSE_MS } else { 0 };
                    let req = selector.to_query_request(max_age_ms);
                    if guard.as_ref().is_some_and(|g| g.refuses_after_lock(&req)) {
                        lines.push(ictl_l10n::trf!(
                            "锁屏后无法保证第 {n} 步(when)仍在预期前台 App 中,已中止,包括第 {n} 步在内共 {} 步没有执行",
                            "Cannot guarantee the foreground app for step {n} (when) after locking the phone; stopped, {} remaining step(s) didn't run",
                            rem_with_branches + 1
                        ));
                        step_reports.push(BatchStepReport {
                            step: n,
                            tool: "when".into(),
                            status: "error",
                            delivery: Delivery::NotSent,
                            screen_gen: None,
                        });
                        let inp = build_stop_input(
                            step_reports,
                            vars,
                            completed_steps,
                            branch_skipped + rem_with_branches,
                            n,
                            "after_lock",
                            Some(FailureStage::Preflight),
                            false,
                            None,
                            latest_screen_gen,
                        );
                        return self
                            .finish(
                                Err(lines.join("\n")),
                                then,
                                ExpectOpts::default(),
                                false,
                                false,
                                Some(inp),
                                latest_screen_gen,
                                Some(&target),
                            )
                            .await;
                    }
                    let expect_app = guard.as_ref().and_then(|g| g.expect_for(&req, n == 1));
                    let step_expect_sg = pending_screen_gen.take();
                    let resp = self.call_on_guarded(&req, Some(&target), expect_app, step_expect_sg).await;
                    let step_sg = resp.screen_gen();
                    if let Some(sg) = step_sg {
                        latest_screen_gen = Some(sg);
                    }
                    match resp {
                        Response::Text {
                            text,
                            data: Some(protocol::Data::Element { element, absence_unverified }),
                            ..
                        } => {
                            tree_clean = true;
                            if let Some(g) = &mut guard {
                                g.fresh = false;
                            }
                            // An unverified miss cannot justify taking an `absent` branch OR an `else` branch on
                            // `present` (both assert the element is absent). `when(present)` without `else_steps`
                            // stays `unmatched` so optional guards still work on long incomplete pages.
                            if element.is_none()
                                && absence_unverified
                                && (el_state == batch::ElementState::Absent || !else_steps.is_empty())
                            {
                                lines.push(ictl_l10n::trf!(
                                    "{n}. when({}) → 无法确认元素是否存在:{text}",
                                    "{n}. when({}) → element lookup unverified: {text}",
                                    el_state.as_str()
                                ));
                                if rem_with_branches > 0 {
                                    lines.push(ictl_l10n::trf!(
                                        "第 {n} 步出错,后面 {rem_with_branches} 步没有执行",
                                        "Step {n} failed, the remaining {rem_with_branches} step(s) didn't run"
                                    ));
                                }
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool: "when".into(),
                                    status: "error",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem_with_branches,
                                    n,
                                    "step_error",
                                    Some(FailureStage::Readback),
                                    false,
                                    None,
                                    latest_screen_gen,
                                );
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        then,
                                        ExpectOpts::default(),
                                        false,
                                        screen_may_move,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                            if step_expect_sg.is_some() {
                                pending_screen_gen = step_sg;
                            }
                            let matched = match el_state {
                                batch::ElementState::Present => element.is_some(),
                                batch::ElementState::Absent => element.is_none(),
                            };
                            completed_steps += 1;
                            let status = if matched { "matched" } else { "unmatched" };
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "when".into(),
                                status,
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            lines.push(ictl_l10n::trf!(
                                "{n}. when({}) → {status} ({text})",
                                "{n}. when({}) → {status} ({text})",
                                el_state.as_str()
                            ));
                            if matched {
                                branch_skipped += else_count;
                                stack.extend(then_steps.into_iter().rev());
                            } else {
                                branch_skipped += then_count;
                                stack.extend(else_steps.into_iter().rev());
                            }
                        }
                        Response::Error { message, failure, .. } => {
                            let stale = failure.is_some_and(|f| f.stale_screen);
                            let stopped_reason = if stale {
                                "stale_screen"
                            } else if is_app_changed_error(expect_app, failure, &message) {
                                "app_changed"
                            } else {
                                "step_error"
                            };
                            lines.push(ictl_l10n::trf!("{n}. when → 出错:{message}", "{n}. when → error: {message}"));
                            if rem_with_branches > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem_with_branches} 步没有执行",
                                    "Step {n} failed, the remaining {rem_with_branches} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "when".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem_with_branches,
                                n,
                                stopped_reason,
                                failure.map(|f| f.stage).or(Some(FailureStage::Reply)),
                                stale,
                                stale.then_some(step_expect_sg).flatten(),
                                latest_screen_gen,
                            );
                            let (finish_then, finish_alert, finish_settle) = if stale {
                                (ThenOpts { then: Then::None, settle_ms: 0 }, false, false)
                            } else {
                                (then, false, screen_may_move)
                            };
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    finish_then,
                                    ExpectOpts::default(),
                                    finish_alert,
                                    finish_settle,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                        _ => {
                            let msg = ictl_l10n::tr!(
                                "守护进程返回了缺少元素数据的意外响应",
                                "Daemon returned an unexpected response without element data"
                            );
                            lines.push(ictl_l10n::trf!("{n}. when → 出错:{msg}", "{n}. when → error: {msg}"));
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "when".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem_with_branches,
                                n,
                                "step_error",
                                Some(FailureStage::Reply),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    }
                }
                batch::IndexedStepKind::ReadField(rf) => {
                    let selector = match batch::resolve_read_field_selector(&rf.selector, &vars) {
                        Ok(s) => s,
                        Err(err) => {
                            let msg = err.message();
                            lines.push(ictl_l10n::trf!(
                                "{n}. read_field → 出错:{msg}",
                                "{n}. read_field → error: {msg}"
                            ));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "read_field".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                err.stopped_reason(),
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    };
                    let max_age_ms = if reuse && tree_clean { BATCH_REUSE_MS } else { 0 };
                    let req = selector.to_query_request(max_age_ms);
                    if guard.as_ref().is_some_and(|g| g.refuses_after_lock(&req)) {
                        lines.push(ictl_l10n::trf!(
                            "锁屏后无法保证第 {n} 步(read_field)仍在预期前台 App 中,已中止,包括第 {n} 步在内共 {} 步没有执行",
                            "Cannot guarantee the foreground app for step {n} (read_field) after locking the phone; stopped, {} remaining step(s) didn't run",
                            rem + 1
                        ));
                        step_reports.push(BatchStepReport {
                            step: n,
                            tool: "read_field".into(),
                            status: "error",
                            delivery: Delivery::NotSent,
                            screen_gen: None,
                        });
                        let inp = build_stop_input(
                            step_reports,
                            vars,
                            completed_steps,
                            branch_skipped + rem,
                            n,
                            "after_lock",
                            Some(FailureStage::Preflight),
                            false,
                            None,
                            latest_screen_gen,
                        );
                        return self
                            .finish(
                                Err(lines.join("\n")),
                                then,
                                ExpectOpts::default(),
                                false,
                                false,
                                Some(inp),
                                latest_screen_gen,
                                Some(&target),
                            )
                            .await;
                    }
                    let expect_app = guard.as_ref().and_then(|g| g.expect_for(&req, n == 1));
                    let step_expect_sg = pending_screen_gen.take();
                    let resp = self.call_on_guarded(&req, Some(&target), expect_app, step_expect_sg).await;
                    let step_sg = resp.screen_gen();
                    if let Some(sg) = step_sg {
                        latest_screen_gen = Some(sg);
                    }
                    match resp {
                        Response::Text { text, data: Some(protocol::Data::Element { element, .. }), .. } => {
                            tree_clean = true;
                            if let Some(g) = &mut guard {
                                g.fresh = false;
                            }
                            match element {
                                Some(hit) => match batch::extract_field(&hit, rf.field) {
                                    Ok(val) => {
                                        if step_expect_sg.is_some() {
                                            pending_screen_gen = step_sg;
                                        }
                                        vars.insert(rf.into.clone(), val.clone());
                                        completed_steps += 1;
                                        step_reports.push(BatchStepReport {
                                            step: n,
                                            tool: "read_field".into(),
                                            status: "ok",
                                            delivery: Delivery::NotSent,
                                            screen_gen: step_sg,
                                        });
                                        lines.push(format!("{n}. read_field → {} = {:?}", rf.into, val));
                                    }
                                    Err(err) => {
                                        let msg = err.message();
                                        lines.push(ictl_l10n::trf!(
                                            "{n}. read_field → 出错:{msg}",
                                            "{n}. read_field → error: {msg}"
                                        ));
                                        if rem > 0 {
                                            lines.push(ictl_l10n::trf!(
                                                "第 {n} 步出错,后面 {rem} 步没有执行",
                                                "Step {n} failed, the remaining {rem} step(s) didn't run"
                                            ));
                                        }
                                        step_reports.push(BatchStepReport {
                                            step: n,
                                            tool: "read_field".into(),
                                            status: "error",
                                            delivery: Delivery::NotSent,
                                            screen_gen: step_sg,
                                        });
                                        let stage = if matches!(err, batch::ExtractError::SecretFieldRedacted) {
                                            FailureStage::Preflight
                                        } else {
                                            FailureStage::Readback
                                        };
                                        let inp = build_stop_input(
                                            step_reports,
                                            vars,
                                            completed_steps,
                                            branch_skipped + rem,
                                            n,
                                            err.stopped_reason(),
                                            Some(stage),
                                            false,
                                            None,
                                            latest_screen_gen,
                                        );
                                        return self
                                            .finish(
                                                Err(lines.join("\n")),
                                                then,
                                                ExpectOpts::default(),
                                                false,
                                                screen_may_move,
                                                Some(inp),
                                                latest_screen_gen,
                                                Some(&target),
                                            )
                                            .await;
                                    }
                                },
                                None if rf.required => {
                                    lines.push(format!("{n}. read_field → {text}"));
                                    if rem > 0 {
                                        lines.push(ictl_l10n::trf!(
                                            "第 {n} 步未找到目标元素,后面 {rem} 步没有执行",
                                            "Step {n} did not find the target element, the remaining {rem} step(s) didn't run"
                                        ));
                                    }
                                    step_reports.push(BatchStepReport {
                                        step: n,
                                        tool: "read_field".into(),
                                        status: "missed",
                                        delivery: Delivery::NotSent,
                                        screen_gen: step_sg,
                                    });
                                    let inp = build_stop_input(
                                        step_reports,
                                        vars,
                                        completed_steps,
                                        branch_skipped + rem,
                                        n,
                                        "not_found",
                                        Some(FailureStage::Preflight),
                                        false,
                                        None,
                                        latest_screen_gen,
                                    );
                                    return self
                                        .finish(
                                            Err(lines.join("\n")),
                                            then,
                                            ExpectOpts::default(),
                                            false,
                                            screen_may_move,
                                            Some(inp),
                                            latest_screen_gen,
                                            Some(&target),
                                        )
                                        .await;
                                }
                                None => {
                                    let val = if rf.default_templated {
                                        match batch::interpolate_text(&rf.default, &vars) {
                                            Ok(v) => v,
                                            Err(err) => {
                                                let msg = err.message();
                                                lines.push(ictl_l10n::trf!(
                                                    "{n}. read_field → 出错:{msg}",
                                                    "{n}. read_field → error: {msg}"
                                                ));
                                                if rem > 0 {
                                                    lines.push(ictl_l10n::trf!(
                                                        "第 {n} 步出错,后面 {rem} 步没有执行",
                                                        "Step {n} failed, the remaining {rem} step(s) didn't run"
                                                    ));
                                                }
                                                step_reports.push(BatchStepReport {
                                                    step: n,
                                                    tool: "read_field".into(),
                                                    status: "error",
                                                    delivery: Delivery::NotSent,
                                                    screen_gen: step_sg,
                                                });
                                                let inp = build_stop_input(
                                                    step_reports,
                                                    vars,
                                                    completed_steps,
                                                    branch_skipped + rem,
                                                    n,
                                                    err.stopped_reason(),
                                                    Some(FailureStage::Preflight),
                                                    false,
                                                    None,
                                                    latest_screen_gen,
                                                );
                                                return self
                                                    .finish(
                                                        Err(lines.join("\n")),
                                                        then,
                                                        ExpectOpts::default(),
                                                        false,
                                                        screen_may_move,
                                                        Some(inp),
                                                        latest_screen_gen,
                                                        Some(&target),
                                                    )
                                                    .await;
                                            }
                                        }
                                    } else {
                                        rf.default.clone()
                                    };
                                    let len = val.chars().count();
                                    if len > BATCH_MAX_VAR_CHARS {
                                        let err = batch::ExtractError::VarTooLong { len };
                                        let msg = err.message();
                                        lines.push(ictl_l10n::trf!(
                                            "{n}. read_field → 出错:{msg}",
                                            "{n}. read_field → error: {msg}"
                                        ));
                                        step_reports.push(BatchStepReport {
                                            step: n,
                                            tool: "read_field".into(),
                                            status: "error",
                                            delivery: Delivery::NotSent,
                                            screen_gen: step_sg,
                                        });
                                        let inp = build_stop_input(
                                            step_reports,
                                            vars,
                                            completed_steps,
                                            branch_skipped + rem,
                                            n,
                                            err.stopped_reason(),
                                            Some(FailureStage::Readback),
                                            false,
                                            None,
                                            latest_screen_gen,
                                        );
                                        return self
                                            .finish(
                                                Err(lines.join("\n")),
                                                then,
                                                ExpectOpts::default(),
                                                false,
                                                screen_may_move,
                                                Some(inp),
                                                latest_screen_gen,
                                                Some(&target),
                                            )
                                            .await;
                                    }
                                    if step_expect_sg.is_some() {
                                        pending_screen_gen = step_sg;
                                    }
                                    vars.insert(rf.into.clone(), val.clone());
                                    completed_steps += 1;
                                    step_reports.push(BatchStepReport {
                                        step: n,
                                        tool: "read_field".into(),
                                        status: "defaulted",
                                        delivery: Delivery::NotSent,
                                        screen_gen: step_sg,
                                    });
                                    lines.push(format!("{n}. read_field → {} = {:?} (default)", rf.into, val));
                                }
                            }
                        }
                        Response::Error { message, failure, .. } => {
                            let stale = failure.is_some_and(|f| f.stale_screen);
                            let stopped_reason = if stale {
                                "stale_screen"
                            } else if is_app_changed_error(expect_app, failure, &message) {
                                "app_changed"
                            } else {
                                "step_error"
                            };
                            lines.push(ictl_l10n::trf!(
                                "{n}. read_field → 出错:{message}",
                                "{n}. read_field → error: {message}"
                            ));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "read_field".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                stopped_reason,
                                failure.map(|f| f.stage).or(Some(FailureStage::Reply)),
                                stale,
                                stale.then_some(step_expect_sg).flatten(),
                                latest_screen_gen,
                            );
                            let (finish_then, finish_alert, finish_settle) = if stale {
                                (ThenOpts { then: Then::None, settle_ms: 0 }, false, false)
                            } else {
                                (then, false, screen_may_move)
                            };
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    finish_then,
                                    ExpectOpts::default(),
                                    finish_alert,
                                    finish_settle,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                        _ => {
                            let msg = ictl_l10n::tr!(
                                "守护进程返回了缺少元素数据的意外响应",
                                "Daemon returned an unexpected response without element data"
                            );
                            lines.push(ictl_l10n::trf!(
                                "{n}. read_field → 出错:{msg}",
                                "{n}. read_field → error: {msg}"
                            ));
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: "read_field".into(),
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                "step_error",
                                Some(FailureStage::Reply),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    }
                }
                batch::IndexedStepKind::TemplatedRequest { tool, args: raw_args, reuse: step_reuse } => {
                    let req = match batch::resolve_request_step(&tool, &raw_args, step_reuse, &vars) {
                        Ok(req) => req,
                        Err(err) => {
                            let msg = err.message();
                            lines.push(ictl_l10n::trf!("{n}. {tool} → 出错:{msg}", "{n}. {tool} → error: {msg}"));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool,
                                status: "error",
                                delivery: Delivery::NotSent,
                                screen_gen: latest_screen_gen,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                err.stopped_reason(),
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    };
                    stack.push(batch::IndexedStep { id: n, kind: batch::IndexedStepKind::Request { tool, req } });
                }
                batch::IndexedStepKind::Request { tool, req } => {
                    if guard.as_ref().is_some_and(|g| g.refuses_after_lock(&req)) {
                        lines.push(ictl_l10n::trf!(
                            "锁屏后无法保证第 {n} 步({tool})仍在预期前台 App 中,已中止,包括第 {n} 步在内共 {} 步没有执行",
                            "Cannot guarantee the foreground app for step {n} ({tool}) after locking the phone; stopped, {} remaining step(s) didn't run",
                            rem + 1
                        ));
                        step_reports.push(BatchStepReport {
                            step: n,
                            tool,
                            status: "error",
                            delivery: Delivery::NotSent,
                            screen_gen: None,
                        });
                        let inp = build_stop_input(
                            step_reports,
                            vars,
                            completed_steps,
                            branch_skipped + rem,
                            n,
                            "after_lock",
                            Some(FailureStage::Preflight),
                            false,
                            None,
                            latest_screen_gen,
                        );
                        return self
                            .finish(
                                Err(lines.join("\n")),
                                then,
                                ExpectOpts::default(),
                                false,
                                false,
                                Some(inp),
                                latest_screen_gen,
                                Some(&target),
                            )
                            .await;
                    }
                    // checked by the daemon under the device lock the step then runs under, so nothing gets in between
                    let expect_app = guard.as_ref().and_then(|g| g.expect_for(&req, n == 1));
                    let step_expect_sg = pending_screen_gen.take();
                    let resp = self.call_on_guarded(&req, Some(&target), expect_app, step_expect_sg).await;
                    let step_sg = resp.screen_gen();
                    if let Some(sg) = step_sg {
                        latest_screen_gen = Some(sg);
                    }
                    let step_delivery = batch_step_delivery(&req, &resp);
                    match resp {
                        // 按名字没点到（toolkit 兼容：单独调用时是普通结果）在批量里要停下：后面的步骤都建立在它点中的前提上
                        Response::Text { text, outcome, .. }
                            if tool == "iphone_tap_element" && tap_missed(outcome.as_deref()) =>
                        {
                            lines.push(format!("{n}. {tool} → {text}"));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步没点到,后面 {rem} 步没有执行",
                                    "Step {n} tapped nothing, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool,
                                status: "missed",
                                delivery: Delivery::NotSent,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                "tap_missed",
                                Some(FailureStage::Preflight),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    false,
                                    screen_may_move,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                        Response::Text { mut text, .. } if step_delivery == Delivery::Unknown => {
                            add_delivery_hint(&mut text, Delivery::Unknown);
                            lines.push(format!("{n}. {tool} → {text}"));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步投递结果不确定,已中止,后面 {rem} 步没有执行",
                                    "Step {n} delivery is unknown; stopped, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool,
                                status: "error",
                                delivery: Delivery::Unknown,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                "delivery_unknown",
                                Some(FailureStage::Unknown),
                                false,
                                None,
                                latest_screen_gen,
                            );
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    then,
                                    ExpectOpts::default(),
                                    true,
                                    true,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                        Response::Text { text, outcome, .. } => {
                            let is_dry = outcome.as_deref().is_some_and(|o| o.dry_run);
                            if is_dry {
                                any_dry_run = true;
                                check = false;
                                lines.push(format!("{n}. {tool} → {text}"));
                                if step_expect_sg.is_some() {
                                    pending_screen_gen = step_sg;
                                }
                                completed_steps += 1;
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool,
                                    status: "dry_run",
                                    delivery: Delivery::NotSent,
                                    screen_gen: step_sg,
                                });
                                continue;
                            }
                            if req.is_device_action() {
                                tree_clean = false;
                                if step_delivery != Delivery::NotSent {
                                    screen_may_move = true;
                                }
                            } else if matches!(req, Request::WaitFor { .. } | Request::WaitForDisappearance { .. }) {
                                tree_clean = true;
                            }
                            check = needs_alert_check(&req, outcome.as_deref());
                            lines.push(format!("{n}. {tool} → {text}"));
                            let on_course = guard.as_mut().is_none_or(|g| g.after(&req, outcome.as_deref()));
                            if !on_course && rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步切换 App 未确认生效(被弹窗挡住或目标未到达前台),已中止,后面 {rem} 步没有执行",
                                    "Step {n} did not confirm switching apps (blocked by an alert or target not in foreground); stopped, the remaining {rem} step(s) didn't run"
                                ));
                                step_reports.push(BatchStepReport {
                                    step: n,
                                    tool,
                                    status: "error",
                                    delivery: step_delivery,
                                    screen_gen: step_sg,
                                });
                                let inp = build_stop_input(
                                    step_reports,
                                    vars,
                                    completed_steps,
                                    branch_skipped + rem,
                                    n,
                                    "app_switch_unconfirmed",
                                    Some(FailureStage::Readback),
                                    false,
                                    None,
                                    latest_screen_gen,
                                );
                                return self
                                    .finish(
                                        Err(lines.join("\n")),
                                        then,
                                        ExpectOpts::default(),
                                        check,
                                        screen_may_move,
                                        Some(inp),
                                        latest_screen_gen,
                                        Some(&target),
                                    )
                                    .await;
                            }
                            if step_expect_sg.is_some() {
                                pending_screen_gen = step_sg;
                            }
                            completed_steps += 1;
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool,
                                status: "ok",
                                delivery: step_delivery,
                                screen_gen: step_sg,
                            });
                        }
                        Response::Image { caption, .. } => {
                            if step_expect_sg.is_some() {
                                pending_screen_gen = step_sg;
                            }
                            completed_steps += 1;
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool: tool.clone(),
                                status: "ok",
                                delivery: step_delivery,
                                screen_gen: step_sg,
                            });
                            lines.push(format!("{n}. {tool} → {caption}"));
                        }
                        Response::Error { mut message, failure, .. } => {
                            let stale = failure.is_some_and(|f| f.stale_screen);
                            if step_delivery == Delivery::Unknown {
                                add_delivery_hint(&mut message, Delivery::Unknown);
                            }
                            lines.push(ictl_l10n::trf!(
                                "{n}. {tool} → 出错:{message}",
                                "{n}. {tool} → error: {message}"
                            ));
                            if rem > 0 {
                                lines.push(ictl_l10n::trf!(
                                    "第 {n} 步出错,后面 {rem} 步没有执行",
                                    "Step {n} failed, the remaining {rem} step(s) didn't run"
                                ));
                            }
                            let stopped_reason = if stale {
                                "stale_screen"
                            } else if step_delivery == Delivery::Unknown {
                                "delivery_unknown"
                            } else if is_app_changed_error(expect_app, failure, &message) {
                                "app_changed"
                            } else {
                                "step_error"
                            };
                            step_reports.push(BatchStepReport {
                                step: n,
                                tool,
                                status: "error",
                                delivery: step_delivery,
                                screen_gen: step_sg,
                            });
                            let inp = build_stop_input(
                                step_reports,
                                vars,
                                completed_steps,
                                branch_skipped + rem,
                                n,
                                stopped_reason,
                                failure.map(|f| f.stage).or(Some(FailureStage::Unknown)),
                                stale,
                                stale.then_some(step_expect_sg).flatten(),
                                latest_screen_gen,
                            );
                            let (finish_then, finish_alert, finish_settle) = if stale {
                                (ThenOpts { then: Then::None, settle_ms: 0 }, false, false)
                            } else {
                                (then, true, screen_may_move || step_delivery != Delivery::NotSent)
                            };
                            return self
                                .finish(
                                    Err(lines.join("\n")),
                                    finish_then,
                                    ExpectOpts::default(),
                                    finish_alert,
                                    finish_settle,
                                    Some(inp),
                                    latest_screen_gen,
                                    Some(&target),
                                )
                                .await;
                        }
                    }
                }
            }
        }
        debug_assert_eq!(completed_steps + branch_skipped, total);
        let delivery = aggregate_batch_delivery(&step_reports);
        let batch_dry_run = any_dry_run && delivery == Delivery::NotSent;
        let (final_expect, dry_expectation) = if batch_dry_run && !expect.is_empty() {
            (
                ExpectOpts::default(),
                Some(ExpectationReport {
                    passed: false,
                    expect_text: expect.expect_text,
                    expect_disappeared: expect.expect_disappeared,
                    reason: None,
                    skipped: Some("dry_run"),
                }),
            )
        } else {
            (expect, None)
        };
        let inp = InputResult {
            delivery,
            stage: None,
            field: None,
            paste_prompt_unconfirmed: false,
            stale_screen: false,
            dry_run: batch_dry_run,
            expected_screen_gen: None,
            screen_gen: latest_screen_gen,
            expectation: dry_expectation,
            batch: Some(BatchSummary {
                total_steps: total,
                completed_steps,
                skipped_steps: branch_skipped,
                failed_step: None,
                stopped_reason: None,
                one_gesture,
                steps: step_reports,
                vars,
            }),
        };
        self.finish(
            Ok(lines.join("\n")),
            then,
            final_expect,
            if batch_dry_run { false } else { check },
            if batch_dry_run { false } else { screen_may_move },
            Some(inp),
            latest_screen_gen,
            Some(&target),
        )
        .await
    }
}

fn is_app_changed_error(expect_app: Option<&str>, failure: Option<protocol::ActionFailure>, message: &str) -> bool {
    expect_app.is_some()
        && failure.is_some_and(|f| f.delivery == Delivery::NotSent && f.stage == FailureStage::Preflight)
        && (message.contains("前台 App") || message.contains("Foreground app"))
}

/// Classifies delivery for a single `iphone_batch` step. Read-only queries/waits (`QueryElement` / `WaitFor` /
/// `WaitForDisappearance`) never mutate device state and always report [`Delivery::NotSent`] (even on timeout/error);
/// state-changing steps outside [`Request::reports_delivery`] (`PressButton`, `LaunchApp`, `TerminateApp`, `OpenUrl`)
/// report [`Delivery::Sent`] on `Response::Text`, and conservatively report [`Delivery::Unknown`] on `Response::Error`
/// lacking a `failure` witness.
fn batch_step_delivery(req: &Request, resp: &Response) -> Delivery {
    if matches!(
        req,
        Request::QueryElement { .. }
            | Request::WaitFor { .. }
            | Request::WaitForDisappearance { .. }
            | Request::Annotate(_)
    ) {
        return Delivery::NotSent;
    }
    match resp {
        Response::Text { outcome, .. } if outcome.as_deref().is_some_and(|o| o.dry_run) => Delivery::NotSent,
        Response::Text { outcome, .. } => match req {
            Request::TapElement { .. } if outcome.as_deref().is_some_and(|o| o.tapped_nothing) => Delivery::NotSent,
            Request::TypeText { text, submit: false } if text.is_empty() => Delivery::NotSent,
            Request::ReplaceText { .. } => outcome.as_deref().and_then(|o| o.delivery).unwrap_or(Delivery::Unknown),
            Request::Tap { .. }
            | Request::TapSequence { .. }
            | Request::TapElement { .. }
            | Request::TypeText { .. }
            | Request::Swipe { .. }
            | Request::Pinch { .. }
            | Request::LongPress { .. }
            | Request::PressButton { .. }
            | Request::LaunchApp { .. }
            | Request::TerminateApp { .. }
            | Request::OpenUrl { .. } => Delivery::Sent,
            _ => resp.delivery(req),
        },
        Response::Error { failure, .. } => failure.map_or(Delivery::Unknown, |f| f.delivery),
        Response::Image { .. } => Delivery::NotSent,
    }
}

fn aggregate_batch_delivery(steps: &[BatchStepReport]) -> Delivery {
    if steps.iter().any(|s| s.delivery == Delivery::Unknown) {
        Delivery::Unknown
    } else if steps.iter().any(|s| s.delivery == Delivery::Sent) {
        Delivery::Sent
    } else {
        Delivery::NotSent
    }
}

/// 在 stdin/stdout 上运行 MCP 服务直到客户端断开
/// The MCP server on stdin/stdout. `lease` is taken for each tool call, not for the life of the process: agents keep
/// this process running for hours, and an update has to wait only for calls under way
/// `task_token`: the task to work for, given by the caller; without it the environment's
/// ([`crate::task::join_from_env`])
pub async fn serve_stdio(socket: PathBuf, lease: Option<Lease>, task_token: Option<String>) -> anyhow::Result<()> {
    serve_stdio_with_mode(socket, lease, task_token, protocol::ControlMode::Drive).await
}

/// Like [`serve_stdio`], configuring the server's progressive safety [`protocol::ControlMode`].
pub async fn serve_stdio_with_mode(
    socket: PathBuf,
    lease: Option<Lease>,
    task_token: Option<String>,
    control_mode: protocol::ControlMode,
) -> anyhow::Result<()> {
    let task = match task_token {
        Some(t) => {
            protocol::join_task(t.trim());
            true
        }
        None => task::join_from_env(),
    };
    let running = McpServer::new_with_mode(socket, task, lease, control_mode).serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

fn observes_controlled_device(req: &Request) -> bool {
    matches!(
        req,
        Request::Status
            | Request::ListDevices { .. }
            | Request::Screenshot { .. }
            | Request::ListElements { .. }
            | Request::ElementAt { .. }
            | Request::QueryElement { .. }
            | Request::WaitFor { .. }
            | Request::WaitForDisappearance { .. }
            | Request::WaitAuth { .. }
            | Request::ListApps { .. }
            | Request::AppLogs { .. }
            | Request::CrashReports { .. }
            | Request::WebTargets
    )
}

fn prepend_switch_notice(resp: &mut Response, previous: &str, current: &str) {
    let notice = binding::device_switched_notice(previous, current);
    match resp {
        Response::Text { text, .. } => {
            if text.is_empty() {
                *text = notice;
            } else {
                *text = format!("{notice}\n{text}");
            }
        }
        Response::Image { caption, .. } => {
            if caption.is_empty() {
                *caption = notice;
            } else {
                *caption = format!("{notice}\n{caption}");
            }
        }
        Response::Error { .. } => {}
    }
}

#[cfg(test)]
mod principal_tests {
    use super::*;

    #[test]
    fn principal_store_enforces_entry_cap_and_prunes_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let state_path = tmp.path().join("mcp-devices.json");
        let devices = PrincipalDevices::load(Some(state_path.clone()));
        for i in 0..300usize {
            devices.set(&format!("fp-{i:03}"), &BoundDevice { udid: format!("UDID-{i}"), label: format!("Dev {i}") });
        }
        assert_eq!(devices.state.lock().unwrap().entries.len(), MAX_PRINCIPAL_DEVICES);
        assert_eq!(devices.persist_count.load(Ordering::SeqCst), 300);
        assert!(devices.get("fp-000").is_none(), "oldest entries must be evicted");
        let kept = devices.get("fp-299").expect("newest entries must be retained");
        let mut binding = DeviceBinding::default();
        binding.seed_inherited(kept);
        assert!(
            matches!(binding, DeviceBinding::Known { inherited: true, .. }),
            "values loaded from PrincipalDevices are marked inherited when seeded"
        );
        // Setting the exact same device again must not trigger another disk write.
        devices.set("fp-299", &BoundDevice { udid: "UDID-299".into(), label: "Dev 299".into() });
        assert_eq!(devices.persist_count.load(Ordering::SeqCst), 300, "unchanged set must skip persisting to disk");
        // Changing the device (or label) must persist.
        devices.set("fp-299", &BoundDevice { udid: "UDID-299B".into(), label: "Dev 299B".into() });
        assert_eq!(devices.persist_count.load(Ordering::SeqCst), 301);

        let reloaded = PrincipalDevices::load(Some(state_path.clone()));
        assert_eq!(reloaded.state.lock().unwrap().entries.len(), MAX_PRINCIPAL_DEVICES);
        assert_eq!(reloaded.get("fp-299").unwrap().udid, "UDID-299B");

        let active: HashSet<String> = ["fp-299".to_owned()].into_iter().collect();
        reloaded.retain(&active);
        assert_eq!(reloaded.state.lock().unwrap().entries.len(), 1);
        assert_eq!(reloaded.persist_count.load(Ordering::SeqCst), 1);
        // Repeating retain when nothing is orphaned must also skip persisting.
        reloaded.retain(&active);
        assert_eq!(reloaded.persist_count.load(Ordering::SeqCst), 1, "no-op retain must skip persisting to disk");
        let disk: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert!(disk.get("fp-299").is_some() && disk.get("fp-298").is_none());
    }
}
