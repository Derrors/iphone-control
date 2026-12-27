//! 发往 WDA 的极简 HTTP/1.1。
//!
//! WDA is reached over USB through usbmuxd (listening on the phone's loopback), or over Wi-Fi through the paired,
//! authenticated CoreDevice tunnel (listening on the phone's tunnel address only). The host opens no listener (D3).
//! idevice 自带的 `WdaClient` 不支持 `excluded_attributes`、appium settings、W3C actions 等，
//! 所以这里自己发请求：读够一个完整响应（Content-Length / chunked 结束块）为止。连接留着给下一个请求用
//! （[`IDLE_MAX`]）：经 Wi-Fi 每条新连接都要经隧道建一次，中位 57 毫秒，小请求一半多的时间花在这上面

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use idevice::provider::IdeviceProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// HTTP response payload backed by an owned buffer and a byte slice range, avoiding `Vec::drain(..split)` memmoves
/// on multi-megabyte `Content-Length` responses (such as `/screenshot`) while still allowing chunked bodies to own
/// their decoded bytes at `0..len`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseBody {
    raw: Vec<u8>,
    range: std::ops::Range<usize>,
}

impl ResponseBody {
    pub fn from_vec(raw: Vec<u8>) -> Self {
        let len = raw.len();
        Self { raw, range: 0..len }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.raw[self.range.clone()]
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        self.raw.truncate(self.range.end);
        if self.range.start > 0 {
            self.raw.drain(..self.range.start);
        }
        self.raw
    }
}

/// 一次 HTTP 请求的传输。抽象出来便于单测里换成假的。
///
/// 错误的 kind 区分请求有没有送到 WDA（决定能不能退到 HID 重做）：
/// [`ErrorKind::TimedOut`](std::io::ErrorKind::TimedOut) 是发出后没在时限内应答，
/// [`AFTER_SENT`] 是读应答出错，[注入请求写入失败](WRITE_FAILED) 也可能已经送达；其他 kind 都表示请求没送到
pub trait Transport: Send + Sync {
    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> impl Future<Output = std::io::Result<(u16, Vec<u8>)>> + Send;

    /// Same as [`Self::send`], returning a sliced [`ResponseBody`] so transports backed by raw HTTP buffers
    /// ([`DeviceTransport`]) avoid `Vec::drain(..split)` memmoves on multi-megabyte `Content-Length` bodies.
    fn send_body(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> impl Future<Output = std::io::Result<(u16, ResponseBody)>> + Send {
        async move {
            let (status, bytes) = self.send(method, path, body, timeout).await?;
            Ok((status, ResponseBody::from_vec(bytes)))
        }
    }
}

/// The route selected for a WDA process. Readiness, commands and the viewer use the same endpoint. Clones share the
/// connections kept for the next request
#[derive(Clone)]
pub struct DeviceTransport {
    route: Route,
    port: u16,
    idle: Arc<std::sync::Mutex<Vec<Idle>>>,
}

/// A connection to WDA's port whose last response was read whole, kept for the next request
struct Idle {
    sock: Box<dyn idevice::ReadWrite>,
    since: std::time::Instant,
}

/// A kept connection is used again for this long after its last response (WDA keeps one open for 30 s)
pub const IDLE_MAX: Duration = Duration::from_secs(10);
/// Connections kept at once: requests are mostly one at a time
const IDLE_KEPT: usize = 2;

#[derive(Clone)]
enum Route {
    Provider(Arc<dyn IdeviceProvider>),
    Usb(ictl_device::Device),
    /// Over Wi-Fi: the phone's side of the tunnel WDA was launched for, at the address it listens on
    Tunnel {
        connector: ictl_device::TunnelConnector,
        address: IpAddr,
    },
    #[cfg(any(test, feature = "test-hooks"))]
    TestTunnel(IpAddr),
    #[cfg(any(test, feature = "test-hooks"))]
    TestTcp(std::net::SocketAddr),
}

impl DeviceTransport {
    /// USB debug runners receive their device's USB provider directly.
    pub fn new(provider: Arc<dyn IdeviceProvider>, port: u16) -> Self {
        Self { route: Route::Provider(provider), port, idle: Default::default() }
    }

    /// Test-only tunnel transport stand-in whose [`Self::rides_tunnel`] is `true` without needing a live CoreDevice
    /// tunnel.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn for_test_tunnel(address: IpAddr, port: u16) -> Self {
        Self { route: Route::TestTunnel(address), port, idle: Default::default() }
    }

