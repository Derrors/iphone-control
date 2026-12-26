//! `iphone-control viewer`: a page on 127.0.0.1 to watch the phone live, act on it with the mouse, look at its
//! state, apps and elements, and hand tasks to a local AI agent (see [`crate::agent`]).
//!
//! - `GET /` the page, `GET /stream` WDA's MJPEG stream (port 9100 on the phone, over usbmuxd, read-only; repeated
//!   frames dropped), `GET /video` the same frames as H.264 when ffmpeg can encode them ([`ictl_video`]), about
//!   1/15 of the traffic.
//! - `GET /api/{info,daemon,status,devices,apps,elements}`: the daemon's answers as JSON for the page; `GET /api/alert`
//!   a system alert on the phone with its buttons (the phone's own video can leave it out, see `api::alert`).
//! - `POST /api/{tap,swipe,long_press,type,button,launch_app,terminate_app,open_url,tap_element,wait_for,select}`
//!   turn into ordinary daemon requests, so they queue with an agent's calls, get auto-unlock and follow the
//!   controlled device, exactly like an MCP tool call.
//! - `/api/agent/…`: available agents, starting a task (optionally limited to some apps), its events (server-sent events), and pause / resume /
//!   take over / hand back / stop / confirm.
//!
//! Protections, same model as `wda-bridge`: it binds to the loopback address only, every request needs a
//! loopback `Host` (against DNS rebinding), every action also needs an `Origin` of this very page and a JSON
//! content type (against other web pages posting to it), and a read whose `Sec-Fetch-Site` says another site
//! sent it is refused (reading elements unlocks the phone). Every request needs the login ([`auth`]), from this
//! machine too. With `--lan` the same port is open to the local network (see `lan`): only local-network addresses
//! may connect, and `Host` and `Origin` may also be this machine's own network names.
//!
//! The viewer follows one device, the one controlled when it starts or the one picked on the page: the picture
//! always comes from it, and every action carries its UDID ([`ictl_protocol::EXPECT_UDID`]), so the daemon
//! refuses an action once it controls another device (after `select` elsewhere, or an unplug in automatic mode)
//! instead of tapping a phone the user isn't looking at. The device handle is looked up again for each stream, so a
//! replug (new usbmuxd id) doesn't break the picture.

mod actions;
pub mod agent;
mod api;
pub mod auth;
mod events;
mod head;
mod io;
mod lan;
mod mcp;
mod peer;
mod pipe;
mod routes;
mod server;
mod stream;
pub mod tls;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use actions::{SHORT, post, updates};
use head::{
    Head, Pass, TASK_PATHS, action_allowed, fetch_site_ok, https_location, keepable, percent_decode,
    side_effect_get_allowed, task_events_id,
};
use ictl_protocol::{self as protocol, DeviceState, Request, Response};
use serde_json::{Value, json};
use tls::Conn;

use crate::agent::Agents;

/// Maximum size of an HTTP request head accepted by the viewer.
pub const MAX_HEAD: usize = 16 * 1024;
/// Maximum time allowed for an incoming connection to finish its TLS handshake and send its first request head.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Async predicate checking whether an Apple ID is signed in for a data directory.
/// Supplied by the CLI so `ictl-viewer` has no dependency on `ictl-sign` or `ictl-daemon`.
pub type SignedInCheck = Arc<dyn Fn(&Path) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Default [`SignedInCheck`] returning `false` (used in tests and standalone embedding without signing support).
pub fn no_signed_in() -> SignedInCheck {
    Arc::new(|_| Box::pin(async { false }))
}

/// Fetches a typed daemon snapshot over the control socket with a caller-specified timeout.
pub(crate) async fn daemon_snapshot_timeout(
    socket: &Path,
    timeout: Duration,
) -> anyhow::Result<ictl_protocol::DaemonSnapshot> {
    match ictl_protocol::snapshot(socket, Some(timeout)).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(msg)) => anyhow::bail!("{msg}"),
        Err(e) => Err(e.into()),
    }
}

/// Fetches a typed daemon snapshot over the control socket (3-minute bound).
pub(crate) async fn daemon_snapshot(socket: &Path) -> anyhow::Result<ictl_protocol::DaemonSnapshot> {
    daemon_snapshot_timeout(socket, Duration::from_secs(180)).await
}