    /// Test-only loopback TCP transport so downstream daemon tests can exercise real [`crate::WdaClient`] HTTP
    /// traffic against a local mock server.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn for_test_tcp(addr: std::net::SocketAddr) -> Self {
        Self { route: Route::TestTcp(addr), port: addr.port(), idle: Default::default() }
    }

    /// On USB, through usbmuxd, checking the mux device ID and UDID pair on each dial; on Wi-Fi, through `tunnel`
    pub fn for_device(device: &ictl_device::Device, tunnel: &ictl_device::Tunnel) -> ictl_device::Result<Self> {
        let route = match device.link() {
            ictl_device::Link::Usb => {
                device.usb_provider()?;
                Route::Usb(device.clone())
            }
            ictl_device::Link::Wifi => {
                Route::Tunnel { connector: tunnel.connector(), address: tunnel.server_address() }
            }
        };
        Ok(Self { route, port: crate::runner::WDA_PORT, idle: Default::default() })
    }

    /// What WDA must listen on (`USE_IP`) to be reached this way: the phone's loopback over USB, its tunnel address
    /// over Wi-Fi. Never every interface: on Wi-Fi anyone on the network could drive the phone (D3)
    pub fn bind_address(&self) -> IpAddr {
        match &self.route {
            Route::Provider(_) | Route::Usb(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Route::Tunnel { address, .. } => *address,
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTunnel(address) => *address,
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTcp(addr) => addr.ip(),
        }
    }

    /// Whether this WDA transport rides over a CoreDevice tunnel (Wi-Fi), so dropping the tunnel tears down WDA too.
    pub fn rides_tunnel(&self) -> bool {
        match self.route {
            Route::Tunnel { .. } => true,
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTunnel(_) => true,
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTcp(_) => false,
            Route::Provider(_) | Route::Usb(_) => false,
        }
    }

    pub async fn connect_port(&self, port: u16) -> std::io::Result<Box<dyn idevice::ReadWrite>> {
        let unavailable = |msg: String| std::io::Error::new(std::io::ErrorKind::NotConnected, msg);
        match &self.route {
            Route::Usb(device) => device.connect_port(port).await.map_err(|e| unavailable(e.to_string())),
            Route::Provider(provider) => provider
                .connect(port)
                .await
                .map_err(|e| unavailable(e.to_string()))?
                .get_socket()
                .ok_or_else(|| unavailable(ictl_l10n::tr!("连接没有套接字", "the connection has no socket").into())),
            Route::Tunnel { connector, .. } => connector.connect(port).await.map_err(|e| unavailable(e.to_string())),
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTunnel(_) => Err(unavailable("test tunnel".into())),
            #[cfg(any(test, feature = "test-hooks"))]
            Route::TestTcp(addr) => {
                let sock = tokio::net::TcpStream::connect(*addr).await?;
                Ok(Box::new(sock))
            }
        }
    }
}

/// 建立到 WDA 端口的连接的时限。连不上（或连接超时）算 WDA 不可用，调用方可以退到 HID；
/// 连上之后的超时是「请求已发出、手机可能还在执行」，不能退到 HID 重做一遍
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Writing or flushing failed after opening the device connection.
pub const WRITE_FAILED: std::io::ErrorKind = std::io::ErrorKind::BrokenPipe;

/// Failure while reading the reply to a written request.
pub const AFTER_SENT: std::io::ErrorKind = std::io::ErrorKind::ConnectionAborted;

fn after_sent(e: std::io::Error) -> std::io::Error {
    std::io::Error::new(AFTER_SENT, e.to_string())
}

impl Transport for DeviceTransport {
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> std::io::Result<(u16, Vec<u8>)> {
        let (status, body) = self.send_body(method, path, body, timeout).await?;
        Ok((status, body.into_vec()))
    }

    async fn send_body(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> std::io::Result<(u16, ResponseBody)> {
        let t0 = std::time::Instant::now();
        // nanoseconds the connection took, 0 before it is made; [`REUSED`] for a kept one
        let connected = std::sync::atomic::AtomicU64::new(0);
        let r = self.send_request(method, path, body.as_deref(), timeout, &connected).await;
        let connect = match connected.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            REUSED => Some(Connect::Reused),
            n => Some(Connect::New(Duration::from_nanos(n))),
        };
        let took = Took { all: t0.elapsed(), connect };
        match &r {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | AFTER_SENT) => {
                tracing::warn!("{}", request_log(method, path, took, &r));
            }
            _ => tracing::debug!("{}", request_log(method, path, took, &r)),
        }
        r
    }
}

/// How long a request took, and how it got its connection to WDA's port (None: it didn't)
#[derive(Clone, Copy)]
struct Took {
    all: Duration,
    connect: Option<Connect>,
}

#[derive(Clone, Copy)]
enum Connect {
    /// A new one, and how long that took
    New(Duration),
    /// One kept from an earlier request
    Reused,
}

/// [`DeviceTransport::send_request`]'s mark for a kept connection (a new one takes at least a nanosecond more)
const REUSED: u64 = u64::MAX;