/// The control page, put together from `web/` by build.rs
const PAGE: &str = include_str!(concat!(env!("OUT_DIR"), "/viewer.html"));
const MAX_BODY: usize = 16 * 1024;
/// Most elements the Elements tab lists
const ELEMENT_LIMIT: usize = 300;
const SPRINGBOARD: &str = "com.apple.springboard";

/// Readiness of the host H.264 encoder probed asynchronously at viewer startup.
#[derive(Clone)]
enum VideoState {
    Probing,
    Ready(Arc<ictl_video::Encoders>),
    Unavailable,
}

/// What every connection shares
struct Ctx {
    /// Who may reach the page: `127.0.0.1` only, or the local network too (`--lan`)
    access: lan::Access,
    /// The data directory: whether an Apple ID is signed in (signing WDA from the page needs one)
    data_dir: PathBuf,
    /// The page, marked with the viewer's language (the page's default; it can switch)
    page: String,
    /// The page's `Content-Security-Policy` ([`csp_for`])
    page_csp: String,
    /// The page gzipped, for browsers that take it: about 90 KB instead of 290 ([`gzip`])
    page_gz: Vec<u8>,
    socket: PathBuf,
    port: u16,
    /// The device the page shows and acts on
    udid: Mutex<String>,
    feeds: Mutex<HashSet<String>>,
    agents: Arc<Agents>,
    checking: Arc<tokio::sync::Mutex<()>>,
    check_error: Arc<Mutex<Option<String>>>,
    /// Bundle id → display name, for the foreground app (short critical section, never held across `.await`)
    names: Mutex<api::AppNames>,
    device_video_allowed: bool,
    /// H.264 encoder state probed asynchronously at startup via driver-keyed cache
    video: tokio::sync::watch::Receiver<VideoState>,
    /// How much of each H.264 stream its page has read
    acks: Arc<ictl_video::Acks>,
    /// Places for pages getting the phone's HEVC transcoded ([`ictl_video::transcode::MAX_TRANSCODERS`])
    transcoders: ictl_video::transcode::Slots,
    /// Shared HEVC-to-H.264 transcoders keyed by `(UDID, low)` so multiple tabs share one ffmpeg process
    hevc: ictl_video::transcode::HevcHub,
    /// The phones' MJPEG streams, one per phone for all its pages
    mjpeg: ictl_video::hub::MjpegHub,
    /// HTTPS on the same port (`--lan`); plain HTTP from the network is then sent there
    tls: Option<Arc<tls::Tls>>,
    /// MCP over HTTP at `/mcp` (`--mcp`, on by default)
    mcp: Option<ictl_mcp::HttpService>,
    /// Handle to `/mcp`'s bounded session manager for closing task-bound sessions when a task ends
    mcp_sessions: Option<ictl_mcp::HttpSessions>,
    /// Handle to `/mcp`'s per-principal device store for pruning orphaned token fingerprints on reload
    mcp_principals: Option<ictl_mcp::PrincipalStore>,
    /// Last `auth::Auth::generation` for which [`Self::mcp_principals`] was pruned (fast-path check)
    mcp_pruned_gen: std::sync::atomic::AtomicU64,
    /// Serializes reload-triggered principal pruning so an older generation can never overwrite a newer prune
    mcp_prune_lock: Mutex<u64>,
    /// The login every HTTP request needs ([`auth`]); `None` only in tests
    auth: Option<auth::Auth>,
    /// Shared on-demand SSE state broadcaster for `GET /api/events`
    events: events::StateHub,
    /// Checks whether an Apple ID is signed in for [`Ctx::data_dir`]
    signed_in: SignedInCheck,
}

/// A page's picture (`?feed=`) registered while its stream runs: the page asks whether it is still open. Dropped with
/// the stream, at any point (it can be cancelled while opening its source too)
struct FeedGuard {
    ctx: Arc<Ctx>,
    id: String,
}

impl FeedGuard {
    fn register(ctx: &Arc<Ctx>, id: String) -> Option<Self> {
        if !ctx.feeds.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone()) {
            return None;
        }
        Some(Self { ctx: ctx.clone(), id })
    }
}

impl Drop for FeedGuard {
    fn drop(&mut self) {
        self.ctx.feeds.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

impl Ctx {
    fn udid(&self) -> String {
        self.udid.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn video(&self) -> Option<Arc<ictl_video::Encoders>> {
        match &*self.video.borrow() {
            VideoState::Ready(e) => Some(e.clone()),
            VideoState::Probing | VideoState::Unavailable => None,
        }
    }

    /// Prunes orphaned token fingerprints from `/mcp`'s per-principal device store whenever `viewer-tokens.json`
    /// has been reloaded since the last prune (fast-path single atomic load in steady state, serialized by
    /// `mcp_prune_lock` on reloads so an older generation can never overwrite a newer prune).
    fn prune_mcp_principals_if_reloaded(&self) {
        use std::sync::atomic::Ordering;
        let (Some(store), Some(auth)) = (&self.mcp_principals, &self.auth) else { return };
        if self.mcp_pruned_gen.load(Ordering::Acquire) == auth.generation() {
            return;
        }
        let mut last_pruned = self.mcp_prune_lock.lock().unwrap_or_else(|p| p.into_inner());
        let (tok_gen, active) = auth.active_principals_with_generation();
        if tok_gen > *last_pruned {
            store.retain(&active);
            *last_pruned = tok_gen;
            self.mcp_pruned_gen.store(tok_gen, Ordering::Release);
        }
    }

    /// Associates an active HTTP MCP session with a task ID and/or hashed task token so it is closed on task end.
    ///
    /// Atomically verifies none of the task keys were already closed (preventing an orphan binding if the task ended
    /// while `/mcp` was handling a request); if already closed, tears down `session_id` immediately and returns `false`.
    async fn bind_task_mcp_session(&self, session_id: &str, task_id: Option<&str>, task_token: Option<&str>) -> bool {
        let Some(sessions) = &self.mcp_sessions else { return true };
        let mut keys = Vec::with_capacity(2);
        if let Some(id) = task_id.filter(|s| !s.is_empty()) {
            keys.push(format!("id:{id}"));
        }
        if let Some(tok) = task_token.filter(|s| !s.is_empty()) {
            keys.push(auth::task_token_key(tok));
        }
        if keys.is_empty() {
            return true;
        }
        if !sessions.bind_task_keys(session_id, &keys) {
            sessions.close_session(session_id).await;
            return false;
        }
        true
    }

    /// Closes all HTTP MCP sessions bound to a finished, stopped, or rejected task.
    async fn close_task_mcp_sessions(&self, task_id: Option<&str>, task_token: Option<&str>) -> usize {
        let Some(sessions) = &self.mcp_sessions else { return 0 };
        let mut closed = 0;
        if let Some(id) = task_id.filter(|s| !s.is_empty()) {
            closed += sessions.close_task(&format!("id:{id}")).await;
        }
        if let Some(tok) = task_token.filter(|s| !s.is_empty()) {
            closed += sessions.close_task(&auth::task_token_key(tok)).await;
        }
        closed
    }

    /// Waits briefly for background encoder probing to settle so cold-start `/video` requests do not receive 404.
    async fn wait_video(&self, max: Duration) -> VideoState {
        let mut rx = self.video.clone();
        let current = rx.borrow().clone();
        if !matches!(current, VideoState::Probing) {
            return current;
        }
        match tokio::time::timeout(max, rx.wait_for(|s| !matches!(s, VideoState::Probing))).await {
            Ok(Ok(s)) => s.clone(),
            Ok(Err(_)) => VideoState::Unavailable,
            Err(_) => VideoState::Probing,
        }
    }
}

/// TCP keepalive parameters matching ~60 s dead-peer detection on both Linux and macOS (30 s idle + 3 × 10 s probes).
#[cfg(unix)]
const KEEPALIVE_IDLE_SECS: libc::c_int = 30;
#[cfg(unix)]
const KEEPALIVE_INTVL_SECS: libc::c_int = 10;
#[cfg(unix)]
const KEEPALIVE_CNT: libc::c_int = 3;

/// Windows: 30 s idle, then probes every 10 s (the probe count is the system's, 10 since Vista)
#[cfg(windows)]
fn enable_tcp_keepalive(stream: &tokio::net::TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(30))
        .with_interval(std::time::Duration::from_secs(10));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&ka);
}

/// Enables OS-level TCP keepalive on accepted viewer sockets so silent NAT/Wi-Fi drops reap half-open connections
/// (SSE streams, video pipes, keep-alive API sockets) without leaking [`MAX_CONNECTIONS`] permits indefinitely.
#[cfg(unix)]
fn enable_tcp_keepalive(stream: &tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let one: libc::c_int = 1;
    let idle: libc::c_int = KEEPALIVE_IDLE_SECS;
    let intvl: libc::c_int = KEEPALIVE_INTVL_SECS;
    let cnt: libc::c_int = KEEPALIVE_CNT;
    // SAFETY: `fd` is a valid TCP socket descriptor owned by `stream`; all option values are valid `c_int` pointers.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const one).cast(),
            std::mem::size_of_val(&one) as libc::socklen_t,
        );
        #[cfg(target_os = "linux")]
        {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPIDLE,
                (&raw const idle).cast(),
                std::mem::size_of_val(&idle) as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                (&raw const intvl).cast(),
                std::mem::size_of_val(&intvl) as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&raw const cnt).cast(),
                std::mem::size_of_val(&cnt) as libc::socklen_t,
            );
        }
        #[cfg(target_os = "macos")]
        {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPALIVE,
                (&raw const idle).cast(),
                std::mem::size_of_val(&idle) as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                (&raw const intvl).cast(),
                std::mem::size_of_val(&intvl) as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&raw const cnt).cast(),
                std::mem::size_of_val(&cnt) as libc::socklen_t,
            );
        }
    }
}