/// 诊断只记录方法、短路径、耗时与状态，不记录请求正文或查询参数。耗时后面是其中建连接用的时间
/// （经 Wi-Fi 时每个请求都要经隧道新建一条，见 docs/dev/wifi.md）
fn request_log(method: &str, path: &str, took: Took, result: &std::io::Result<(u16, ResponseBody)>) -> String {
    let short = path.split('?').next().unwrap_or(path);
    let secs = took.all.as_secs_f64();
    let connect = match took.connect {
        None => ictl_l10n::tr!("未连上", "not connected").to_owned(),
        Some(Connect::Reused) => ictl_l10n::tr!("复用连接", "reused connection").to_owned(),
        Some(Connect::New(c)) => {
            let c = c.as_secs_f64();
            ictl_l10n::trf!("建连 {c:.3}s", "connect {c:.3}s")
        }
    };
    match result {
        Ok((status, _)) => ictl_l10n::log_trf!(
            "wda {method} {short} → {status}（{secs:.2}s，{connect}）",
            "wda {method} {short} → {status} ({secs:.2}s, {connect})"
        ),
        Err(e) => ictl_l10n::log_trf!(
            "wda {method} {short} 失败（{secs:.2}s，{connect}）：{e}",
            "wda {method} {short} failed ({secs:.2}s, {connect}): {e}"
        ),
    }
}

impl DeviceTransport {
    /// 将所有提前返回的连接错误和请求超时交回外层，保证这些失败也能留下诊断日志。
    /// 用留着的连接发：一个字节的响应都没收到它就断了（对方早关了它），GET 换新连接再发一次；别的请求不重发
    /// （可能已经做了），照旧报「已发出」
    async fn send_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
        connected: &std::sync::atomic::AtomicU64,
    ) -> std::io::Result<(u16, ResponseBody)> {
        let req = build_request(method, path, body);
        if let Some(sock) = self.take_idle().await {
            connected.store(REUSED, std::sync::atomic::Ordering::Relaxed);
            match self.exchange(sock, &req, timeout).await {
                Err(Exchange::Unanswered(e)) if method != "GET" => return Err(e),
                // sent again on a new connection: logged as that one
                Err(Exchange::Unanswered(_)) => connected.store(0, std::sync::atomic::Ordering::Relaxed),
                r => return r.map_err(Exchange::into_error),
            }
        }
        let t0 = std::time::Instant::now();
        let sock = tokio::time::timeout(CONNECT_TIMEOUT, self.connect_port(self.port)).await.map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                ictl_l10n::tr!("连接 WDA 端口超时", "connecting to the WDA port timed out"),
            )
        })??;
        connected.store((t0.elapsed().as_nanos() as u64).clamp(1, REUSED - 1), std::sync::atomic::Ordering::Relaxed);
        self.exchange(sock, &req, timeout).await.map_err(Exchange::into_error)
    }

    /// One request and its response on `sock`, which is kept for the next request when the response was read whole
    async fn exchange(
        &self,
        mut sock: Box<dyn idevice::ReadWrite>,
        req: &[u8],
        timeout: Duration,
    ) -> Result<(u16, ResponseBody), Exchange> {
        let mut written = false;
        let fut = async {
            // After writing starts, a failed write/flush isn't evidence that the phone didn't act.
            let write_failed = |e: std::io::Error| Exchange::Unanswered(std::io::Error::new(WRITE_FAILED, e));
            sock.write_all(req).await.map_err(write_failed)?;
            sock.flush().await.map_err(write_failed)?;
            written = true;
            // a connection closed or reset before any byte of the answer (over the tunnel a closed one reads as an
            // error, not as its end) is unanswered, the same as one read to its end empty
            let mut seen = Seen { inner: &mut sock, any: false };
            let read = read_response(&mut seen, MAX_RESPONSE_BYTES).await;
            let any = seen.any;
            let buf = read
                .map_err(|e| if any { Exchange::Failed(after_sent(e)) } else { Exchange::Unanswered(after_sent(e)) })?;
            if buf.is_empty() {
                return Err(Exchange::Unanswered(after_sent(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    ictl_l10n::tr!("WDA 没有应答就关了连接", "WDA closed the connection without answering"),
                ))));
            }
            let keep = reusable(&buf);
            let r = parse_response_body(buf).map_err(|e| Exchange::Failed(after_sent(e)))?;
            Ok((r, keep))
        };
        let (r, keep) = tokio::time::timeout(timeout, fut).await.map_err(|_| {
            Exchange::Failed(std::io::Error::new(
                if written { std::io::ErrorKind::TimedOut } else { WRITE_FAILED },
                ictl_l10n::trf!("请求超时（{} 秒）", "request timed out ({} s)", timeout.as_secs_f64()),
            ))
        })??;
        if keep {
            self.keep(sock);
        }
        Ok(r)
    }

    /// A kept connection still open and under [`IDLE_MAX`] old. One the other side has closed reads its end at once;
    /// one with bytes waiting has something no request asked for: both are dropped
    async fn take_idle(&self) -> Option<Box<dyn idevice::ReadWrite>> {
        loop {
            let Idle { mut sock, since } = self.idle.lock().unwrap_or_else(|p| p.into_inner()).pop()?;
            if since.elapsed() >= IDLE_MAX {
                continue;
            }
            let mut one = [0u8; 1];
            // polled once without creating a timer: Pending means an open, quiet connection
            let quiet = std::future::poll_fn(|cx| {
                let mut buf = tokio::io::ReadBuf::new(&mut one);
                std::task::Poll::Ready(std::pin::Pin::new(&mut *sock).poll_read(cx, &mut buf).is_pending())
            })
            .await;
            if quiet {
                return Some(sock);
            }
        }
    }

    fn keep(&self, sock: Box<dyn idevice::ReadWrite>) {
        let mut idle = self.idle.lock().unwrap_or_else(|p| p.into_inner());
        idle.retain(|i| i.since.elapsed() < IDLE_MAX);
        if idle.len() < IDLE_KEPT {
            idle.push(Idle { sock, since: std::time::Instant::now() });
        }
    }
}