/// `lan`: also open the page to the local network (`--lan`); `lan_hosts`: more names it answers to there; `tls`:
/// whether and with which certificate it speaks HTTPS; `mcp`: MCP over HTTP at `/mcp`; `signed_in`: checks whether
/// an Apple ID is signed in for `data_dir`
#[allow(clippy::too_many_arguments)]
pub async fn run(
    socket: &Path,
    data_dir: &Path,
    port: u16,
    lan: bool,
    lan_hosts: &[String],
    tls: &tls::Setting,
    mcp: bool,
    signed_in: SignedInCheck,
) -> anyhow::Result<()> {
    // only a first guess: the page follows whichever device the daemon controls (see `info`). Not knowing yet is
    // fine: the daemon may still be starting (started together with this at login), and with several devices
    // connected it is the one that picks. Ask the daemon's snapshot only, never falling back to enumerating USB
    // directly from the viewer
    let udid = match daemon_snapshot(socket).await {
        Ok(s) => s.device.map(|d| d.udid).or(s.pinned).unwrap_or_default(),
        Err(e) => {
            eprintln!(
                "{}",
                ictl_l10n::trf!(
                    "还不知道控制哪台设备（{e}），等守护进程选好后页面自动跟上",
                    "Not sure which device yet ({e}); the page follows once the daemon has picked one"
                )
            );
            String::new()
        }
    };
    let access = if lan { lan::Access::lan(lan_hosts) } else { lan::Access::local() };
    let listener = tokio::net::TcpListener::bind((access.bind_ip(), port)).await?;
    let port = listener.local_addr()?.port();
    // the login tokens and the certificate made here are every instance's (docs/dev/multi-instance-plan.md 3.3)
    let layout = ictl_protocol::instance::resolve_layout(data_dir);
    let shared = layout.root.clone();
    let lang = ictl_l10n::lang();
    let tls = match tls.enabled(access.is_lan()) {
        true => {
            let tls_cfg = tls.clone();
            let shared_tls = shared.clone();
            let access_tls = access.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                ictl_l10n::with_lang(lang, || tls_cfg.load_for_access(&shared_tls, access_tls))
            })
            .await
            .map_err(|e| anyhow::anyhow!("TLS load task failed: {e}"))??;
            Some(Arc::new(loaded))
        }
        false => None,
    };
    let agents = Agents::new(socket)?;
    let scope = auth::Scope { instance: layout.instance_name().to_owned(), id: layout.instance_id.clone(), port };
    let auth = {
        let shared_auth = shared.clone();
        tokio::task::spawn_blocking(move || ictl_l10n::with_lang(lang, || auth::Auth::load_for(&shared_auth, scope)))
            .await
            .map_err(|e| anyhow::anyhow!("auth load task failed: {e}"))??
    };
    println!(
        "{}",
        ictl_l10n::trf!(
            "实时画面:http://127.0.0.1:{port}/ (手机 {},Ctrl-C 停止)",
            "Live viewer: http://127.0.0.1:{port}/ (phone {}, Ctrl-C to stop)",
            if udid.is_empty() { ictl_l10n::tr!("跟随守护进程", "whichever the daemon controls") } else { &udid }
        )
    );
    let device_video_allowed = ictl_video::device_allowed();
    if device_video_allowed {
        println!(
            "{}",
            ictl_l10n::tr!(
                "画面:iOS 27 及以上直接用手机自己编的视频(HEVC,约 60 帧/秒,本机不编码);浏览器解不了 HEVC 或更早的系统用下面这种",
                "Picture: on iOS 27 and later the phone's own video (HEVC, about 60 fps, nothing encoded here); browsers that can't decode HEVC and older systems get the one below"
            )
        );
    }
    let (video_tx, video_rx) = tokio::sync::watch::channel(VideoState::Probing);
    let found: Vec<&str> =
        agent::Backend::ALL.iter().filter(|b| b.find().is_some()).map(|b| b.id()).collect::<Vec<_>>();
    println!(
        "{}",
        if found.is_empty() {
            ictl_l10n::tr!(
                "AI 任务:PATH 里没有 claude 或 codex,网页上只能手动操作",
                "AI tasks: neither claude nor codex is on PATH, so the page can only be used by hand"
            )
            .to_owned()
        } else {
            ictl_l10n::trf!("AI 任务可用:{}", "AI tasks available with: {}", found.join(", "))
        }
    );
    let scheme = if tls.is_some() { "https" } else { "http" };
    println!(
        "{}",
        ictl_l10n::tr!(
            "登录:浏览器和 /mcp 都要先登录(本机也一样)。iphone-control viewer token 显示令牌和点开就能登录的链接",
            "Login: browsers and /mcp need the token (on this machine too). iphone-control viewer token shows it, with a link that logs in"
        )
    );
    if let Some(t) = &tls {
        if t.made {
            let ca_note = t
                .ca_fingerprint()
                .map(|fp| ictl_l10n::trf!("（根 CA 指纹 {fp}）", " (root CA fingerprint {fp})"))
                .unwrap_or_default();
            println!(
                "{}",
                ictl_l10n::trf!(
                    "HTTPS:证书由本机根 CA 签发（根 CA：{}{}），当前服务器证书 SHA-256 指纹 {}。远端可用 --ca {} 长期信任；浏览器首次访问核对指纹一致后继续即可。想免掉这一步,用 --tls-cert/--tls-key 换成自己的证书",
                    "HTTPS: leaf certificate issued by the local root CA ({}{}), server certificate SHA-256 fingerprint {}. Remote clients can trust {} with --ca; in a browser, check the fingerprint matches the first time and continue. To skip that, use a certificate of your own (--tls-cert/--tls-key)",
                    t.cert.display(),
                    ca_note,
                    t.fingerprint(),
                    t.cert.display()
                )
            );
        } else {
            println!(
                "{}",
                ictl_l10n::trf!(
                    "HTTPS:证书 {}(SHA-256 {})",
                    "HTTPS: certificate {} (SHA-256 {})",
                    t.cert.display(),
                    t.fingerprint()
                )
            );
        }
    }
    if mcp {
        println!(
            "{}",
            ictl_l10n::trf!(
                "MCP(HTTP):http://127.0.0.1:{port}/mcp;任务里的 agent 在请求头 Iphone-Control-Task-Token 里带上任务口令",
                "MCP (HTTP): http://127.0.0.1:{port}/mcp; a task's agent sends the task's token in the Iphone-Control-Task-Token header"
            )
        );
    }
    if access.is_lan() {
        for a in access.addresses() {
            println!("{}", ictl_l10n::trf!("局域网:{scheme}://{a}:{port}/", "On the network: {scheme}://{a}:{port}/"));
            if mcp {
                println!("{}", ictl_l10n::trf!("  MCP:{scheme}://{a}:{port}/mcp", "  MCP: {scheme}://{a}:{port}/mcp"));
            }
        }
        println!(
            "{}",
            if tls.is_some() {
                ictl_l10n::tr!(
                    "注意:已对局域网开放,传输经 HTTPS 加密。有令牌的人都能看到屏幕、操作手机、用本机的 Claude Code / Codex 执行任务:令牌别外传。",
                    "Note: open to the local network, encrypted with HTTPS. Whoever has the token can watch and control the phone and run tasks with this machine's Claude Code / Codex: keep it to yourself."
                )
            } else {
                ictl_l10n::tr!(
                    "注意:已对局域网开放,但没有 HTTPS(--tls off):令牌和画面都以明文经过局域网。从局域网地址打开时浏览器不提供 WebCodecs,画面是 MJPEG。",
                    "Note: open to the local network without HTTPS (--tls off): the token and the picture cross the network in the clear. Opened at a network address, browsers don't offer WebCodecs, so the picture is MJPEG."
                )
            }
        );
    } else {
        println!(
            "{}",
            ictl_l10n::tr!(
                "注意:只在本机。经反向代理或隧道(frp、cloudflared 等)转发出去的访问在这里也像本机,同样要令牌:令牌别外传。",
                "Note: this machine only. Visits forwarded by a reverse proxy or tunnel (frp, cloudflared…) also look local here and need the token as well: keep it to yourself."
            )
        );
    }
    let (mcp_svc, mcp_principals, mcp_sessions, mcp_pruned_gen) = if mcp {
        let (svc, store, sessions) = ictl_mcp::http_service_with_sessions(
            socket.to_path_buf(),
            Some(data_dir.join("mcp-devices.json")),
            ictl_mcp::MAX_HTTP_SESSIONS,
        );
        let (tok_gen, active) = auth.active_principals_with_generation();
        store.retain(&active);
        (Some(svc), Some(store), Some(sessions), tok_gen)
    } else {
        (None, None, None, 0)
    };
    let page = page_in(ictl_l10n::lang());
    let ctx = Arc::new(Ctx {
        access,
        socket: socket.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        port,
        udid: Mutex::new(udid),
        feeds: Mutex::default(),
        agents,
        checking: Arc::default(),
        check_error: Arc::default(),
        names: Mutex::default(),
        page_csp: csp_for(&page),
        page_gz: gzip(page.as_bytes()),
        page,
        device_video_allowed,
        video: video_rx,
        acks: Arc::default(),
        transcoders: Default::default(),
        hevc: Default::default(),
        mjpeg: Default::default(),
        tls,
        mcp: mcp_svc,
        mcp_sessions,
        mcp_principals,
        mcp_pruned_gen: std::sync::atomic::AtomicU64::new(mcp_pruned_gen),
        mcp_prune_lock: Mutex::new(mcp_pruned_gen),
        auth: Some(auth),
        events: events::StateHub::default(),
        signed_in,
    });
    // Warm up video encoders in the background (using the driver-keyed cache under `shared`) so the HTTP listener
    // starts accepting connections immediately instead of waiting 1-4 s on ffmpeg hardware probing.
    tokio::spawn(ictl_l10n::scope(lang, async move {
        match ictl_video::Encoders::detect_cached(Some(&shared)).await {
            Ok(e) => {
                println!("{}", ictl_l10n::trf!("画面编码:H.264,{}", "Picture: H.264, {}", e.describe()));
                println!(
                    "{}",
                    ictl_l10n::tr!(
                        "  浏览器不支持 WebCodecs 时自动改用 MJPEG;改设置见 IPHONE_CONTROL_VIEWER_CODEC、IPHONE_CONTROL_VIEWER_QP",
                        "  Browsers without WebCodecs get MJPEG; settings: IPHONE_CONTROL_VIEWER_CODEC, IPHONE_CONTROL_VIEWER_QP"
                    )
                );
                let _ = video_tx.send(VideoState::Ready(e));
            }
            Err(why) => {
                println!("{}", ictl_l10n::trf!("画面编码:MJPEG({why})", "Picture: MJPEG ({why})"));
                let _ = video_tx.send(VideoState::Unavailable);
            }
        }
    }));
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let busy = Arc::new(tokio::sync::Semaphore::new(BUSY_ANSWERS));
    let mut last_full: Option<Instant> = None;
    let arriving = Arriving::default();
    let mut stop = std::pin::pin!(shutdown_signal());
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            () = &mut stop => break,
        };
        let (client, peer) = match accepted {
            Ok(c) => c,
            // for example out of file descriptors: the viewer goes on (and retrying at once would only spin)
            Err(e) => {
                tracing::warn!("viewer: accepting a connection failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        enable_tcp_keepalive(&client);
        // open to the network: only from the local network (a machine reachable from the internet isn't operated
        // from there)
        if !lan::peer_allowed(peer.ip()) {
            tracing::warn!("viewer: refused a connection from {}", peer.ip());
            continue;
        }
        // one machine on the network can't take every place with connections that never send a request
        let Some(early) = arriving.enter(peer.ip()) else { continue };
        // too many open connections (for example many tabs): the new one is told so (503), a few at a time, and
        // the event goes to the log now and then
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            if last_full.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                last_full = Some(Instant::now());
                tracing::warn!(
                    "viewer: all {MAX_CONNECTIONS} connections are in use (pictures, task events, /mcp, open pages); new ones get 503"
                );
            }
            if let Ok(permit) = busy.clone().try_acquire_owned() {
                let tls = ctx.tls.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(3), server::answer_busy(client, tls)).await;
                    drop(permit);
                });
            }
            continue;
        };
        let ctx = ctx.clone();
        let room = slots.clone();
        tokio::spawn(async move {
            let client = match &ctx.tls {
                // the handshake in the connection's own task: a slow client doesn't hold up the others
                Some(t) => match tokio::time::timeout(crate::HEAD_TIMEOUT, t.accept(client)).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        tracing::debug!("viewer TLS: {e}");
                        drop(slot);
                        return;
                    }
                    Err(_) => {
                        tracing::debug!("viewer TLS: the handshake took too long");
                        drop(slot);
                        return;
                    }
                },
                None => Conn::Plain(client),
            };
            if let Err(e) = server::serve_conn(client, ctx, Some(early), Some(room)).await {
                tracing::debug!("viewer connection: {e}");
            }
            drop(slot);
        });
    }
    // SIGTERM (the service stopping, an update) or Ctrl-C: no new connections; the agents of the tasks started
    // here are stopped (they run in process groups of their own, which nothing else would end); open pictures and
    // event streams end with the process, and the pages reconnect to the next viewer
    tracing::info!("viewer: stopping");
    // the port is let go first: nothing waits in the backlog while the agents are stopped
    drop(listener);
    ctx.agents.stop_all().await;
    Ok(())
}

/// Open connections at most: a page takes 3 to 5 (picture, task events, the API kept open, `/mcp` for an agent)
const MAX_CONNECTIONS: usize = 64;
/// At most this many connections over [`MAX_CONNECTIONS`] are answered 503 at a time; more are just closed
const BUSY_ANSWERS: usize = 4;

/// Resolves on SIGTERM or SIGINT (never, if they can't be watched)
#[cfg(windows)]
async fn shutdown_signal() {
    let Ok(mut term) = ictl_protocol::ConsoleEnd::new() else { return std::future::pending().await };
    tokio::select! {
        () = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Connections from a machine on the network that haven't sent their request yet (handshake and head), at most
/// [`ARRIVING_PER_PEER`] each. This machine isn't limited: the page's own requests come from it, and so does
/// everything a reverse proxy forwards
#[derive(Default, Clone)]
struct Arriving(Arc<Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>);

const ARRIVING_PER_PEER: usize = 8;

/// One connection counted in [`Arriving`] until it has sent its request
struct Early(Option<(Arriving, std::net::IpAddr)>);

impl Arriving {
    fn enter(&self, ip: std::net::IpAddr) -> Option<Early> {
        let ip = ip.to_canonical();
        if ip.is_loopback() {
            return Some(Early(None));
        }
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let n = m.entry(ip).or_default();
        if *n >= ARRIVING_PER_PEER {
            tracing::debug!("viewer: too many connections from {ip} still sending their request");
            return None;
        }
        *n += 1;
        Some(Early(Some((self.clone(), ip))))
    }
}

impl Drop for Early {
    fn drop(&mut self) {
        if let Some((a, ip)) = self.0.take() {
            let mut m = a.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(n) = m.get_mut(&ip) {
                *n -= 1;
                if *n == 0 {
                    m.remove(&ip);
                }
            }
        }
    }
}

/// This machine's network addresses `--lan` serves on (for `viewer token`)
pub fn lan_addresses(lan_hosts: &[String]) -> Vec<std::net::Ipv4Addr> {
    lan::Access::lan(lan_hosts).addresses().to_vec()
}

/// The page with `data-lang` set for English, which the page reads as its default language
fn page_in(lang: ictl_l10n::Lang) -> String {
    let html = match lang {
        ictl_l10n::Lang::En => "<html lang=\"en\" data-lang=\"en\" data-viewer>",
        ictl_l10n::Lang::Zh => "<html lang=\"zh-CN\" data-viewer>",
    };
    PAGE.replacen("<html lang=\"zh-CN\">", html, 1)
}

/// A page's `Content-Security-Policy`: its own inline scripts only (by their SHA-256, so nothing injected into the page
/// runs), inline styles (the page sets `style` attributes), and nothing from other sites: requests, pictures and the
/// picture stream go to this server; no frames, plugins or `<base>`
fn csp_for(html: &str) -> String {
    use sha2::{Digest, Sha256};
    let scripts: Vec<String> = html
        .split("<script>")
        .skip(1)
        .filter_map(|s| s.split_once("</script>").map(|(body, _)| body))
        .map(|body| format!("'sha256-{}'", base64(&Sha256::digest(body.as_bytes()))))
        .collect();
    format!(
        "default-src 'none'; script-src {}; style-src 'unsafe-inline'; img-src 'self' data: blob:; \
         connect-src 'self'; media-src 'self' blob:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        if scripts.is_empty() { "'none'".to_owned() } else { scripts.join(" ") }
    )
}

/// Standard base64 with padding, for [`csp_for`]'s hashes
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// How long a connection kept open waits for the page's next request (short in tests, which wait it out)
const KEEP_IDLE: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(15) };

/// Free places ([`MAX_CONNECTIONS`]) below which a connection isn't kept open: idle ones would leave none
/// for a new tab or another machine, whose connections are dropped when they are all taken
const KEEP_ROOM: usize = 8;

/// How often an open connection's token is looked for ([`revoked`])
const TOKEN_RECHECK: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(5) };