/// Reads through `inner`, noting whether any byte came
struct Seen<'a, R> {
    inner: &'a mut R,
    any: bool,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Seen<'_, R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut *self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.any = true;
        }
        r
    }
}

/// How an [`DeviceTransport::exchange`] failed
enum Exchange {
    /// No byte of a response came: the request may not have reached WDA
    Unanswered(std::io::Error),
    Failed(std::io::Error),
}

impl Exchange {
    fn into_error(self) -> std::io::Error {
        match self {
            Self::Unanswered(e) | Self::Failed(e) => e,
        }
    }
}

/// The connection can carry another request: an HTTP/1.1 response (1.0 closes by default), framed (length or
/// chunks), read exactly to its end, and WDA didn't say it closes the connection
fn reusable(raw: &[u8]) -> bool {
    let Some((split, framing)) = parse_head(raw) else { return false };
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 ") {
        return false;
    }
    let closes = head.split("\r\n").skip(1).any(|l| {
        l.split_once(':').is_some_and(|(k, v)| k.trim() == "connection" && v.split(',').any(|t| t.trim() == "close"))
    });
    if closes {
        return false;
    }
    let body = &raw[split..];
    match framing {
        Framing::Length(n) => body.len() == n,
        Framing::Chunked => chunked(body).is_some_and(|(_, used)| used == body.len()),
        Framing::UntilEof => false,
    }
}

/// 一个 WDA 响应最多这么大（头部加正文）。最大的是 iPad 的截图（base64 的 PNG，十几 MB）和大界面的 `/source`；
/// 超过就当坏了，不跟着对方给的 Content-Length 无限分配
pub(crate) const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// 读够一个完整响应就停：WDA 不关连接（收到 `Connection: close` 也不关），不能读到 EOF；连接留给下一个请求。
/// 头部只解析一次；正文按 Content-Length 判断，chunked 只在收到结束块后才完整解一次。
/// 超过 `limit`（含 Content-Length 声明的长度）返回 `InvalidData`
pub(crate) async fn read_response<R: tokio::io::AsyncRead + Unpin>(
    sock: &mut R,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let too_large = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            ictl_l10n::trf!("WDA 的响应超过 {} MB", "WDA's response is over {} MB", limit >> 20),
        )
    };
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut head: Option<(usize, Framing)> = None;
    loop {
        if head.is_none() {
            head = parse_head(&buf);
            // no end of the head in its first 64 KB: it isn't coming (and looking again after every read would scan
            // those 64 KB over and over up to the limit). [`parse_head`] looks no further, so 64 KB read is enough
            if head.is_none() && buf.len() >= MAX_HEAD {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    ictl_l10n::tr!("WDA 的响应头超过 64 KB", "WDA's response head is over 64 KB"),
                ));
            }
            if let Some((split, Framing::Length(n))) = head {
                if split.saturating_add(n) > limit {
                    return Err(too_large());
                }
                buf.reserve((split + n).saturating_sub(buf.len()));
            }
        }
        if let Some((split, framing)) = head
            && framing.complete(&buf[split..])
        {
            break;
        }
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() + n > limit {
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

pub(crate) fn build_request(method: &str, path: &str, body: Option<&[u8]>) -> Vec<u8> {
    let body = body.unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n");
    if method != "GET" || !body.is_empty() {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    let mut out = req.into_bytes();
    out.extend_from_slice(body);
    out
}

/// 响应正文怎么定长
#[derive(Debug, Clone, Copy, PartialEq)]
enum Framing {
    Length(usize),
    Chunked,
    /// 两者都没有：只能读到对方关连接
    UntilEof,
}

impl Framing {
    fn complete(self, body: &[u8]) -> bool {
        match self {
            Self::Length(n) => body.len() >= n,
            // 先看结尾是不是空行（结束块或 trailer 之后），是了才完整解一遍（避免每读 64KB 就把整个正文解一遍）
            Self::Chunked => body.ends_with(b"\r\n\r\n") && dechunk(body).is_some(),
            Self::UntilEof => false,
        }
    }
}

/// 响应头最长这么多（WDA 的头不到 1 KB）
const MAX_HEAD: usize = 64 * 1024;

/// 头部收齐了就返回 (正文起点, 定长方式)。头部很短，只在前 64KB 里找结束标记
fn parse_head(raw: &[u8]) -> Option<(usize, Framing)> {
    let window = &raw[..raw.len().min(MAX_HEAD)];
    let split = window.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let mut framing = Framing::UntilEof;
    for l in head.split("\r\n").skip(1) {
        let Some((k, v)) = l.split_once(':') else { continue };
        match (k.trim(), v.trim()) {
            ("content-length", n) => {
                if let Ok(n) = n.parse() {
                    framing = Framing::Length(n);
                }
            }
            ("transfer-encoding", "chunked") => return Some((split + 4, Framing::Chunked)),
            _ => {}
        }
    }
    Some((split + 4, framing))
}

/// 已经收到一个完整的响应了吗：头部结束，并且正文按 Content-Length 收齐或 chunked 收到结束块。
/// 两者都没有时只能等对方关连接（返回 false 继续读）。读循环里直接用 [`parse_head`] + [`Framing::complete`]
#[cfg(test)]
fn response_complete(raw: &[u8]) -> bool {
    parse_head(raw).is_some_and(|(split, f)| f.complete(&raw[split..]))
}

/// 解析完整的 HTTP 响应：状态码和正文。支持 Content-Length、chunked 和读到 EOF 三种正文。
/// Content-Length 和 UntilEof 直接记录缓冲区切片范围，避免搬移十几 MB 的截图正文
pub(crate) fn parse_response_body(raw: impl Into<Vec<u8>>) -> std::io::Result<(u16, ResponseBody)> {
    let raw = raw.into();
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_owned());
    let (split, framing) = parse_head(&raw)
        .ok_or_else(|| bad(ictl_l10n::tr!("HTTP 响应没有头部结束标记", "HTTP response has no end of headers")))?;
    let status: u16 = std::str::from_utf8(&raw[..split])
        .map_err(|_| bad(ictl_l10n::tr!("HTTP 头不是 UTF-8", "HTTP headers are not UTF-8")))?
        .split("\r\n")
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad(ictl_l10n::tr!("HTTP 状态行无效", "invalid HTTP status line")))?;
    match framing {
        Framing::Chunked => Ok((
            status,
            ResponseBody::from_vec(
                dechunk(&raw[split..])
                    .ok_or_else(|| bad(ictl_l10n::tr!("chunked 正文不完整", "incomplete chunked body")))?,
            ),
        )),
        Framing::Length(n) if raw.len() - split < n => Err(bad(ictl_l10n::tr!(
            "正文比 Content-Length 短，连接提前断了",
            "body shorter than Content-Length, the connection closed early"
        ))),
        Framing::Length(n) => Ok((status, ResponseBody { raw, range: split..split + n })),
        Framing::UntilEof => {
            let end = raw.len();
            Ok((status, ResponseBody { raw, range: split..end }))
        }
    }
}