/// Returns once `who`'s token is no longer there
async fn revoked(a: &auth::Auth, who: &auth::Who) {
    loop {
        tokio::time::sleep(TOKEN_RECHECK).await;
        if !a.knows(who) {
            return;
        }
    }
}

fn sse(e: &protocol::TaskEvent) -> String {
    format!("event: {}\ndata: {}\n\n", e.event, e.data)
}

/// Writing one answer, or one event of a stream, at most this long: a client that reads nothing would hold its
/// connection's place for good (there are [`MAX_CONNECTIONS`])
const WRITE_TIMEOUT: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };

/// `data` gzipped (empty if that fails: the page then goes out as it is)
fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(data).and_then(|()| e.finish()).unwrap_or_default()
}

#[cfg(feature = "test-hooks")]
/// Starts an in-process viewer HTTP server with `/mcp` and a fixed owner login token for cross-crate integration tests.
pub async fn serve_test_mcp(data_dir: &Path, socket: &Path, login_token: &str) -> anyhow::Result<String> {
    let entry =
        auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: login_token.to_owned(), created: 0 };
    let auth = auth::Auth::fixed(vec![entry], 8202);
    let (mcp_svc, mcp_store, mcp_sessions) = ictl_mcp::http_service_with_sessions(
        socket.to_owned(),
        Some(data_dir.join("mcp-devices.json")),
        ictl_mcp::MAX_HTTP_SESSIONS,
    );
    let (pruned_gen, active) = auth.active_principals_with_generation();
    mcp_store.retain(&active);
    let ctx = Arc::new(Ctx {
        access: lan::Access::local(),
        agents: Agents::new_in(socket, data_dir)?,
        socket: socket.to_owned(),
        data_dir: data_dir.to_owned(),
        port: 0,
        page: String::new(),
        page_csp: String::new(),
        page_gz: Vec::new(),
        checking: Arc::default(),
        check_error: Arc::default(),
        names: Default::default(),
        udid: Default::default(),
        device_video_allowed: true,
        video: tokio::sync::watch::channel(VideoState::Unavailable).1,
        acks: Arc::default(),
        transcoders: Default::default(),
        hevc: Default::default(),
        mjpeg: Default::default(),
        feeds: Mutex::default(),
        tls: None,
        mcp: Some(mcp_svc),
        mcp_sessions: Some(mcp_sessions),
        mcp_principals: Some(mcp_store),
        mcp_pruned_gen: std::sync::atomic::AtomicU64::new(pruned_gen),
        mcp_prune_lock: Mutex::new(pruned_gen),
        auth: Some(auth),
        events: events::StateHub::default(),
        signed_in: no_signed_in(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let ctx = ctx.clone();
            tokio::spawn(async move { server::serve_conn(Conn::Plain(tcp), ctx, None, None).await });
        }
    });
    Ok(url)
}

#[cfg(test)]
mod tests;