/// 解析完整的 HTTP 响应为独立正文字节缓冲区，便于旧调用方与单测使用
#[cfg(test)]
pub(crate) fn parse_response(raw: impl Into<Vec<u8>>) -> std::io::Result<(u16, Vec<u8>)> {
    let (status, body) = parse_response_body(raw)?;
    Ok((status, body.into_vec()))
}

/// The chunked body's data; `None` until it is whole: each chunk followed by its CRLF, the last one (size 0) by any
/// trailers and the empty line that ends them. A size too large for memory (`size + 2` overflowed) isn't one
fn dechunk(body: &[u8]) -> Option<Vec<u8>> {
    chunked(body).map(|(out, _)| out)
}

/// A chunked body decoded, and how many bytes of `body` it took (anything after them isn't part of it)
fn chunked(whole: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut body = whole;
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&body[..line_end]).ok()?;
        // `size;extension=value`
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            // trailers, each a line, until an empty one
            loop {
                let end = body.windows(2).position(|w| w == b"\r\n")?;
                if end == 0 {
                    return Some((out, whole.len() - body.len() + 2));
                }
                body = &body[end + 2..];
            }
        }
        out.extend_from_slice(body.get(..size)?);
        if body.get(size..size.checked_add(2)?)? != b"\r\n" {
            return None;
        }
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Phone(tokio::sync::mpsc::UnboundedSender<(u16, tokio::io::DuplexStream)>);

    impl IdeviceProvider for Phone {
        fn connect(
            &self,
            port: u16,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<idevice::Idevice, idevice::IdeviceError>> + Send>> {
            let (host, phone) = tokio::io::duplex(1024);
            self.0.send((port, phone)).unwrap();
            Box::pin(async move { Ok(idevice::Idevice::new(Box::new(host), "test")) })
        }

        fn label(&self) -> &str {
            "test"
        }

        fn get_pairing_file(
            &self,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<idevice::pairing_file::PairingFile, idevice::IdeviceError>> + Send>,
        > {
            unreachable!("WDA receives an established device route")
        }
    }

    #[tokio::test]
    async fn readiness_commands_and_picture_reuse_the_selected_transport() {
        let (sender, mut connections) = tokio::sync::mpsc::unbounded_channel();
        let transport = DeviceTransport::new(Arc::new(Phone(sender)), crate::runner::WDA_PORT);
        let serve = tokio::spawn(async move {
            // both on one connection: it is kept for the next request
            let (port, mut socket) = connections.recv().await.unwrap();
            assert_eq!(port, crate::runner::WDA_PORT);
            for path in ["/status", "/wda/activeAppInfo"] {
                answer(&mut socket, "GET", path, None).await;
            }
            let (port, _) = connections.recv().await.unwrap();
            assert_eq!(port, crate::MJPEG_PORT);
        });
        let (_runner, client, _) =
            crate::WdaRunner::attach(transport.clone(), Duration::from_secs(2), None).await.unwrap();
        client.xctest_responsive().await.unwrap();
        transport.connect_port(crate::MJPEG_PORT).await.unwrap();
        serve.await.unwrap();
    }

    /// Reads the request expected on `socket` and answers it
    async fn answer(socket: &mut tokio::io::DuplexStream, method: &str, path: &str, body: Option<&[u8]>) {
        let expected = build_request(method, path, body);
        let mut received = vec![0; expected.len()];
        socket.read_exact(&mut received).await.unwrap();
        assert_eq!(received, expected);
        let body = r#"{"value":{"ready":true}}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    /// Reads the request expected on `socket` and closes it without answering (WDA restarted, or it dropped the
    /// connection between two requests)
    async fn hang_up(mut socket: tokio::io::DuplexStream, method: &str, path: &str, body: Option<&[u8]>) {
        let expected = build_request(method, path, body);
        let mut received = vec![0; expected.len()];
        socket.read_exact(&mut received).await.unwrap();
        drop(socket);
    }

    /// The connection of one request carries the next; one the other side has closed meanwhile is replaced
    #[tokio::test]
    async fn a_kept_connection_is_used_again_and_a_closed_one_replaced() {
        let (sender, mut connections) = tokio::sync::mpsc::unbounded_channel();
        let transport = DeviceTransport::new(Arc::new(Phone(sender)), crate::runner::WDA_PORT);
        let serve = tokio::spawn(async move {
            let (_, mut first) = connections.recv().await.unwrap();
            answer(&mut first, "GET", "/status", None).await;
            answer(&mut first, "GET", "/wda/locked", None).await;
            drop(first);
            let (_, mut second) = connections.recv().await.unwrap();
            answer(&mut second, "GET", "/status", None).await;
            assert!(connections.try_recv().is_err(), "no more connections");
        });
        for path in ["/status", "/wda/locked"] {
            assert_eq!(transport.send("GET", path, None, Duration::from_secs(2)).await.unwrap().0, 200);
        }
        // the first one closed: read as closed before anything is written on it
        tokio::task::yield_now().await;
        assert_eq!(transport.send("GET", "/status", None, Duration::from_secs(2)).await.unwrap().0, 200);
        serve.await.unwrap();
    }

    /// A kept connection closed without an answer: a GET is sent again on a new one; a tap isn't (it may have been
    /// done), it fails as sent
    #[tokio::test]
    async fn only_a_get_is_sent_again_when_a_kept_connection_dies_unanswered() {
        let (sender, mut connections) = tokio::sync::mpsc::unbounded_channel();
        let transport = DeviceTransport::new(Arc::new(Phone(sender)), crate::runner::WDA_PORT);
        let tap: &[u8] = br#"{"actions":[]}"#;
        let serve = tokio::spawn(async move {
            let (_, mut first) = connections.recv().await.unwrap();
            answer(&mut first, "GET", "/status", None).await;
            hang_up(first, "GET", "/wda/locked", None).await;
            let (_, mut second) = connections.recv().await.unwrap();
            answer(&mut second, "GET", "/wda/locked", None).await;
            hang_up(second, "POST", "/session/S/actions", Some(tap)).await;
            assert!(connections.try_recv().is_err(), "the tap isn't sent again");
        });
        assert_eq!(transport.send("GET", "/status", None, Duration::from_secs(2)).await.unwrap().0, 200);
        assert_eq!(transport.send("GET", "/wda/locked", None, Duration::from_secs(2)).await.unwrap().0, 200);
        let e = transport.send("POST", "/session/S/actions", Some(tap.to_vec()), Duration::from_secs(2)).await;
        assert_eq!(e.unwrap_err().kind(), AFTER_SENT);
        serve.await.unwrap();
    }

    #[test]
    fn only_a_response_read_exactly_to_its_end_leaves_the_connection_usable() {
        assert!(reusable(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"));
        assert!(reusable(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"));
        // read to the connection's end, said to close, or bytes past the end
        assert!(!reusable(b"HTTP/1.1 200 OK\r\n\r\n{}"));
        assert!(!reusable(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}"));
        assert!(!reusable(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}x"));
        assert!(!reusable(b"HTTP/1.1 200 OK\r\nContent"));
        // bytes after the last chunk, a close among other tokens, an HTTP/1.0 answer
        assert!(!reusable(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\nHTTP"));
        assert!(!reusable(b"HTTP/1.1 200 OK\r\nConnection: keep-alive, Close\r\nContent-Length: 2\r\n\r\n{}"));
        assert!(!reusable(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}"));
    }

    /// Answers a request with what `read` says: an error before any byte, or some bytes and then an error
    #[derive(Debug)]
    struct Breaks(&'static [u8], std::io::ErrorKind);

    impl tokio::io::AsyncRead for Breaks {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Err(self.1.into()));
            }
            buf.put_slice(self.0);
            self.0 = b"";
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for Breaks {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            b: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Over the tunnel a connection the other side closed or reset reads as an error, not as its end: before any byte
    /// of the answer it is unanswered (a GET is sent again), after some it failed
    #[tokio::test]
    async fn a_connection_that_errors_before_any_byte_is_unanswered() {
        let (sender, _connections) = tokio::sync::mpsc::unbounded_channel();
        let t = DeviceTransport::new(Arc::new(Phone(sender)), crate::runner::WDA_PORT);
        let req = build_request("GET", "/status", None);
        for kind in [std::io::ErrorKind::BrokenPipe, std::io::ErrorKind::ConnectionReset] {
            let r = t.exchange(Box::new(Breaks(b"", kind)), &req, Duration::from_secs(1)).await;
            assert!(matches!(r, Err(Exchange::Unanswered(_))), "{kind:?}");
            let r = t.exchange(Box::new(Breaks(b"HTTP/1.1 200", kind)), &req, Duration::from_secs(1)).await;
            assert!(matches!(r, Err(Exchange::Failed(_))), "{kind:?}");
        }
    }

    #[test]
    fn failed_request_log_keeps_endpoint_and_time_without_query() {
        for kind in [std::io::ErrorKind::TimedOut, AFTER_SENT, std::io::ErrorKind::NotConnected] {
            let result = Err(std::io::Error::new(kind, "test failure"));
            let line = request_log(
                "POST",
                "/session/A/elements?text=private",
                Took { all: Duration::from_millis(1250), connect: Some(Connect::New(Duration::from_millis(80))) },
                &result,
            );
            assert!(line.contains("POST /session/A/elements"));
            assert!(line.contains("1.25s"));
            assert!(line.contains("0.080s"), "the connect time: {line}");
            assert!(line.contains("test failure"));
            assert!(!line.contains("private"));
            assert!(!line.contains('?'));
        }
    }

    #[test]
    fn successful_request_log_does_not_include_response_body() {
        let result = Ok((200, ResponseBody::from_vec(b"private response".to_vec())));
        let line = request_log("GET", "/status", Took { all: Duration::from_millis(10), connect: None }, &result);
        assert!(line.contains("GET /status"));
        assert!(line.contains("200"));
        assert!(line.contains("0.01s"));
        assert!(!line.contains("private response"));
    }

    #[test]
    fn request_has_length_only_with_body() {
        let get = String::from_utf8(build_request("GET", "/status", None)).unwrap();
        assert!(get.starts_with("GET /status HTTP/1.1\r\n"));
        assert!(!get.contains("Content-Length"));
        let post = String::from_utf8(build_request("POST", "/session", Some(b"{}"))).unwrap();
        assert!(post.contains("Content-Length: 2\r\n") && post.ends_with("\r\n\r\n{}"));
    }

    #[tokio::test]
    async fn oversized_responses_are_refused() {
        // declared too large: refused before reading the body
        let mut declared: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nabc";
        let e = read_response(&mut declared, 100).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        // no length (read until EOF) and more than the limit arrives
        let big = [b"HTTP/1.1 200 OK\r\n\r\n".as_slice(), &[b'x'; 200]].concat();
        let e = read_response(&mut big.as_slice(), 100).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        // within the limit: read whole, the rest of the stream left alone
        let mut ok: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let raw = read_response(&mut ok, 100).await.unwrap();
        assert_eq!(parse_response(raw).unwrap(), (200, b"{}".to_vec()));
    }

    #[test]
    fn parses_content_length_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nServer: x\r\n\r\nhelloEXTRA";
        assert_eq!(parse_response(raw).unwrap(), (200, b"hello".to_vec()));
    }

    /// Chunk extensions and trailers are read through; a size that would overflow, or a chunk not followed by its
    /// CRLF, isn't a body; the end is only taken once the trailers' empty line came
    #[test]
    fn chunked_edges() {
        assert_eq!(dechunk(b"4;ext=1\r\nWiki\r\n0\r\nX-Checksum: 1\r\n\r\n").unwrap(), b"Wiki");
        assert_eq!(dechunk(b"0\r\n\r\n").unwrap(), b"");
        assert!(dechunk(b"0\r\nX-Checksum: 1\r\n").is_none(), "the trailers' end not there yet");
        assert!(dechunk(b"ffffffffffffffff\r\nabc").is_none(), "no overflow, no panic");
        assert!(dechunk(b"4\r\nWikiXX0\r\n\r\n").is_none(), "a chunk runs on past its size");
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\nX-T: 1\r\n\r\n";
        assert!(response_complete(raw), "complete with a trailer");
        assert_eq!(parse_response(raw.to_vec()).unwrap(), (200, b"ok".to_vec()));
    }

    /// A head that doesn't end within 64 KB is refused at once instead of scanned again after every read
    #[tokio::test]
    async fn an_endless_head_is_refused() {
        let mut endless = b"HTTP/1.1 200 OK\r\n".to_vec();
        endless.extend(std::iter::repeat_n(b'x', 200 * 1024));
        let e = read_response(&mut &endless[..], MAX_RESPONSE_BYTES).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn parses_chunked_body() {
        let raw = b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap(), (404, b"abcde".to_vec()));
    }

    #[test]
    fn completeness_does_not_wait_for_eof() {
        // WDA 回 Content-Length 但不关连接：收齐正文就算完整
        assert!(response_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n{}"));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\nContent-Len"));
        assert!(response_complete(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n"));
        // 两者都没有：只能读到 EOF
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\n\r\n{}"));
    }

    #[test]
    fn body_until_eof_and_truncated_body() {
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n{}").unwrap(), (200, b"{}".to_vec()));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort").is_err());
        assert!(parse_response(b"garbage").is_err());
    }

    #[test]
    fn parse_response_body_slices_content_length_and_eof_without_shifting_buffer() {
        // Content-Length: keeps the original buffer allocation and slices past headers without `Vec::drain`.
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nServer: x\r\n\r\n";
        let mut raw = Vec::with_capacity(head.len() + 10);
        raw.extend_from_slice(head);
        raw.extend_from_slice(b"helloEXTRA");
        let orig_ptr = raw.as_ptr();
        let (status, body) = parse_response_body(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body.range, head.len()..head.len() + 5);
        assert_eq!(body.raw.as_ptr(), orig_ptr, "must not reallocate Content-Length buffer");
        assert_eq!(body.as_bytes(), b"hello");
        assert_eq!(body.as_bytes().as_ptr() as usize, (orig_ptr as usize) + head.len());
        assert_eq!(body.into_vec(), b"hello");

        // UntilEof: also slices without shifting.
        let eof_head = b"HTTP/1.1 200 OK\r\n\r\n";
        let mut eof_raw = [eof_head.as_slice(), b"{}"].concat();
        let eof_ptr = eof_raw.as_ptr();
        let (status, eof_body) = parse_response_body(std::mem::take(&mut eof_raw)).unwrap();
        assert_eq!(status, 200);
        assert_eq!(eof_body.range, eof_head.len()..eof_head.len() + 2);
        assert_eq!(eof_body.raw.as_ptr(), eof_ptr);
        assert_eq!(eof_body.as_bytes(), b"{}");

        // Chunked: decodes into an owned buffer at 0..len.
        let chunked_raw =
            b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let (status, chunked_body) = parse_response_body(chunked_raw.as_slice()).unwrap();
        assert_eq!(status, 404);
        assert_eq!(chunked_body.range, 0..5);
        assert_eq!(chunked_body.as_bytes(), b"abcde");
    }

    #[tokio::test]
    async fn device_transport_send_body_slices_zero_copy_reuses_connection_and_decodes_screenshot() {
        use base64::Engine;
        let (sender, mut connections) = tokio::sync::mpsc::unbounded_channel();
        let transport = DeviceTransport::new(Arc::new(Phone(sender)), crate::runner::WDA_PORT);
        let sample_png = b"\x89PNG\r\n\x1a\nhello-screenshot";
        let b64 = base64::engine::general_purpose::STANDARD.encode(sample_png);
        let shot_json = format!(r#"{{"value":"{b64}","sessionId":"S"}}"#);
        let serve = tokio::spawn(async move {
            let (_, mut sock) = connections.recv().await.unwrap();
            // Request 1: raw send_body on /screenshot (Content-Length)
            let expected1 = build_request("GET", "/screenshot", None);
            let mut got1 = vec![0; expected1.len()];
            sock.read_exact(&mut got1).await.unwrap();
            assert_eq!(got1, expected1);
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{shot_json}", shot_json.len());
            sock.write_all(resp.as_bytes()).await.unwrap();

            // Request 2: WdaClient::screenshot_png on the SAME reused keep-alive connection
            let mut got2 = vec![0; expected1.len()];
            sock.read_exact(&mut got2).await.unwrap();
            assert_eq!(got2, expected1);
            sock.write_all(resp.as_bytes()).await.unwrap();

            assert!(connections.try_recv().is_err(), "both requests must share one kept connection");
        });

        let (status, body) = transport.send_body("GET", "/screenshot", None, Duration::from_secs(2)).await.unwrap();
        assert_eq!(status, 200);
        assert!(body.range.start > 0, "DeviceTransport::send_body must slice past HTTP headers without drain");
        assert!(std::str::from_utf8(body.as_bytes()).unwrap().contains(&b64));

        let client = crate::WdaClient::new(transport);
        assert_eq!(client.screenshot_png().await.unwrap(), sample_png);
        serve.await.unwrap();
    }
}
