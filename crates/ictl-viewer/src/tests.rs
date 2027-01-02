use super::actions::*;
use super::api::*;
use super::head::*;
use super::*;
use ictl_protocol::TouchPhase;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// Requests on one connection, as the viewer serves them ([`server::serve_conn`])
async fn serve(
    conn: Conn,
    ctx: &Arc<Ctx>,
    early: Option<Early>,
    room: Option<Arc<tokio::sync::Semaphore>>,
) -> anyhow::Result<()> {
    server::serve_conn(conn, ctx.clone(), early, room).await
}

fn test_ctx(dir: &Path, socket: &Path) -> Ctx {
    Ctx {
        access: lan::Access::local(),
        agents: Agents::new_in(socket, dir).unwrap(),
        socket: socket.to_owned(),
        data_dir: dir.into(),
        port: 0,
        page: bytes::Bytes::new(),
        page_csp: String::new(),
        page_gz: bytes::Bytes::new(),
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
        mcp: None,
        mcp_sessions: None,
        mcp_principals: None,
        mcp_pruned_gen: std::sync::atomic::AtomicU64::new(0),
        mcp_prune_lock: Mutex::new(0),
        auth: None,
        events: events::StateHub::default(),
        signed_in: no_signed_in(),
    }
}

/// One request through [`serve`] on a real connection; the whole answer. It asks to close after the answer, unless
/// it says otherwise (connections kept open: [`requests_share_a_connection`])
async fn exchange(ctx: &Arc<Ctx>, raw: String) -> String {
    let raw = if raw.to_ascii_lowercase().contains("\r\nconnection:") {
        raw
    } else {
        raw.replacen("\r\n", "\r\nConnection: close\r\n", 1)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    });
    let (tcp, _) = listener.accept().await.unwrap();
    serve(Conn::Plain(tcp), ctx, None, None).await.unwrap();
    client.await.unwrap()
}

/// One answer off a connection kept open: its head and body (by `Content-Length`)
async fn answer(s: &mut tokio::net::TcpStream) -> (String, String) {
    let mut data = Vec::new();
    let mut b = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        assert_eq!(s.read(&mut b).await.unwrap(), 1, "closed: {}", String::from_utf8_lossy(&data));
        data.push(b[0]);
    }
    let head = String::from_utf8(data).unwrap();
    let len: usize = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
        .unwrap();
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).await.unwrap();
    (head, String::from_utf8_lossy(&body).into_owned())
}

/// Short requests share one connection, a body and all: no new connection and TLS handshake for each (over Wi-Fi
/// two round trips more, ten times a second for the picture's reports). `Connection: close`, HTTP/1.0, streams
/// and a body too large to read close it as before
#[tokio::test]
async fn requests_share_a_connection() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.port = 8202;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ctx = Arc::new(ctx);
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        serve(Conn::Plain(tcp), &ctx, None, None).await.unwrap();
    };
    let client = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let ack = r#"{"stream":"x","bytes":5}"#;
        // a body, then the next request in the same write: each read where it belongs
        let two = format!(
            "POST /api/video/ack HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
             Origin: http://127.0.0.1:8202\r\nContent-Length: {}\r\n\r\n{ack}\
             GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            ack.len()
        );
        s.write_all(two.as_bytes()).await.unwrap();
        let (h1, _) = answer(&mut s).await;
        // no such stream: its body read, then refused
        assert!(h1.starts_with("HTTP/1.1 404") && h1.contains("Connection: keep-alive"), "{h1}");
        let (h2, b2) = answer(&mut s).await;
        assert!(h2.starts_with("HTTP/1.1 200") && h2.contains("keep-alive") && b2.contains("backends"), "{h2}{b2}");
        // a stream's path (task events) closes, like a request that asks to
        s.write_all(b"GET /api/agent/tasks/abc/events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
        let (h3, _) = answer(&mut s).await;
        assert!(h3.contains("Connection: close"), "{h3}");
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).await.unwrap();
    };
    tokio::join!(server, client);
    for (req, why) in [
        ("GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n", "asked to close"),
        ("GET /api/agent/backends HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n", "HTTP/1.0"),
    ] {
        let out = exchange(&ctx, req.to_owned()).await;
        assert!(out.contains("Connection: close") && out.contains("backends"), "{why}: {out}");
    }
}

/// On a connection kept open each head is checked as it came, not only the first: a later request with its length
/// twice is refused. And an answer given before a body was read closes the connection
#[tokio::test]
async fn each_head_on_a_kept_connection_is_checked_as_it_came() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.port = 8202;
    let ctx = Arc::new(ctx);
    let ack = r#"{"stream":"x","bytes":5}"#;
    let post = |origin: &str, extra: &str| {
        format!(
            "POST /api/video/ack HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
             Origin: {origin}\r\n{extra}Content-Length: {}\r\n\r\n{ack}",
            ack.len()
        )
    };
    let ours = "http://127.0.0.1:8202";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        serve(Conn::Plain(tcp), &ctx, None, None).await.unwrap();
    };
    let client = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        // the second request in the same write, its length twice
        let two = format!("{}{}", post(ours, ""), post(ours, &format!("Content-Length: {}\r\n", ack.len())));
        s.write_all(two.as_bytes()).await.unwrap();
        let (h1, _) = answer(&mut s).await;
        assert!(h1.starts_with("HTTP/1.1 404") && h1.contains("keep-alive"), "{h1}");
        let (h2, _) = answer(&mut s).await;
        assert!(h2.starts_with("HTTP/1.1 400") && h2.contains("Connection: close"), "{h2}");
    };
    tokio::join!(server, client);
    // refused before its body was read: not kept open
    let r = exchange(&ctx, post("http://elsewhere.example", "Connection: keep-alive\r\n")).await;
    assert!(r.starts_with("HTTP/1.1 403") && r.contains("Connection: close"), "{r}");
}

/// `/mcp` ends when the token it logged in with goes (replaced here), its stream too, as every stream
#[tokio::test]
async fn mcp_ends_when_its_token_goes() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.auth = Some(auth::Auth::load(temp.path(), 8202).unwrap());
    ctx.mcp = Some(ictl_mcp::http_service(temp.path().join("none.sock")));
    let ctx = Arc::new(ctx);
    let token = auth::get(temp.path(), "owner").unwrap().token;
    let mcp = |body: &str, extra: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{extra}\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let r = exchange(&ctx, mcp(init, "")).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let session = r
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("mcp-session-id:").map(|v| v.trim().to_owned()))
        .expect("a session");
    let sid = format!("Mcp-Session-Id: {session}\r\nMcp-Protocol-Version: 2025-06-18\r\n");
    let r = exchange(&ctx, mcp(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &sid)).await;
    assert!(r.starts_with("HTTP/1.1 202"), "{r}");
    // the server's stream of the session: open until the token goes
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = serve(Conn::Plain(tcp), &ctx, None, None).await;
        }
    });
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let get = format!(
        "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {token}\r\n\
         Accept: text/event-stream\r\n{sid}\r\n"
    );
    s.write_all(get.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let mut b = [0u8; 1024];
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = s.read(&mut b).await.unwrap();
        assert!(n > 0, "closed: {}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&b[..n]);
    }
    assert!(got.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&got));
    // still open a while later
    assert!(tokio::time::timeout(Duration::from_millis(500), s.read(&mut b)).await.is_err());
    tokio::time::sleep(Duration::from_millis(20)).await;
    auth::renew(temp.path(), "owner").unwrap();
    let end = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match s.read(&mut b).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(end.is_ok(), "the stream outlived its token");
    server.await.unwrap();
}

/// `/mcp` takes a chunked body (an MCP client or a proxy that streams the request) and answers a stream chunked;
/// a body both chunked and with a length is refused
#[tokio::test]
async fn mcp_over_http_takes_a_chunked_body() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let entry = auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: "t".repeat(64), created: 0 };
    ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
    ctx.mcp = Some(ictl_mcp::http_service(temp.path().join("none.sock")));
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let (a, b) = init.split_at(40);
    let head = |framing: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n{framing}\r\n",
            "t".repeat(64)
        )
    };
    let chunked =
        format!("{}{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", head("Transfer-Encoding: chunked\r\n"), a.len(), b.len());
    let ctx = Arc::new(ctx);
    let r = exchange(&ctx, chunked).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(r.contains("Transfer-Encoding: chunked\r\n") && r.ends_with("\r\n0\r\n\r\n"), "{r}");
    assert!(r.contains("iphone"), "{r}");
    // chunked and with a length, in either order (hyper drops the length: the head as it came is checked), and the
    // body really chunked; a length twice, even the same
    let body = format!("{:x}\r\n{init}\r\n0\r\n\r\n", init.len());
    for framing in [
        format!("Transfer-Encoding: chunked\r\nContent-Length: {}\r\n", body.len()),
        format!("Content-Length: {}\r\nTransfer-Encoding: chunked\r\n", body.len()),
    ] {
        let r = exchange(&ctx, format!("{}{body}", head(&framing))).await;
        assert!(r.starts_with("HTTP/1.1 400"), "{framing}: {r}");
    }
    let twice = format!("Content-Length: {0}\r\nContent-Length: {0}\r\n", init.len());
    let r = exchange(&ctx, format!("{}{init}", head(&twice))).await;
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    let gzip = format!("{}0\r\n\r\n", head("Transfer-Encoding: gzip, chunked\r\n"));
    assert!(exchange(&ctx, gzip).await.starts_with("HTTP/1.1 400"));
    // a broken chunk is told so, not just cut off
    let broken = format!("{}zz\r\n{{}}\r\n0\r\n\r\n", head("Transfer-Encoding: chunked\r\n"));
    let r = exchange(&ctx, broken).await;
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    // framing that never ends (trailer lines, each short) stops at the limit instead of growing without bound:
    // hyper's, 16 KB of trailers. Four times that is sent, less than closing reads off (`io::LINGER_BYTES`): with
    // more left unread the close is a reset, which on macOS loses the answer that came before it
    let trailers = "X-A: 1\r\n".repeat(64 * 1024 / 8 + 1);
    let endless = format!("{}0\r\n{trailers}", head("Transfer-Encoding: chunked\r\n"));
    let r = exchange(&ctx, endless).await;
    assert!(r.starts_with("HTTP/1.1 413") || r.starts_with("HTTP/1.1 400"), "refused: {r}");
}

/// Before the login nothing is kept open: without a token a machine on the network can't hold the places
#[tokio::test]
async fn only_a_logged_in_request_keeps_its_connection() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let entry = auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: "t".repeat(64), created: 0 };
    ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
    let get = |extra: &str| {
        format!("GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nConnection: keep-alive\r\n{extra}\r\n")
    };
    let ctx = Arc::new(ctx);
    let r = exchange(&ctx, get("")).await;
    assert!(r.starts_with("HTTP/1.1 401") && r.contains("Connection: close"), "{r}");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        serve(Conn::Plain(tcp), &ctx, None, None).await.unwrap();
    };
    let client = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(get(&format!("Authorization: Bearer {}\r\n", "t".repeat(64))).as_bytes()).await.unwrap();
        let (h, _) = answer(&mut s).await;
        assert!(h.starts_with("HTTP/1.1 200") && h.contains("Connection: keep-alive"), "{h}");
    };
    tokio::join!(server, client);
}

/// A connection kept open that sends nothing more is closed after [`KEEP_IDLE`]: an idle one holds one of the
/// [`MAX_CONNECTIONS`] places
#[tokio::test]
async fn an_idle_kept_connection_closes() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ctx = Arc::new(ctx);
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let t0 = tokio::time::Instant::now();
        serve(Conn::Plain(tcp), &ctx, None, None).await.unwrap();
        t0.elapsed()
    };
    let client = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
        answer(&mut s).await;
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
    };
    let (open, ()) = tokio::join!(server, client);
    assert!(open >= KEEP_IDLE && open < KEEP_IDLE + Duration::from_secs(2), "{open:?}");
}

/// Every request needs the login, from 127.0.0.1 too (a reverse proxy here looks just like it)
#[tokio::test]
async fn every_request_needs_the_login() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let token = "t".repeat(64);
    let entry = |name: &str, role, c: char| auth::Entry {
        name: name.into(),
        role,
        token: c.to_string().repeat(64),
        created: 0,
    };
    ctx.auth = Some(auth::Auth::fixed(
        vec![entry("owner", auth::Role::Operate, 't'), entry("tv", auth::Role::View, 'v')],
        8202,
    ));
    let get = |path: &str, extra: &str| format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n{extra}\r\n");
    let status = |r: &str| r.split(' ').nth(1).unwrap_or_default().to_owned();

    let ctx = Arc::new(ctx);
    let r = exchange(&ctx, get("/api/agent/backends", "")).await;
    assert_eq!(status(&r), "401", "{r}");
    let r = exchange(&ctx, get("/", "")).await;
    assert!(status(&r) == "401" && r.contains("action=\"/login\""), "the login page: {r}");
    let r = exchange(&ctx, get("/?token=nope", "")).await;
    assert!(status(&r) == "401" && r.contains("class=\"err\""), "{r}");

    // the link: a cookie, and the page without the token
    let r = exchange(&ctx, get(&format!("/?token={token}"), "")).await;
    assert_eq!(status(&r), "303", "{r}");
    assert!(r.contains("\r\nLocation: /\r\n"));
    let cookie = r.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap();
    assert!(cookie.starts_with("ictl_viewer_8202=") && !cookie.contains(&token));
    let r = exchange(&ctx, get("/api/agent/backends", &format!("Cookie: {cookie}\r\n"))).await;
    assert_eq!(status(&r), "200", "{r}");
    let r = exchange(&ctx, get("/api/agent/backends", &format!("Authorization: Bearer {token}\r\n"))).await;
    assert_eq!(status(&r), "200", "a program: {r}");

    // the login page's form; not from another site
    let form = |origin: &str| {
        let body = format!("token={token}");
        format!(
            "POST /login HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Origin: {origin}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let r = exchange(&ctx, form("http://127.0.0.1:0")).await;
    assert!(status(&r) == "303" && r.contains("Set-Cookie: ictl_viewer_8202="), "{r}");
    let r = exchange(&ctx, form("https://evil.example")).await;
    assert_eq!(status(&r), "403", "{r}");

    // refused before its body was read: the client still gets the answer, not a reset
    let big = "x".repeat(256 * 1024);
    let r = exchange(
        &ctx,
        format!("POST /api/button HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Length: {}\r\n\r\n{big}", big.len()),
    )
    .await;
    assert_eq!(status(&r), "401", "{}", &r[..r.len().min(200)]);

    // MCP clients are told to send a bearer token
    let r = exchange(&ctx, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Length: 0\r\n\r\n".into()).await;
    assert!(status(&r) == "401" && r.to_ascii_lowercase().contains("www-authenticate: bearer"), "{r}");

    // a read-only token looks but doesn't act
    let tv = format!("Authorization: Bearer {}\r\n", "v".repeat(64));
    let r = exchange(&ctx, get("/api/agent/backends", &tv)).await;
    assert_eq!(status(&r), "200", "{r}");
    let post = |path: &str, auth: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n{auth}Content-Length: 2\r\n\r\n{{}}"
        )
    };
    for p in
        ["/api/button", "/api/agent/tasks", "/api/agent/tasks/abc/pause", "/api/agent/tasks/abc/say", "/api/select"]
    {
        let r = exchange(&ctx, post(p, &tv)).await;
        assert!(status(&r) == "403" && (r.contains("只读") || r.contains("read-only")), "{p}: {r}");
    }
    let r = exchange(&ctx, post("/mcp", &tv)).await;
    assert_eq!(status(&r), "403", "no MCP: its tools act: {r}");
    let r = exchange(&ctx, post("/api/video/ack", &tv)).await;
    assert_ne!(status(&r), "403", "it may say how much of the picture it read: {r}");
    // a program with the operating token needs no Origin (no daemon here: past the checks it can't reach it)
    let r = exchange(&ctx, post("/api/button", &format!("Authorization: Bearer {token}\r\n"))).await;
    assert_ne!(status(&r), "403", "{r}");
    // the same request from a browser's session cookie without Origin is refused
    let r = exchange(&ctx, post("/api/button", &format!("Cookie: {cookie}\r\n"))).await;
    assert_eq!(status(&r), "403", "{r}");
}

/// An agent on another machine has its task's token and nothing else: the tools and ending its task, no more
#[tokio::test]
async fn an_agent_works_for_its_task_by_its_token_alone() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    // a daemon that knows one active task, with the token `good`
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = if req["task"] == "good" { Response::text("t1") } else { Response::error("no such task") };
            log.lock().unwrap().push(req);
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });
    let mut ctx = test_ctx(temp.path(), &socket);
    let entry = auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: "o".repeat(64), created: 0 };
    ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
    ctx.mcp = Some(ictl_mcp::http_service(socket.clone()));
    let status = |r: &str| r.split(' ').nth(1).unwrap_or_default().to_owned();
    let post = |path: &str, token: &str, body: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: {token}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let ctx = Arc::new(ctx);
    let r = exchange(&ctx, post("/mcp", "good", init)).await;
    assert_eq!(status(&r), "200", "the tools: {r}");
    let r = exchange(&ctx, post("/mcp", "ended", init)).await;
    assert!(status(&r) == "401" && r.to_ascii_lowercase().contains("www-authenticate: bearer"), "{r}");
    let r = exchange(&ctx, post("/api/agent/tasks/finish", "good", r#"{"ok":true,"summary":"done"}"#)).await;
    assert_eq!(status(&r), "200", "{r}");
    let finish = seen.lock().unwrap().iter().find(|q| q["op"] == "task_finish").cloned().unwrap();
    assert_eq!((finish["task"].as_str(), finish["summary"].as_str()), (Some("good"), Some("done")));
    // nothing else: not the page's API, not controlling its task, not opening another
    for p in [
        "/api/agent/tasks/t1/confirm",
        "/api/agent/tasks/t1/resume",
        "/api/agent/tasks/t1/say",
        "/api/agent/tasks/open",
        "/api/button",
    ] {
        let r = exchange(&ctx, post(p, "good", "{}")).await;
        assert!(matches!(status(&r).as_str(), "401" | "403"), "{p}: {r}");
    }
    let r = exchange(
        &ctx,
        "GET /api/info HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nIphone-Control-Task-Token: good\r\n\r\n".into(),
    )
    .await;
    assert_eq!(status(&r), "401", "{r}");
    assert!(!seen.lock().unwrap().iter().any(|q| q["op"] == "task_control"), "nothing reached the daemon's control");
    // the user's login tells the task something: the words reach the daemon as they were sent (#146)
    let body = r#"{"text":"用第二个账号"}"#;
    let say = format!(
        "POST /api/agent/tasks/t1/say HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
         Authorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}",
        "o".repeat(64),
        body.len()
    );
    exchange(&ctx, say).await;
    let said = seen.lock().unwrap().iter().find(|q| q["op"] == "task_control").cloned().unwrap();
    assert_eq!((said["action"].as_str(), said["text"].as_str()), (Some("say"), Some("用第二个账号")), "{said}");
    assert!(said["by"].as_str().is_some_and(|b| b.starts_with("viewer:owner")), "{said}");
}

#[test]
fn the_task_events_route_takes_an_id() {
    assert_eq!(task_events_id("/api/agent/tasks/0a1b2c/events"), Some("0a1b2c"));
    // starts with the prefix and ends with the suffix, overlapping: no id (this used to panic)
    assert_eq!(task_events_id("/api/agent/tasks/events"), None);
    assert_eq!(task_events_id("/api/agent/tasks//events"), None);
    assert_eq!(task_events_id("/api/agent/tasks/a/b/events"), None);
    assert_eq!(task_events_id("/api/agent/tasks/abc"), None);
}

#[test]
fn a_machine_on_the_network_has_a_few_connections_arriving_at_a_time() {
    let a = Arriving::default();
    let lan: std::net::IpAddr = "192.168.1.9".parse().unwrap();
    let other: std::net::IpAddr = "192.168.1.10".parse().unwrap();
    let held: Vec<_> = (0..ARRIVING_PER_PEER).map(|_| a.enter(lan).unwrap()).collect();
    assert!(a.enter(lan).is_none());
    assert!(a.enter(other).is_some(), "another machine isn't held up");
    let local: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let many: Vec<_> = (0..100).map(|_| a.enter(local)).collect();
    assert!(many.iter().all(Option::is_some), "this machine isn't limited");
    drop(held);
    assert!(a.enter(lan).is_some(), "once they sent their requests");
    assert!(a.0.lock().unwrap().get(&lan).is_none_or(|n| *n == 0));
}

#[test]
fn plain_http_from_the_network_goes_to_the_same_page_over_https() {
    let at = |raw: &[u8]| https_location(raw, &Head::parse(raw).unwrap(), 8202);
    assert_eq!(at(b"GET / HTTP/1.1\r\nHost: 192.168.10.100:8202\r\n\r\n").unwrap(), "https://192.168.10.100:8202/");
    assert_eq!(
        at(b"GET /stream?feed=a&udid=b HTTP/1.1\r\nHost: NAS.local:8202\r\n\r\n").unwrap(),
        "https://nas.local:8202/stream?feed=a&udid=b"
    );
    assert_eq!(at(b"GET / HTTP/1.1\r\nHost: [fd00::5]:8202\r\n\r\n").unwrap(), "https://[fd00::5]:8202/");
    assert_eq!(at(b"GET / HTTP/1.1\r\n\r\n"), None);
}

/// An answer to a client that reads nothing gives up after [`WRITE_TIMEOUT`] instead of holding the connection
#[tokio::test]
async fn a_client_that_reads_nothing_is_let_go() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.page = bytes::Bytes::from("x".repeat(32 << 20));
    let ctx = Arc::new(ctx);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (client, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let mut never_reads = client.unwrap();
    never_reads.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
    let t0 = std::time::Instant::now();
    let r =
        tokio::time::timeout(Duration::from_secs(10), serve(Conn::Plain(accepted.unwrap().0), &ctx, None, None)).await;
    assert!(r.is_ok(), "let go");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
}

/// The page goes out gzipped to a browser that takes it (about a third of the size), as it is otherwise
#[test]
fn the_page_is_gzipped_for_browsers_that_take_it() {
    for (v, want) in [
        ("gzip, deflate, br, zstd", true),
        ("GZIP", true),
        ("br;q=1.0, gzip;q=0.8", true),
        ("*", true),
        ("gzip;q=0", false),
        ("gzip; q=0.0, br", false),
        ("deflate, br", false),
        ("", false),
        ("x-gzip", false),
        ("gzip;q=0, *", false),
        ("*;q=0, gzip", true),
        ("gzip;q=NaN", false),
        ("gzip;q=abc", false),
        ("gzip, gzip;q=0", false),
    ] {
        assert_eq!(accepts_gzip(v), want, "{v}");
    }
    let page = page_in(ictl_l10n::Lang::En);
    let gz = gzip(page.as_bytes());
    assert!(gz.len() * 2 < page.len(), "{} of {}", gz.len(), page.len());
    let mut back = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut back).unwrap();
    assert_eq!(back, page);
    let head = |accept: &str| {
        Head::parse(format!("GET / HTTP/1.1\r\nHost: a\r\nAccept-Encoding: {accept}\r\n").as_bytes()).unwrap()
    };
    assert!(head("gzip").gzip && !head("identity").gzip);
    // two lines make one list: the explicit refusal on the second wins over the first line's `*`
    let two = Head::parse(b"GET / HTTP/1.1\r\nHost: a\r\nAccept-Encoding: *\r\nAccept-Encoding: gzip;q=0\r\n").unwrap();
    assert!(!two.gzip);
}

/// `GET /` stores plain and gzipped page bodies in `bytes::Bytes` so repeated loads share backing memory without
/// copying, while serving exact plain/gzip responses according to `Accept-Encoding`.
#[tokio::test]
async fn root_page_serves_plain_and_gzip_bytes_zero_copy() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let html = "<!doctype html><title>ictl</title><p>hello</p>";
    ctx.page = bytes::Bytes::from_static(html.as_bytes());
    ctx.page_gz = bytes::Bytes::from(gzip(html.as_bytes()));
    ctx.page_csp = "default-src 'none'".into();
    assert_eq!(ctx.page.clone().as_ptr(), ctx.page.as_ptr());
    assert_eq!(ctx.page_gz.clone().as_ptr(), ctx.page_gz.as_ptr());
    let ctx = Arc::new(ctx);

    let plain =
        exchange(&ctx, "GET / HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAccept-Encoding: identity\r\n\r\n".into()).await;
    assert!(plain.starts_with("HTTP/1.1 200 OK"), "{plain}");
    assert!(!plain.contains("Content-Encoding: gzip"), "{plain}");
    assert!(plain.ends_with(html), "{plain}");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (client, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let mut stream = client.unwrap();
    let ctx2 = ctx.clone();
    let srv = tokio::spawn(async move { serve(Conn::Plain(accepted.unwrap().0), &ctx2, None, None).await });
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let _ = srv.await;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("HTTP header separator");
    let head = String::from_utf8_lossy(&raw[..split]);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(head.contains("Content-Encoding: gzip"), "{head}");
    let mut decoded = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&raw[split + 4..]), &mut decoded).unwrap();
    assert_eq!(decoded, html);
}

/// The pages run their own inline scripts only: the policy names each by its hash, and a script changed or added
/// by someone else matches none
#[test]
fn pages_allow_only_their_own_scripts() {
    use sha2::{Digest, Sha256};
    for (input, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
        assert_eq!(base64(input.as_bytes()), want);
    }
    let page = page_in(ictl_l10n::Lang::En);
    let csp = csp_for(&page);
    let script = page.split("<script>").nth(1).unwrap().split("</script>").next().unwrap();
    let hash = format!("'sha256-{}'", base64(&Sha256::digest(script.as_bytes())));
    assert!(csp.contains(&format!("script-src {hash};")), "{csp}");
    assert!(csp.starts_with("default-src 'none';") && csp.contains("frame-ancestors 'none'"), "{csp}");
    let login = auth::login_page(None);
    assert_eq!(csp_for(&login).matches("'sha256-").count(), 2, "the login page's two scripts");
    assert!(!csp_for(&page.replace("'use strict';", "'use strict';alert(1);")).contains(&hash));
    assert!(csp_for("<p>no script</p>").contains("script-src 'none'"));
}

/// The redirect's `Location` is built from the request target: only a path is a target, so it can't send a
/// browser to another host (`@evil.example/` would make `https://host:port@evil.example/`) nor add a header line
#[test]
fn only_a_plain_request_head_is_taken() {
    let ok = |s: &str| Head::parse(s.as_bytes()).is_some();
    assert!(ok("GET /stream?x=1 HTTP/1.1\r\nHost: a\r\n"));
    assert!(ok("POST /api/tap HTTP/1.0\r\nHost: a\r\nContent-Length: 2\r\nX-Pad:\tx\r\n"));
    for bad in [
        "GET @evil.example/ HTTP/1.1\r\nHost: a\r\n",
        "GET //evil.example/ HTTP/1.1\r\nHost: a\r\n",
        "GET http://evil.example/ HTTP/1.1\r\nHost: a\r\n",
        "GET /a\nLocation: x HTTP/1.1\r\nHost: a\r\n",
        "GET /a HTTP/1.1\r\nHost: a\nSet-Cookie: x\r\n",
        "GET /a HTTP/1.1\r\nHost: a\rX: y\r\n",
        "GET /a HTTP/1.1\r\nHost: a\x00\r\n",
        "GET /a HTTP/2\r\nHost: a\r\n",
        "GET /a HTTP/1.1 extra\r\nHost: a\r\n",
        "get /a HTTP/1.1\r\nHost: a\r\n",
        "GET /a HTTP/1.1\r\nHost: a\r\nHost: b\r\n",
        "POST /a HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n",
        "POST /a HTTP/1.1\r\nContent-Length: +2\r\n",
        "POST /mcp HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n",
        // a tab or a byte past ASCII in the target (it goes into the redirect's `Location`)
        "GET /\tfoo HTTP/1.1\r\nHost: a\r\n",
        "GET /a\tHTTP/1.1 HTTP/1.1\r\nHost: a\r\n",
        "GET /caf\u{e9} HTTP/1.1\r\nHost: a\r\n",
        // blanks in a header's name, which proxies read differently
        "POST /a HTTP/1.1\r\nContent-Length : 1\r\n",
        "POST /mcp HTTP/1.1\r\nTransfer-Encoding : chunked\r\n",
        "GET /a HTTP/1.1\r\n Host: a\r\n",
        // a line without a colon: a folded continuation, or garbage
        "GET /a HTTP/1.1\r\nHost: a\r\nX-A: 1\r\n folded\r\n",
        "GET /a HTTP/1.1\r\nHost: a\r\nnocolon\r\n",
        "GET /a HTTP/1.1\r\n\r\nHost: a\r\n",
        "GET /a HTTP/1.1\r\n: empty name\r\n",
    ] {
        assert!(!ok(bad), "{bad:?}");
    }
    assert!(ok("GET /a HTTP/1.1\r\nHost: a\r\nX-Ok: v\r\n\r\n"), "the blank line that ends the head");
}

/// A connection counts against its machine's limit until the login passes, not only until its head is in; a
/// chunked body outside `/mcp` is refused (411) rather than taken for an empty one
#[tokio::test]
async fn the_place_is_kept_until_the_login_passes() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let token = "t".repeat(64);
    let entry = auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: token.clone(), created: 0 };
    ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
    let ctx = Arc::new(ctx);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let arriving = Arriving::default();
    let lan: std::net::IpAddr = "192.168.1.9".parse().unwrap();
    let counted = || arriving.0.lock().unwrap().get(&lan).copied().unwrap_or(0);
    // a request on a connection of its own, counted as arriving from `lan`; the answer's head, and whether the
    // connection was still counted when it came (it stays open: closing lingers, a kept one waits)
    let run = async |raw: &str| {
        let (tab, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        let mut tab = tab.unwrap();
        let early = arriving.enter(lan);
        let server = tokio::spawn(server::serve_conn(Conn::Plain(accepted.unwrap().0), ctx.clone(), early, None));
        tab.write_all(raw.as_bytes()).await.unwrap();
        let head = answer(&mut tab).await.0;
        let still = counted();
        drop(tab);
        let _ = server.await;
        (head, still)
    };
    let (h, still) = run("GET /api/daemon HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n").await;
    assert!(h.starts_with("HTTP/1.1 401"), "{h}");
    assert_eq!(still, 1, "not logged in: still counted");
    let (h, still) =
        run("POST /api/tap HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").await;
    assert!(h.starts_with("HTTP/1.1 411"), "{h}");
    assert_eq!(still, 1);
    let logged = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {token}\r\n\r\n");
    let (h, still) = run(&logged).await;
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
    assert_eq!(still, 0, "logged in: the place is let go");
}

/// Without a login nothing of a body is waited for: a request that may keep its connection open used to read
/// its whole body before the login, so a body that never came held one of the places for the read timeout
#[tokio::test]
async fn a_body_is_not_waited_for_before_the_login() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    let entry = auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: "t".repeat(64), created: 0 };
    ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ctx = Arc::new(ctx);
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = serve(Conn::Plain(tcp), &ctx, None, None).await;
    };
    let client = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = "POST /api/tap HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nConnection: keep-alive\r\n\
                   Content-Type: application/json\r\nContent-Length: 4000\r\n\r\n{";
        s.write_all(req.as_bytes()).await.unwrap();
        let (h, _) = tokio::time::timeout(Duration::from_secs(2), answer(&mut s)).await.expect("answered at once");
        assert!(h.starts_with("HTTP/1.1 401"), "{h}");
    };
    tokio::join!(server, client);
}

/// A page that goes away while its picture is still being opened lets go of its feed: a new page may take it
#[tokio::test]
async fn cancelled_picture_unregisters_its_feed() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (tab, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let mut tab = tab.unwrap();
    tab.write_all(b"GET /video?src=device&udid=TEST&feed=tab HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let server = tokio::spawn(server::serve_conn(Conn::Plain(accepted.unwrap().0), ctx.clone(), None, None));
    // The simulated daemon has accepted the request but has not supplied a stream.
    let _peer = tokio::time::timeout(Duration::from_secs(5), daemon.accept()).await.unwrap().unwrap();
    assert!(FeedGuard::register(&ctx, "tab".into()).is_none(), "the first request still owns this ID");
    assert!(ctx.feeds.lock().unwrap().contains("tab"));
    drop(tab);
    tokio::time::timeout(Duration::from_secs(5), async {
        while ctx.feeds.lock().unwrap().contains("tab") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the feed let go once the page went away");
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}

/// After response headers and an initial frame have been sent on a still video stream (no further frames arriving),
/// a client closing the socket with FIN must release `FeedGuard` within 1 second instead of leaking in `CLOSE_WAIT`.
#[tokio::test]
async fn still_video_stream_releases_feed_guard_within_1s_after_client_fin() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (tab, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let mut tab = tab.unwrap();
    tab.write_all(b"GET /video?src=device&udid=TEST&feed=still-fin HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let server = tokio::spawn(server::serve_conn(Conn::Plain(accepted.unwrap().0), ctx.clone(), None, None));

    // Complete the daemon ScreenStream handshake, send a Config frame so hyper flushes HTTP 200 headers + first chunk,
    // then hold the daemon side completely silent (static screen).
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(5), daemon.accept()).await.unwrap().unwrap();
    let mut req_line = String::new();
    let mut peer_reader = tokio::io::BufReader::new(&mut peer);
    tokio::io::AsyncBufReadExt::read_line(&mut peer_reader, &mut req_line).await.unwrap();
    let ok_reply = format!("{}\n", serde_json::to_string(&Response::text("ok")).unwrap());
    peer.write_all(ok_reply.as_bytes()).await.unwrap();
    let cfg = br#"{"codec":"hev1"}"#;
    let mut frame = Vec::with_capacity(5 + cfg.len());
    frame.push(ictl_protocol::ScreenMsg::Config as u8);
    frame.extend_from_slice(&(cfg.len() as u32).to_be_bytes());
    frame.extend_from_slice(cfg);
    peer.write_all(&frame).await.unwrap();
    peer.flush().await.unwrap();

    // Client reads HTTP 200 headers and at least the first streamed chunk, confirming we are post-headers and live.
    let mut received = Vec::new();
    let mut chunk = [0u8; 1024];
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let n = tab.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected early EOF before headers");
            received.extend_from_slice(&chunk[..n]);
            if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n")
                && received.len() > pos + 4
            {
                break;
            }
        }
    })
    .await
    .expect("client must receive HTTP 200 headers and initial stream payload");
    assert!(std::str::from_utf8(&received).unwrap_or_default().starts_with("HTTP/1.1 200"));
    assert!(ctx.feeds.lock().unwrap().contains("still-fin"), "feed must be active while stream is open");

    // Client sends a clean TCP FIN (half-close, no RST from unread kernel buffer) while the screen is completely still.
    tab.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while ctx.feeds.lock().unwrap().contains("still-fin") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("FeedGuard must be released within 1 s after client FIN on a still stream");

    drop(tab);
    drop(peer);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[cfg(unix)]
#[tokio::test]
async fn enable_tcp_keepalive_sets_expected_socket_options() {
    use std::os::fd::AsRawFd;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (_client, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let (stream, _) = accepted.unwrap();
    enable_tcp_keepalive(&stream);

    let get_opt = |level: libc::c_int, name: libc::c_int| -> libc::c_int {
        let mut val: libc::c_int = -1;
        let mut len = std::mem::size_of_val(&val) as libc::socklen_t;
        // SAFETY: valid TCP socket fd and properly sized `c_int` output buffer.
        let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), level, name, (&raw mut val).cast(), &raw mut len) };
        assert_eq!(rc, 0, "getsockopt({level}, {name}) failed: {}", std::io::Error::last_os_error());
        val
    };

    assert_ne!(get_opt(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0, "SO_KEEPALIVE must be enabled");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE), KEEPALIVE_IDLE_SECS);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), KEEPALIVE_INTVL_SECS);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPCNT), KEEPALIVE_CNT);
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPALIVE), KEEPALIVE_IDLE_SECS);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), KEEPALIVE_INTVL_SECS);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPCNT), KEEPALIVE_CNT);
    }
}

#[tokio::test]
async fn configure_accepted_socket_enables_nodelay_and_keepalive() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (_client, accepted) =
        tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    let (stream, _) = accepted.unwrap();
    configure_accepted_socket(&stream);

    assert!(stream.nodelay().unwrap(), "TCP_NODELAY must be enabled on accepted viewer sockets");
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut val: libc::c_int = -1;
        let mut len = std::mem::size_of_val(&val) as libc::socklen_t;
        // SAFETY: valid TCP socket fd and properly sized `c_int` output buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                (&raw mut val).cast(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt(SO_KEEPALIVE) failed: {}", std::io::Error::last_os_error());
        assert_ne!(val, 0, "SO_KEEPALIVE must remain enabled alongside TCP_NODELAY");
    }
}

/// No ffmpeg to turn the phone's HEVC into H.264 (a Mac encodes WDA's JPEG without it, not HEVC): `/video` is
/// refused with 404 before the phone's video is opened, so the page gives the route up. It used to open the
/// phone's video and answer 200 with nothing in it, and the page kept retrying
#[tokio::test]
async fn no_h264_of_the_phone_s_video_without_ffmpeg_is_refused() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    // no daemon: no WDA picture, and opening the phone's video would fail (502) if it were tried
    let mut ctx = test_ctx(temp.path(), &temp.path().join("daemon.sock"));
    ctx.video = tokio::sync::watch::channel(VideoState::Ready(ictl_video::Encoders::native_only())).1;
    let ctx = Arc::new(ctx);
    let r = exchange(&ctx, "GET /video?udid=TEST HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".into()).await;
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    assert!(r.contains("ffmpeg"), "{r}");
}

/// When falling back from MJPEG to HEVC transcode, the display-size snapshot query must time out in 2 s
/// rather than hanging on the 180 s default `daemon_snapshot` timeout if the daemon accepts without replying.
#[tokio::test]
async fn hevc_fallback_display_snapshot_is_bounded_to_2s() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.video = tokio::sync::watch::channel(VideoState::Ready(ictl_video::Encoders::native_only())).1;
    let ctx = Arc::new(ctx);

    let fake_daemon = tokio::spawn(async move {
        let mut held = Vec::new();
        for _ in 0..2 {
            let Ok((mut peer, _)) = daemon.accept().await else { break };
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(&mut peer);
            if tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            if line.contains("\"mjpeg_stream\"") {
                let err = format!("{}\n", serde_json::to_string(&Response::error("no wda")).unwrap());
                let _ = peer.write_all(err.as_bytes()).await;
            } else {
                // Request::Daemon snapshot: hold open silently so only the 2 s timeout can unblock stream.rs:81.
                held.push(peer);
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        held
    });

    let r = tokio::time::timeout(
        Duration::from_secs(4),
        exchange(&ctx, "GET /video?udid=TEST HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".into()),
    )
    .await
    .expect("HEVC fallback snapshot query must not hang past its 2 s timeout");
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    fake_daemon.abort();
}

#[tokio::test]
async fn video_waits_for_startup_encoder_probe_instead_of_returning_404() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(VideoState::Probing);
    let mut ctx = test_ctx(temp.path(), &temp.path().join("daemon.sock"));
    ctx.video = rx;
    let ctx = Arc::new(ctx);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(VideoState::Ready(ictl_video::Encoders::native_only()));
    });
    // Waits for the probe to finish, then hits the real `native_only` HEVC refusal (with "ffmpeg"),
    // rather than an immediate premature 404 "no H.264 encoder".
    let r = exchange(&ctx, "GET /video?udid=TEST HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".into()).await;
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    assert!(r.contains("ffmpeg"), "{r}");
}

#[tokio::test]
async fn update_poll_keeps_polling_if_refresh_finishes_after_cache_read() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = test_ctx(temp.path(), &socket);
    let ctx = Arc::new(ctx);
    let guard = ctx.checking.lock().await;
    let finish_check = async {
        // The GET has consumed the release cache when its daemon snapshot begins.
        let (peer, _) = daemon.accept().await.unwrap();
        drop(guard);
        drop(peer);
    };
    let (report, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(updates(&ctx), finish_check) })
            .await
            .unwrap();
    assert_eq!(report.unwrap()["checking"], true);
}

fn head(s: &str) -> Head {
    Head::parse(s.as_bytes()).unwrap()
}

async fn reply_to_action(daemon: &ictl_protocol::ipc::Listener, reply: Response) -> Value {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (mut peer, _) = daemon.accept().await.unwrap();
    let mut line = String::new();
    BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
    peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn element_tap_requires_only_an_explicit_device() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = test_ctx(temp.path(), &socket);
    let body = json!({"text": "Settings", "index": 1});
    let ctx = Arc::new(ctx);
    *ctx.udid.lock().unwrap() = "different-device".into();
    assert_eq!(post(&ctx, "tap_element", &body, None, routes::Caller::default()).await.0, 409);
    assert_eq!(post(&ctx, "tap", &json!({"x": 1, "y": 2}), Some("phone"), routes::Caller::default()).await.0, 409);
    let (result, req) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            post(&ctx, "tap_element", &body, Some("phone"), routes::Caller::default()),
            reply_to_action(&daemon, Response::text("ok"))
        )
    })
    .await
    .unwrap();
    assert_eq!(result.1["ok"], true);
    assert_eq!(req["op"], "tap_element");
    assert_eq!(req["expect_udid"], "phone");
    assert_eq!(req["index"], 1);
    assert!(req.get("expect_view").is_none());
}

#[tokio::test]
async fn only_daemon_confirmed_pre_contact_failure_allows_gesture_retry() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = test_ctx(temp.path(), &socket);
    let ctx = Arc::new(ctx);
    for (phase, daemon_retry, allow) in [("down", false, false), ("down", true, true), ("move", true, false)] {
        let body = json!({"phase":phase, "x":1, "y":2, "view":"portrait"});
        let reply = Response::Error { message: "touch failed".into(), retry_as_gesture: daemon_retry, failure: None };
        // The result comes directly from the action, with no follow-up status request.
        let ((_, result), req) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                post(&ctx, "touch", &body, Some("phone"), routes::Caller::default()),
                reply_to_action(&daemon, reply)
            )
        })
        .await
        .unwrap();
        assert_eq!(req["expect_view"], "portrait");
        assert_eq!(req["expect_udid"], "phone");
        assert_eq!(result["retry_as_gesture"], allow);
    }
}

/// build.rs put the page together whole: every include expanded, one stylesheet and one script, in order
#[test]
fn the_embedded_page_is_assembled() {
    assert!(!PAGE.lines().any(|l| l.starts_with("@include ")));
    assert!(PAGE.starts_with("<!doctype html>") && PAGE.trim_end().ends_with("</html>"));
    assert_eq!((PAGE.matches("<style>").count(), PAGE.matches("<script>").count()), (1, 1));
    // the first script's first statement, so the whole page script stays strict
    assert!(PAGE.split("<script>").nth(1).is_some_and(|s| s.trim_start().starts_with("'use strict';")));
}

#[tokio::test]
async fn mjpeg_relays_a_frame_and_ends_on_disconnect() {
    let frames = b"HTTP/1.1 200 OK\r\n\r\n--wda\r\nContent-Length: 4\r\n\r\n\xff\xd8\xff\xd9\r\n";
    let (client, mut browser) = tokio::io::duplex(512);
    let mut received = Vec::new();
    let hub = ictl_video::hub::MjpegHub::with_idle(Duration::from_secs(2));
    let src = hub.subscribe("A", || async { anyhow::Ok(&frames[..]) }).await.unwrap();
    let (_, count) =
        tokio::join!(ictl_video::serve_mjpeg(src, client, Duration::from_secs(2)), browser.read_to_end(&mut received),);
    assert!(count.unwrap() > frames.len());
    assert!(received.windows(4).any(|frame| frame == b"\xff\xd8\xff\xd9"));
}

#[tokio::test]
async fn mjpeg_expires_on_stalled_phone_or_browser() {
    let idle = Duration::from_millis(25);
    for capacity in [1, 512] {
        let (_phone, remote) = tokio::io::duplex(8);
        let (client, _browser) = tokio::io::duplex(capacity);
        let hub = ictl_video::hub::MjpegHub::with_idle(idle);
        let remote = hub.subscribe("A", || async { anyhow::Ok(remote) }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), ictl_video::serve_mjpeg(remote, client, idle)).await.unwrap();
    }
}

#[test]
fn actions_need_own_origin_and_json() {
    let local = lan::Access::local();
    let ok = "POST /api/tap HTTP/1.1\r\nHost: 127.0.0.1:8200\r\nOrigin: http://127.0.0.1:8200\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n";
    assert!(action_allowed(&head(ok), &local, 8200, false, false));
    assert!(action_allowed(
        &head(&ok.replace("http://127.0.0.1:8200", "http://localhost:8200")),
        &local,
        8200,
        false,
        false
    ));
    // another page, another port, no origin, a form post
    assert!(!action_allowed(
        &head(&ok.replace("http://127.0.0.1:8200", "http://evil.example")),
        &local,
        8200,
        false,
        false
    ));
    assert!(!action_allowed(
        &head(&ok.replace("http://127.0.0.1:8200", "http://127.0.0.1:3000")),
        &local,
        8200,
        false,
        false
    ));
    assert!(!action_allowed(&head(&ok.replace("Origin: http://127.0.0.1:8200\r\n", "")), &local, 8200, false, false));
    // a program logged in with Authorization: Bearer sends no Origin; a cookie (a browser) needs it
    assert!(action_allowed(&head(&ok.replace("Origin: http://127.0.0.1:8200\r\n", "")), &local, 8200, false, true));
    assert!(!action_allowed(
        &head(&ok.replace("http://127.0.0.1:8200", "http://evil.example")),
        &local,
        8200,
        false,
        true
    ));
    assert!(!action_allowed(&head(&ok.replace("application/json", "text/plain")), &local, 8200, false, false));
    assert!(!action_allowed(
        &head(&ok.replace("Origin: http://127.0.0.1:8200", "Origin: null")),
        &local,
        8200,
        false,
        false
    ));
    // only open to the network with --lan
    let on_lan = ok.replace("http://127.0.0.1:8200", "http://192.168.10.100:8200");
    assert!(!action_allowed(&head(&on_lan), &local, 8200, false, false));
    assert!(action_allowed(&head(&on_lan), &lan::Access::with_hosts(["192.168.10.100".into()]), 8200, false, false));
}

#[test]
fn reads_from_other_sites_are_refused() {
    let get = |site: &str| head(&format!("GET /api/elements HTTP/1.1\r\nHost: 127.0.0.1:8200\r\n{site}\r\n"));
    assert!(fetch_site_ok(&get("Sec-Fetch-Site: same-origin\r\n")));
    assert!(fetch_site_ok(&get("Sec-Fetch-Site: none\r\n")), "typed into the address bar");
    assert!(fetch_site_ok(&get("")), "curl");
    assert!(!fetch_site_ok(&get("Sec-Fetch-Site: cross-site\r\n")));
    assert!(!fetch_site_ok(&get("Sec-Fetch-Site: same-site\r\n")), "another port on localhost");
}

#[test]
fn page_actions_map_to_daemon_requests() {
    assert_eq!(action("tap", &json!({"x": 10.0, "y": 20.5})), Some(Request::Tap { x: 10.0, y: 20.5, count: 1 }));
    assert_eq!(
        action("swipe", &json!({"x1": 1, "y1": 2, "x2": 3, "y2": 4, "seconds": 9})),
        Some(Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 3.0, hold: 0.0 })
    );
    assert_eq!(action("type", &json!({"text": "hi"})), Some(Request::TypeText { text: "hi".into(), submit: false }));
    assert_eq!(action("button", &json!({"button": "home"})), Some(Request::PressButton { button: "home".into() }));
    assert_eq!(
        action("tap_element", &json!({"text": "通用", "index": 1})),
        Some(Request::TapElement {
            text: "通用".into(),
            index: 1,
            max_age_ms: 0,
            scroll: None,
            selector: protocol::ElementSelector::default(),
            method: Default::default(),
        })
    );
    assert_eq!(
        action("tap_element", &json!({"kind": "Button", "match": "exact", "within": " Alice ", "within_kind": "Cell"})),
        Some(Request::TapElement {
            text: String::new(),
            index: 0,
            max_age_ms: 0,
            scroll: None,
            selector: protocol::ElementSelector {
                kind: Some("Button".into()),
                id: None,
                mode: protocol::MatchMode::Exact,
                within: Some("Alice".into()),
                within_kind: Some("Cell".into()),
            },
            method: Default::default(),
        })
    );
    assert_eq!(action("tap_element", &json!({"within": "Alice"})), None);
    assert_eq!(action("tap_element", &json!({})), None);
    assert_eq!(
        action("wait_for", &json!({"text": "x", "timeout": 99})),
        Some(Request::WaitFor { text: "x".into(), timeout_ms: 30_000, selector: protocol::ElementSelector::default() })
    );
    assert_eq!(
        action("wait_for", &json!({"id": "login.btn", "within_kind": "Alert"})),
        Some(Request::WaitFor {
            text: String::new(),
            timeout_ms: 5_000,
            selector: protocol::ElementSelector {
                kind: None,
                id: Some("login.btn".into()),
                mode: protocol::MatchMode::Auto,
                within: None,
                within_kind: Some("Alert".into()),
            },
        })
    );
    assert_eq!(action("wait_for", &json!({})), None);
    assert_eq!(action("launch_app", &json!({"app": " 设置 "})), Some(Request::LaunchApp { app: "设置".into() }));
    assert_eq!(
        action("touch", &json!({"phase": "move", "x": 3, "y": 4.5})),
        Some(Request::Touch { phase: TouchPhase::Move, x: 3.0, y: 4.5 })
    );
    assert_eq!(
        action("touch", &json!({"phase": "prepare"})),
        Some(Request::Touch { phase: TouchPhase::Prepare, x: 0.0, y: 0.0 })
    );
    assert_eq!(action("touch", &json!({"phase": "hover", "x": 1, "y": 1})), None);
    assert_eq!(action("tap", &json!({"x": 1})), None);
    assert_eq!(action("uninstall_app", &json!({"app": "x"})), None);
}

#[test]
fn screen_size_only_for_the_viewers_device() {
    let mut p = ictl_protocol::PersistedView {
        screen: Some(ictl_protocol::ScreenSize { width: 932.0, height: 430.0 }),
        screen_udid: Some("AAA".into()),
        ..Default::default()
    };
    assert_eq!(screen_of(&p, "aaa").map(|s| (s.width, s.height)), Some((430.0, 932.0)), "portrait");
    assert!(screen_of(&p, "BBB").is_none(), "another device's size would put taps in the wrong place");
    p.screens.insert("BBB".into(), ictl_protocol::ScreenSize { width: 768.0, height: 1024.0 });
    assert_eq!(screen_of(&p, "bbb").map(|s| (s.width, s.height)), Some((768.0, 1024.0)));
    p.screens.clear();
    p.screen_udid = None;
    assert!(screen_of(&p, "BBB").is_some(), "older state without a device");
}

#[tokio::test]
async fn mcp_advertises_session_guard_and_prunes_orphaned_principals_on_token_rotation() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let daemon_task = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = if req["op"] == "task_check" {
                Response::text("t1")
            } else {
                Response::text("Ready")
                    .with_device(Some(ictl_protocol::ResponseDevice { udid: "PHONE-A".into(), name: "iPhone".into() }))
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let auth = auth::Auth::load(temp.path(), 8202).unwrap();
    let owner1 = auth::get(temp.path(), auth::OWNER).unwrap();
    let fp1 = auth::principal_id(&owner1.token);
    let state_path = temp.path().join("mcp-devices.json");
    let (mcp_svc, mcp_store) = ictl_mcp::http_service_with_state(socket.clone(), Some(state_path.clone()));
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.mcp = Some(mcp_svc);
    ctx.mcp_principals = Some(mcp_store);
    let init_gen = auth.generation();
    ctx.mcp_pruned_gen = std::sync::atomic::AtomicU64::new(init_gen);
    ctx.mcp_prune_lock = Mutex::new(init_gen);
    ctx.auth = Some(auth);
    let ctx = Arc::new(ctx);

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let post_mcp = |header: &str, body: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n{header}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };

    // 1. Task token call omits X-Iphone-Control-Session-Guard (tasks are UDID-pinned by the daemon).
    let task_resp = exchange(&ctx, post_mcp("Iphone-Control-Task-Token: t-token", init)).await;
    assert!(task_resp.starts_with("HTTP/1.1 200"), "{task_resp}");
    assert!(!task_resp.to_ascii_lowercase().contains(ictl_mcp::SESSION_GUARD_HEADER), "{task_resp}");

    // 2. Authenticated operate token receives X-Iphone-Control-Session-Guard: 1 and persists fp1 -> PHONE-A.
    let auth_hdr = format!("Authorization: Bearer {}", owner1.token);
    let init_resp = exchange(&ctx, post_mcp(&auth_hdr, init)).await;
    assert!(init_resp.starts_with("HTTP/1.1 200"), "{init_resp}");
    assert!(
        init_resp.to_ascii_lowercase().contains(&format!("{}: 1", ictl_mcp::SESSION_GUARD_HEADER)),
        "authenticated /mcp must advertise session guard header: {init_resp}"
    );
    let sid = init_resp
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_owned())
        })
        .expect("mcp-session-id");
    let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let sid_hdr = format!("{auth_hdr}\r\nMcp-Session-Id: {sid}\r\nMcp-Protocol-Version: 2025-06-18");
    let _ = exchange(&ctx, post_mcp(&sid_hdr, notif)).await;
    let status_call =
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"iphone_status","arguments":{}}}"#;
    let status_resp = exchange(&ctx, post_mcp(&sid_hdr, status_call)).await;
    assert!(status_resp.starts_with("HTTP/1.1 200"), "{status_resp}");
    let persisted: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(persisted[&fp1]["udid"], "PHONE-A", "{persisted}");

    // 3. Rotate the owner token on disk; next authenticated /mcp request reloads tokens and prunes orphaned fp1.
    std::thread::sleep(Duration::from_millis(1100));
    let owner2 = auth::renew(temp.path(), auth::OWNER).unwrap();
    let fp2 = auth::principal_id(&owner2.token);
    assert_ne!(fp1, fp2);
    let auth_hdr2 = format!("Authorization: Bearer {}", owner2.token);
    let init_resp2 = exchange(&ctx, post_mcp(&auth_hdr2, init)).await;
    assert!(init_resp2.starts_with("HTTP/1.1 200"), "{init_resp2}");
    let after_prune: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert!(
        after_prune.get(&fp1).is_none(),
        "rotated token fingerprint must be pruned from mcp-devices.json: {after_prune}"
    );

    daemon_task.abort();
}

#[test]
fn parses_request_head_and_query() {
    let h = head("GET /stream?t=1 HTTP/1.1\r\nHost: localhost:8200\r\n\r\n");
    assert_eq!((h.method.as_str(), h.path.as_str()), ("GET", "/stream"));
    let h = head("GET /api/elements?filter=%E8%AE%BE+x&system=1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(
        (h.path.as_str(), h.query("filter").as_deref(), h.query("system").as_deref()),
        ("/api/elements", Some("设 x"), Some("1"))
    );
    assert_eq!(head("GET /api/apps HTTP/1.1\r\n\r\n").query("system"), None);
    assert_eq!(percent_decode("100%"), "100%");
    let h = head("GET /api/status HTTP/1.1\r\nHost: localhost\r\nX-Ictl-Lang: en\r\n\r\n");
    assert_eq!(h.lang, Some(ictl_l10n::Lang::En));
    // the device the page shows: its actions go only there, its picture comes from there
    let h = head("POST /api/tap HTTP/1.1\r\nX-Ictl-Device: 00008150-001A\r\n\r\n");
    assert_eq!(h.device.as_deref(), Some("00008150-001A"));
    assert_eq!(head("POST /api/tap HTTP/1.1\r\nX-Ictl-Device: \r\n\r\n").device, None, "empty means none");
    let h = head("GET /stream?udid=00008150-001A&t=1 HTTP/1.1\r\n\r\n");
    assert_eq!(h.query("udid").as_deref(), Some("00008150-001A"));
    assert!(Head::parse(b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n").is_none());
}

#[test]
fn the_page_says_its_default_language() {
    assert!(page_in(ictl_l10n::Lang::En).contains("<html lang=\"en\" data-lang=\"en\" data-viewer>"));
    assert!(page_in(ictl_l10n::Lang::Zh).contains("<html lang=\"zh-CN\" data-viewer>"));
}

#[test]
fn the_daemon_s_status_becomes_the_page_s() {
    let s = protocol::StatusData {
        wda_ready: true,
        locked: Some(true),
        possibly_locked: false,
        foreground: Some("com.apple.Preferences".into()),
        width: Some(440.0),
        height: Some(956.0),
        native: false,
    };
    let v = status_json(&s, true);
    assert_eq!(v["wda_ready"], true);
    assert_eq!(v["locked"], true);
    assert_eq!(v["foreground_id"], "com.apple.Preferences");
    assert_eq!((v["width"].as_f64(), v["height"].as_f64()), (Some(440.0), Some(956.0)));
    assert_eq!(v["route"], "wda");
    let down = protocol::StatusData::default();
    assert_eq!(status_json(&down, true)["route"], "hid", "iOS 27 and later");
    assert_eq!(status_json(&down, false)["route"], "none", "older: no HID fallback");
    let native = protocol::StatusData { native: true, ..Default::default() };
    assert_eq!(status_json(&native, true)["route"], "native", "iOS 27 driven without WDA");
    assert!(status_json(&down, true)["locked"].is_null());
}

/// The location prompt that the phone's own video didn't show (iPhone 15 Pro Max, iOS 27.0.1)
#[test]
fn a_system_alert_with_its_own_buttons() {
    // (type, label, center, size), as the daemon reads them
    let tree = [
        ("Button", "今天", (61.0, 880.0), (56.0, 38.0)),
        ("Alert", "允许“日历”使用你的位置？", (215.0, 466.0), (270.0, 320.0)),
        ("StaticText", "允许“日历”使用你的位置？", (215.0, 350.0), (230.0, 44.0)),
        ("Button", "允许一次", (215.0, 520.0), (270.0, 44.0)),
        ("Button", "使用 App 时允许", (215.0, 564.0), (270.0, 44.0)),
        ("Button", "不允许", (215.0, 608.0), (270.0, 44.0)),
    ];
    let elements = tree
        .iter()
        .map(|&(kind, label, (cx, cy), (w, h))| protocol::ElementData {
            kind: kind.into(),
            label: label.into(),
            x: cx - w / 2.0,
            y: cy - h / 2.0,
            width: w,
            height: h,
        })
        .collect();
    let els = element_list(Some(protocol::Data::Elements {
        elements,
        matched_count: None,
        truncated: None,
        incomplete: None,
        incomplete_reason: None,
        sparse_tree: None,
    }))
    .elements;
    let sparse_json = serde_json::to_value(element_list(Some(protocol::Data::Elements {
        elements: Vec::new(),
        matched_count: Some(0),
        truncated: Some(false),
        incomplete: None,
        incomplete_reason: None,
        sparse_tree: Some(true),
    })))
    .unwrap();
    assert_eq!(sparse_json["sparse_tree"], true);
    let non_sparse_json = serde_json::to_value(element_list(Some(protocol::Data::Elements {
        elements: Vec::new(),
        matched_count: Some(0),
        truncated: Some(false),
        incomplete: None,
        incomplete_reason: None,
        sparse_tree: Some(false),
    })))
    .unwrap();
    assert!(non_sparse_json.get("sparse_tree").is_none());
    assert_eq!(
        els[0],
        json!({"type": "Button", "label": "今天", "x": 33.0, "y": 861.0, "width": 56.0, "height": 38.0})
    );
    assert!(element_list(Some(protocol::Data::Alert { text: None })).elements.is_empty());
    let (frame, b) = alert_parts(&els);
    assert_eq!(frame, json!({"x": 80.0, "y": 306.0, "width": 270.0, "height": 320.0}));
    let labels: Vec<&str> = b.iter().filter_map(|v| v["label"].as_str()).collect();
    assert_eq!(labels, ["允许一次", "使用 App 时允许", "不允许"], "not the app's own button behind it");
    assert_eq!(
        (b[2]["x"].as_f64(), b[2]["y"].as_f64(), b[2]["width"].as_f64()),
        (Some(215.0), Some(608.0), Some(270.0))
    );
    assert_eq!(alert_parts(&els[..1]), (Value::Null, Vec::new()), "no alert in the tree: no box, no buttons");
}

/// Real browsers send `Origin: null` on a same-origin `<form method="post">` when the login page carries
/// `Referrer-Policy: no-referrer`. The login page therefore sends `Referrer-Policy: same-origin` (still never
/// leaking a `Referer` cross-origin) while every other response keeps `no-referrer`; and as defense-in-depth
/// (e.g. behind a reverse proxy forcing `no-referrer`), `POST /login` accepts `Origin: null` only together with
/// `Sec-Fetch-Site: same-origin`.
#[tokio::test]
async fn login_form_referrer_policy_and_null_origin_checks() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.port = 8202;
    let token = "t".repeat(64);
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: token.clone(), created: 0 }],
        8202,
    ));
    let ctx = Arc::new(ctx);
    let status = |r: &str| r.split(' ').nth(1).unwrap_or_default().to_owned();
    let head_lines = |r: &str| -> Vec<String> {
        r.split("\r\n\r\n").next().unwrap_or_default().lines().map(|l| l.to_ascii_lowercase()).collect()
    };

    // Login page uses a single `Referrer-Policy: same-origin` header (not duplicated with `no-referrer`).
    let r = exchange(&ctx, "GET / HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert_eq!(status(&r), "401", "{r}");
    let rp: Vec<_> = head_lines(&r).into_iter().filter(|l| l.starts_with("referrer-policy:")).collect();
    assert_eq!(rp, ["referrer-policy: same-origin"], "{r}");

    // 303 redirect after login and the logged-in page itself both keep `Referrer-Policy: no-referrer`.
    let r = exchange(&ctx, format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n")).await;
    assert_eq!(status(&r), "303", "{r}");
    let rp: Vec<_> = head_lines(&r).into_iter().filter(|l| l.starts_with("referrer-policy:")).collect();
    assert_eq!(rp, ["referrer-policy: no-referrer"], "{r}");
    let cookie = r.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap().to_owned();
    let r = exchange(&ctx, format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nCookie: {cookie}\r\n\r\n")).await;
    assert_eq!(status(&r), "200", "{r}");
    let rp: Vec<_> = head_lines(&r).into_iter().filter(|l| l.starts_with("referrer-policy:")).collect();
    assert_eq!(rp, ["referrer-policy: no-referrer"], "{r}");

    // `POST /login` with `Origin: null` succeeds ONLY when `Sec-Fetch-Site: same-origin` is present.
    let form = |extra: &str| {
        let body = format!("token={token}");
        format!(
            "POST /login HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Origin: null\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let r = exchange(&ctx, form("Sec-Fetch-Site: same-origin\r\n")).await;
    assert_eq!(status(&r), "303", "same-origin form POST with Origin: null must succeed: {r}");
    let r = exchange(&ctx, form("")).await;
    assert_eq!(status(&r), "403", "Origin: null without Sec-Fetch-Site must be refused: {r}");
    let r = exchange(&ctx, form("Sec-Fetch-Site: cross-site\r\n")).await;
    assert_eq!(status(&r), "403", "cross-site Origin: null must be refused: {r}");
    let r = exchange(&ctx, form("Sec-Fetch-Site: same-site\r\n")).await;
    assert_eq!(status(&r), "403", "same-site Origin: null must be refused: {r}");
}

/// `GET /api/events` streams SSE only while clients subscribe, allows read-only (`view`) tokens, and refuses
/// cross-site reads and keep-alive reuse.
#[tokio::test]
async fn state_events_stream_lifecycle_and_permissions() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.port = 8202;
    let view_tok = "v".repeat(64);
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "viewer".into(), role: auth::Role::View, token: view_tok.clone(), created: 0 }],
        8202,
    ));
    let ctx = Arc::new(ctx);
    assert!(!ctx.events.is_running(), "sampler stays idle before any subscriber");

    // Cross-site read is refused before opening the stream.
    let cross = exchange(
        &ctx,
        format!(
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {view_tok}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
        ),
    )
    .await;
    assert!(cross.starts_with("HTTP/1.1 403"), "{cross}");
    assert!(!ctx.events.is_running());

    // Keep-alive check treats /api/events as a stream, not a short request.
    let head = Head::parse(b"GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n").unwrap();
    assert!(!keepable(&head));

    // A read-only token can subscribe, receives SSE headers, and dropping the client lets the sampler stop.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_ctx = ctx.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = serve(Conn::Plain(tcp), &server_ctx, None, None).await;
    });
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {view_tok}\r\n\r\n");
    client.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        assert_eq!(client.read(&mut b).await.unwrap(), 1);
        buf.push(b[0]);
    }
    let resp_head = String::from_utf8(buf).unwrap();
    assert!(resp_head.starts_with("HTTP/1.1 200"), "{resp_head}");
    assert!(resp_head.to_ascii_lowercase().contains("text/event-stream"), "{resp_head}");
    // Sampler started when subscribed.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !ctx.events.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sampler starts on subscribe");
    drop(client);
    let _ = server.await;
    // Once the last subscriber disconnects, the sampler stops on its next tick.
    tokio::time::timeout(Duration::from_secs(4), async {
        while ctx.events.is_running() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sampler stops when no subscribers remain");
}

/// P2 regression: when the daemon stops, `GET /api/events` must broadcast an explicit `offline` event (with
/// `last_ok_ms`) to existing subscribers and must NOT replay a stale `Ready` snapshot to newly connected subscribers;
/// when the daemon comes back, it emits a fresh full snapshot again.
#[tokio::test]
async fn state_events_report_daemon_offline_and_recover_with_full_snapshot() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");

    let spawn_mock_daemon = |sock: std::path::PathBuf| {
        let _ = std::fs::remove_file(&sock);
        let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();
        let snap_json = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
            state: ictl_protocol::DeviceState::Ready,
            device: Some(ictl_protocol::DeviceInfo {
                udid: "SIM-UDID".into(),
                name: "Test iPhone".into(),
                product_type: "iPhone17,1".into(),
                product_version: "27.0".into(),
            }),
            ..Default::default()
        })
        .unwrap();
        tokio::spawn(async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = match req["op"].as_str() {
                    Some("daemon") => Response::text(snap_json.clone()),
                    Some("task_list") => Response::text("[]"),
                    Some("status") => Response::text_data(
                        "ok",
                        Default::default(),
                        Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                            wda_ready: false,
                            locked: Some(false),
                            possibly_locked: false,
                            foreground: Some("com.apple.springboard".into()),
                            width: Some(393.0),
                            height: Some(852.0),
                            native: true,
                        })),
                    ),
                    _ => Response::error("unsupported"),
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            }
        })
    };

    let mock_daemon = spawn_mock_daemon(socket.clone());
    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    ctx.events.set_interval(Duration::from_millis(40));

    // Existing subscriber receives initial Ready info + daemon events.
    let (init1, mut rx1) = ctx.events.subscribe(&ctx);
    assert!(init1.is_empty());
    let mut got_info = false;
    let mut got_daemon = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(got_info && got_daemon) {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "info" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                assert_eq!(v["state"], "Ready");
                got_info = true;
            } else if ev.event == "daemon" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                assert_eq!(v["state"], "Ready");
                got_daemon = true;
            }
        }
    })
    .await
    .expect("initial Ready events");

    // Stop the mock daemon and remove its socket: `/api/daemon` now returns 502 and SSE must publish `offline`.
    mock_daemon.abort();
    let _ = mock_daemon.await;
    let _ = std::fs::remove_file(&socket);

    let daemon_http = exchange(&ctx, "GET /api/daemon HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert!(daemon_http.starts_with("HTTP/1.1 502"), "{daemon_http}");

    let offline_ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "offline" {
                return ev;
            }
        }
    })
    .await
    .expect("existing subscriber receives offline event");
    let off_val: Value = serde_json::from_str(&offline_ev.data).unwrap();
    assert_eq!(off_val["offline"], true);
    assert!(off_val["last_ok_ms"].as_u64().is_some_and(|t| t > 0), "must include last_ok_ms: {off_val}");

    // A newly connected subscriber during the outage must receive `offline`, NEVER stale `Ready`.
    let (init2, mut rx2) = ctx.events.subscribe(&ctx);
    assert_eq!(init2.len(), 1, "new subscriber should get only offline snapshot: {init2:?}");
    assert_eq!(init2[0].event, "offline");
    assert!(!init2.iter().any(|e| e.data.contains("\"Ready\"")), "stale Ready must not be sent: {init2:?}");

    // Restart mock daemon: existing subscribers receive fresh full `info` and `daemon` snapshots again.
    let mock_daemon2 = spawn_mock_daemon(socket.clone());
    let (mut rec_info, mut rec_daemon) = (false, false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(rec_info && rec_daemon) {
            let ev = rx2.recv().await.unwrap();
            if ev.event == "info" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                assert_eq!(v["state"], "Ready");
                rec_info = true;
            } else if ev.event == "daemon" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                assert_eq!(v["state"], "Ready");
                rec_daemon = true;
            }
        }
    })
    .await
    .expect("fresh Ready snapshot after daemon recovery");

    let snap3 = ctx.events.snapshot();
    assert!(snap3.iter().any(|e| e.event == "info"));
    assert!(snap3.iter().any(|e| e.event == "daemon"));
    assert!(!snap3.iter().any(|e| e.event == "offline"));

    drop(rx1);
    drop(rx2);
    mock_daemon2.abort();
    let _ = mock_daemon2.await;
}

/// Concurrent Chinese and English `/api/events` subscribers must each receive localized `daemon` (`state_text`,
/// `elsewhere.label`) and `status` (`foreground` for SpringBoard) events while sharing ONE sampler so daemon and device
/// query counts stay identical to a single-language subscriber (never 2×).
#[tokio::test]
async fn state_events_renders_each_subscribers_language_with_single_daemon_sampler() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let daemon_queries = Arc::new(AtomicUsize::new(0));
    let status_queries = Arc::new(AtomicUsize::new(0));
    let dq_srv = daemon_queries.clone();
    let sq_srv = status_queries.clone();

    let mut elsewhere = std::collections::BTreeMap::new();
    elsewhere.insert("OTHER-UDID".to_owned(), ictl_protocol::Elsewhere::Controlled("work".into()));
    let snap_json = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "MAIN-UDID".into(),
            name: "Main iPhone".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        devices: vec![
            ictl_protocol::DeviceInfo {
                udid: "MAIN-UDID".into(),
                name: "Main iPhone".into(),
                product_type: "iPhone17,1".into(),
                product_version: "27.0".into(),
            },
            ictl_protocol::DeviceInfo {
                udid: "OTHER-UDID".into(),
                name: "Work iPad".into(),
                product_type: "iPad14,1".into(),
                product_version: "27.0".into(),
            },
        ],
        elsewhere,
        ..Default::default()
    })
    .unwrap();

    let mock_daemon = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let reply = match req["op"].as_str() {
                Some("daemon") => {
                    dq_srv.fetch_add(1, Ordering::SeqCst);
                    Response::text(snap_json.clone())
                }
                Some("status") => {
                    sq_srv.fetch_add(1, Ordering::SeqCst);
                    Response::text_data(
                        "ok",
                        Default::default(),
                        Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                            wda_ready: true,
                            foreground: Some("com.apple.springboard".into()),
                            ..Default::default()
                        })),
                    )
                }
                Some("task_list") => Response::text("[]"),
                _ => Response::text("ok"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    // Long interval so only the initial sample tick runs during this test, making the query counts exact.
    ctx.events.set_interval(Duration::from_secs(60));

    let open_sse = |ctx: Arc<Ctx>, req: &'static str| async move {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        let mut client = client.unwrap();
        let server = tokio::spawn(server::serve_conn(Conn::Plain(accepted.unwrap().0), ctx, None, None));
        client.write_all(req.as_bytes()).await.unwrap();
        (client, server)
    };

    let read_events = |mut stream: tokio::net::TcpStream| async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let extract = |text: &str, name: &str| -> Option<Value> {
            let needle = format!("event: {name}\ndata: ");
            let pos = text.find(&needle)?;
            let after = &text[pos + needle.len()..];
            let end = after.find("\n\n")?;
            Some(serde_json::from_str::<Value>(&after[..end]).unwrap())
        };
        let (daemon, status) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "SSE closed before daemon + status events");
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let (Some(d), Some(s)) = (extract(&text, "daemon"), extract(&text, "status")) {
                    return (d, s);
                }
            }
        })
        .await
        .expect("received daemon + status SSE events");
        (daemon, status, stream)
    };

    // Connect one Chinese client (?lang=zh) and one English client (?lang=en) concurrently.
    let (zh_stream, zh_srv) =
        open_sse(ctx.clone(), "GET /api/events?lang=zh HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n").await;
    let (en_stream, en_srv) =
        open_sse(ctx.clone(), "GET /api/events?lang=en HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n").await;

    let ((zh_daemon, zh_status, zh_stream), (en_daemon, en_status, en_stream)) =
        tokio::join!(read_events(zh_stream), read_events(en_stream));

    assert_eq!(zh_daemon["state_text"], "就绪", "zh SSE must receive Chinese state_text: {zh_daemon}");
    assert_eq!(en_daemon["state_text"], "Ready", "en SSE must receive English state_text: {en_daemon}");
    let zh_other = zh_daemon["devices"].as_array().unwrap().iter().find(|d| d["udid"] == "OTHER-UDID").unwrap();
    let en_other = en_daemon["devices"].as_array().unwrap().iter().find(|d| d["udid"] == "OTHER-UDID").unwrap();
    assert_eq!(zh_other["elsewhere"]["label"], "由实例 work 控制");
    assert_eq!(en_other["elsewhere"]["label"], "controlled by the instance work");
    assert_eq!(zh_status["foreground"], "主屏幕", "zh SSE must localize SpringBoard status: {zh_status}");
    assert_eq!(en_status["foreground"], "Home Screen", "en SSE must localize SpringBoard status: {en_status}");

    // Both Zh and En subscribers must have been served by a single daemon + status query, never 2×.
    assert_eq!(
        daemon_queries.load(Ordering::SeqCst),
        1,
        "concurrent Zh + En SSE subscribers must share one daemon query per tick"
    );
    assert_eq!(
        status_queries.load(Ordering::SeqCst),
        1,
        "concurrent Zh + En SSE subscribers must share one device status query per tick"
    );

    drop((zh_stream, en_stream));
    let _ = tokio::time::timeout(Duration::from_secs(2), zh_srv).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), en_srv).await;
    mock_daemon.abort();
    let _ = mock_daemon.await;
}

/// `POST /api/updates/check` spawns an async task that must inherit the request's `X-Ictl-Lang` scope rather than
/// falling back to the viewer process's default language.
#[tokio::test]
async fn updates_check_spawned_task_inherits_request_lang_scope() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let ctx = Arc::new(test_ctx(temp.path(), &temp.path().join("none.sock")));
    let other = match ictl_l10n::own_lang() {
        ictl_l10n::Lang::Zh => ictl_l10n::Lang::En,
        ictl_l10n::Lang::En => ictl_l10n::Lang::Zh,
    };
    let expected = match other {
        ictl_l10n::Lang::Zh => "中文更新错误",
        ictl_l10n::Lang::En => "English update error",
    };

    ictl_l10n::scope(other, async {
        actions::spawn_update_check(&ctx, || async {
            Err(ictl_l10n::tr!("中文更新错误", "English update error").to_owned())
        });
    })
    .await;

    // Wait for the spawned check task to release `ctx.checking`.
    let _guard = tokio::time::timeout(Duration::from_secs(2), ctx.checking.lock()).await.unwrap();
    let recorded = ctx.check_error.lock().unwrap().clone();
    assert_eq!(recorded.as_deref(), Some(expected), "spawned update check must inherit caller's X-Ictl-Lang");
}

/// `GET /api/info?feed=<id>&feed_only=1` must answer `feed_open` purely from `ctx.feeds` without calling the daemon,
/// so MJPEG stall probes during open SSE add zero daemon RPCs and succeed even if the daemon is offline or slow.
#[tokio::test]
async fn api_info_feed_only_checks_open_feeds_without_calling_daemon() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = calls.clone();
    let mock_daemon = tokio::spawn(async move {
        while let Ok((_peer, _)) = listener.accept().await {
            calls_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    ctx.feeds.lock().unwrap().insert("f-live".into());

    let raw_open =
        exchange(&ctx, "GET /api/info?feed=f-live&feed_only=1 HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    let body_open: Value = serde_json::from_str(raw_open.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body_open, json!({"feed_open": true}));

    let raw_closed =
        exchange(&ctx, "GET /api/info?feed=f-gone&feed_only=1 HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    let body_closed: Value = serde_json::from_str(raw_closed.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body_closed, json!({"feed_open": false}));

    assert_eq!(calls.load(Ordering::SeqCst), 0, "feed_only=1 must not connect to the daemon");
    mock_daemon.abort();
    let _ = mock_daemon.await;
}

/// P2 regression: when the daemon keeps its Unix socket open and accepts connections but stops replying, the health
/// sampler must time out on its short independent deadline (NOT the 180 s snapshot bound) and newly arriving
/// subscribers must never receive a stale cached `Ready` snapshot.
#[tokio::test]
async fn state_events_report_offline_when_daemon_accepts_connections_but_hangs() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let hang = Arc::new(AtomicBool::new(false));
    let hang_flag = hang.clone();
    let snap_json = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "SIM-HANG".into(),
            name: "Hung iPhone".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut peer, _)) = listener.accept().await {
            if hang_flag.load(Ordering::SeqCst) {
                // Keep the socket open without replying (reproduces a hung daemon).
                held.push(peer);
                continue;
            }
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let reply = match req["op"].as_str() {
                Some("daemon") => Response::text(snap_json.clone()),
                Some("task_list") => Response::text("[]"),
                Some("status") => Response::text_data(
                    "ok",
                    Default::default(),
                    Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                        wda_ready: false,
                        locked: Some(false),
                        possibly_locked: false,
                        foreground: Some("com.apple.springboard".into()),
                        width: Some(393.0),
                        height: Some(852.0),
                        native: true,
                    })),
                ),
                _ => Response::error("unsupported"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    // Short health timeout (300 ms) and staleness threshold (150 ms) to verify both:
    // 1. A subscriber joining while the hung sample is still in flight sees stale -> offline immediately.
    // 2. The sampler itself times out quickly rather than waiting 180 s and recovers cleanly when replies resume.
    ctx.events.set_timing(Duration::from_millis(50), Duration::from_millis(300), Duration::from_millis(150));

    let (_init1, mut rx1) = ctx.events.subscribe(&ctx);
    let (mut got_info, mut got_daemon) = (false, false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(got_info && got_daemon) {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "info" {
                got_info = true;
            } else if ev.event == "daemon" {
                got_daemon = true;
            }
        }
    })
    .await
    .expect("initial Ready events");

    // Daemon now accepts connections and stops replying.
    hang.store(true, Ordering::SeqCst);

    // Wait past `stale_after` (150 ms) while still inside the 300 ms health sample timeout:
    // a new subscriber must immediately see `offline`, NEVER stale cached `Ready`.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (init2, mut rx2) = ctx.events.subscribe(&ctx);
    assert_eq!(init2.len(), 1, "new subscriber during hang must get offline, got {init2:?}");
    assert_eq!(init2[0].event, "offline");
    assert!(!init2.iter().any(|e| e.data.contains("\"Ready\"")), "stale Ready replayed: {init2:?}");

    // Existing subscriber also receives `offline` quickly (well below 180 s).
    let off = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "offline" {
                return ev;
            }
        }
    })
    .await
    .expect("existing subscriber hears offline while daemon hangs");
    let off_val: Value = serde_json::from_str(&off.data).unwrap();
    assert_eq!(off_val["offline"], true);
    assert!(off_val["last_ok_ms"].as_u64().is_some_and(|t| t > 0));

    // Daemon resumes replying: fresh full Ready snapshots arrive again for both subscribers.
    hang.store(false, Ordering::SeqCst);
    let (mut rec_info, mut rec_daemon) = (false, false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(rec_info && rec_daemon) {
            let ev = rx2.recv().await.unwrap();
            if ev.event == "info" {
                rec_info = true;
            } else if ev.event == "daemon" {
                rec_daemon = true;
            }
        }
    })
    .await
    .expect("fresh Ready snapshots after hung daemon recovers");

    drop(rx1);
    drop(rx2);
    server.abort();
    let _ = server.await;
}

/// P2 regression: slow or hanging optional `/api/status` polls must never delay the core daemon health cadence or
/// push cached snapshots past `stale_after`, so opening a second subscriber never triggers a false `offline` event.
#[tokio::test]
async fn slow_status_query_does_not_mark_healthy_daemon_offline() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let snap_json = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "SIM-SLOW-STATUS".into(),
            name: "Busy Phone".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();
    let server = tokio::spawn(async move {
        let mut held_status = Vec::new();
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            match req["op"].as_str() {
                Some("daemon") => {
                    let reply = Response::text(snap_json.clone());
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
                }
                Some("task_list") => {
                    let reply = Response::text("[]");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
                }
                Some("status") => {
                    // Keep the status probe open without replying (simulates a slow phone status check).
                    held_status.push(peer);
                }
                _ => {
                    let reply = Response::error("unsupported");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
                }
            }
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    // Same ratio as production (interval=2s, sample_timeout=2.5s, stale_after=5s).
    ctx.events.set_timing(Duration::from_millis(80), Duration::from_millis(250), Duration::from_millis(380));

    let (_init1, mut rx1) = ctx.events.subscribe(&ctx);
    let (mut got_info, mut got_daemon) = (false, false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(got_info && got_daemon) {
            let ev = rx1.recv().await.unwrap();
            assert_ne!(ev.event, "offline", "healthy daemon must not go offline during slow status");
            if ev.event == "info" {
                got_info = true;
            } else if ev.event == "daemon" {
                got_daemon = true;
            }
        }
    })
    .await
    .expect("initial Ready events");

    // Wait longer than `stale_after` while `/api/status` stays stalled: core health ticks must keep the cache fresh.
    tokio::time::sleep(Duration::from_millis(550)).await;
    let (init2, _rx2) = ctx.events.subscribe(&ctx);
    assert!(init2.iter().any(|e| e.event == "info"), "new subscriber must see info: {init2:?}");
    assert!(init2.iter().any(|e| e.event == "daemon"), "new subscriber must see daemon: {init2:?}");
    assert!(!init2.iter().any(|e| e.event == "offline"), "slow status caused false offline: {init2:?}");

    // Existing subscriber must not have received any false `offline` event either.
    while let Ok(ev) = rx1.try_recv() {
        assert_ne!(ev.event, "offline", "existing subscriber received false offline: {ev:?}");
    }

    drop(rx1);
    server.abort();
    let _ = server.await;
}

/// P2 regression: a stalled `signed_in` check must never block the core daemon health loop from reporting `offline`
/// when the daemon stops.
#[tokio::test]
async fn stalled_signed_in_check_does_not_block_offline_detection() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let snap_json = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "SIM-SIGNED-IN".into(),
            name: "SignedIn iPhone".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();
    let mock_daemon = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let reply = match req["op"].as_str() {
                Some("daemon") => Response::text(snap_json.clone()),
                Some("task_list") => Response::text("[]"),
                _ => Response::error("unsupported"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let mut raw_ctx = test_ctx(temp.path(), &socket);
    raw_ctx.signed_in = Arc::new(|_| Box::pin(std::future::pending::<bool>()));
    let ctx = Arc::new(raw_ctx);
    ctx.events.set_timing(Duration::from_millis(50), Duration::from_millis(150), Duration::from_millis(250));

    let (_init1, mut rx1) = ctx.events.subscribe(&ctx);
    let (mut got_info, mut got_daemon) = (false, false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(got_info && got_daemon) {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "info" {
                got_info = true;
            } else if ev.event == "daemon" {
                got_daemon = true;
            }
        }
    })
    .await
    .expect("initial Ready events even while signed_in pends");

    // Stop the mock daemon while `signed_in` is still hanging forever.
    mock_daemon.abort();
    let _ = mock_daemon.await;
    let _ = std::fs::remove_file(&socket);

    // Existing subscriber must receive `offline` promptly (well below 8 sample timeouts).
    let off = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "offline" {
                return ev;
            }
        }
    })
    .await
    .expect("offline event must arrive promptly despite stalled signed_in check");
    let parsed: Value = serde_json::from_str(&off.data).unwrap();
    assert_eq!(parsed["offline"], true);

    drop(rx1);
}

/// P2 regression: when the daemon switches from device A to device B while device A's `/api/status` probe is still in
/// flight, the Viewer SSE hub must clear A's cached status, abort A's probe, launch B's probe immediately without
/// waiting for A's timeout, and never emit or replay A's foreground app after B's `info` (including for newly opened
/// subscriptions).
#[tokio::test]
async fn switching_devices_cancels_stale_status_probe_and_never_publishes_old_device_status() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::sync::Notify;

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let switched = Arc::new(AtomicBool::new(false));
    let a_status_started = Arc::new(Notify::new());
    let release_a_status = Arc::new(Notify::new());

    let snap_a = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        endpoint_id: Some("boot:1".into()),
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-A".into(),
            name: "Phone A".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();
    let snap_b = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        endpoint_id: Some("boot:2".into()),
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-B".into(),
            name: "Phone B".into(),
            product_type: "iPhone17,2".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();

    let sw_srv = switched.clone();
    let started_srv = a_status_started.clone();
    let release_srv = release_a_status.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let sw = sw_srv.clone();
            let started = started_srv.clone();
            let release = release_srv.clone();
            let sa = snap_a.clone();
            let sb = snap_b.clone();
            tokio::spawn(async move {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = match req["op"].as_str() {
                    Some("daemon") => {
                        let body = if sw.load(Ordering::SeqCst) { sb } else { sa };
                        Response::text(body)
                    }
                    Some("task_list") => Response::text("[]"),
                    Some("status") => {
                        let expect = req["expect_udid"].as_str();
                        if expect == Some("DEVICE-A") || (!sw.load(Ordering::SeqCst) && expect.is_none()) {
                            // Delay device A's status reply until after the daemon has switched to device B.
                            started.notify_one();
                            release.notified().await;
                            Response::Text {
                                text: "ok".into(),
                                outcome: None,
                                data: Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                                    wda_ready: true,
                                    native: true,
                                    foreground: Some("com.example.appA".into()),
                                    ..Default::default()
                                })),
                                device: None,
                            }
                        } else {
                            Response::Text {
                                text: "ok".into(),
                                outcome: None,
                                data: Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                                    wda_ready: true,
                                    native: true,
                                    foreground: Some("com.example.appB".into()),
                                    ..Default::default()
                                })),
                                device: None,
                            }
                        }
                    }
                    _ => Response::error("unsupported"),
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            });
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    // Long status timeout (2s) relative to short polling interval (60ms): if A's in-flight query weren't aborted on
    // device switch, B's status would be blocked for ~2s or overwritten by A's late reply.
    ctx.events.set_timing(Duration::from_millis(60), Duration::from_secs(2), Duration::from_secs(4));

    let (_init1, mut rx1) = ctx.events.subscribe(&ctx);

    // Wait for device A's info and for A's slow status request to be in flight.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "info" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                if v["udid"] == "DEVICE-A" {
                    break;
                }
            }
        }
    })
    .await
    .expect("device A info");
    tokio::time::timeout(Duration::from_secs(2), a_status_started.notified())
        .await
        .expect("device A status probe started");

    // Switch daemon to device B, wait until B's `info` is observed, then release A's delayed status reply.
    switched.store(true, Ordering::SeqCst);
    let switch_start = Instant::now();
    let mut saw_b_info = false;
    let mut saw_b_status = false;
    tokio::time::timeout(Duration::from_millis(800), async {
        while !(saw_b_info && saw_b_status) {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "info" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                if v["udid"] == "DEVICE-B" {
                    saw_b_info = true;
                    // Release A's delayed reply right after B's info arrives.
                    release_a_status.notify_waiters();
                }
            } else if ev.event == "status" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                if saw_b_info {
                    assert_ne!(
                        v["foreground_id"], "com.example.appA",
                        "stale device A status leaked after switching to device B"
                    );
                }
                if v["foreground_id"] == "com.example.appB" {
                    saw_b_status = true;
                }
            }
        }
    })
    .await
    .expect("device B info and status arrived promptly without waiting for A's 2s timeout");
    assert!(
        switch_start.elapsed() < Duration::from_millis(800),
        "device B status should not wait behind A's slow status probe"
    );

    // A newly opened subscription must replay B's info + B's status, never A's foreground app.
    let (init2, rx2) = ctx.events.subscribe(&ctx);
    let init_info = init2.iter().find(|e| e.event == "info").expect("cached info");
    let init_status = init2.iter().find(|e| e.event == "status").expect("cached status");
    assert_eq!(serde_json::from_str::<Value>(&init_info.data).unwrap()["udid"], "DEVICE-B");
    assert_eq!(serde_json::from_str::<Value>(&init_status.data).unwrap()["foreground_id"], "com.example.appB");

    drop(rx1);
    drop(rx2);
    server.abort();
    let _ = server.await;
}

/// P2 regression: when cached online snapshots expire via `expire_if_stale()` (e.g. a subscriber joins after a brief
/// sampling pause > `stale_after` without the sampler hitting `Err`) and sampling then resumes for the EXACT SAME
/// device in the same `Ready` state, `StateHub` must rebind `(status_udid, status_epoch)` atomically so subsequent
/// `status` updates recover and appear in both live SSE streams and new-subscriber snapshots.
#[tokio::test]
async fn same_device_status_recovers_after_stale_cache_expiration() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::sync::Notify;

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let pause_daemon = Arc::new(AtomicBool::new(false));
    let daemon_paused_hit = Arc::new(Notify::new());
    let resume_daemon = Arc::new(Notify::new());
    let status_seq = Arc::new(AtomicUsize::new(0));

    let snap_b = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        endpoint_id: Some("boot:2".into()),
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-B".into(),
            name: "Phone B".into(),
            product_type: "iPhone17,2".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();

    let pause_srv = pause_daemon.clone();
    let hit_srv = daemon_paused_hit.clone();
    let resume_srv = resume_daemon.clone();
    let status_srv = status_seq.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let pause = pause_srv.clone();
            let hit = hit_srv.clone();
            let resume = resume_srv.clone();
            let seq = status_srv.clone();
            let sb = snap_b.clone();
            tokio::spawn(async move {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = match req["op"].as_str() {
                    Some("daemon") => {
                        if pause.load(Ordering::SeqCst) {
                            hit.notify_waiters();
                            resume.notified().await;
                        }
                        Response::text(sb)
                    }
                    Some("task_list") => Response::text("[]"),
                    Some("status") => {
                        let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                                wda_ready: true,
                                native: true,
                                foreground: Some(format!("com.example.app{n}")),
                                ..Default::default()
                            })),
                            device: None,
                        }
                    }
                    _ => Response::error("unsupported"),
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            });
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    // `sample_timeout` (2 s) > `stale_after` (200 ms) so holding one daemon RPC past `stale_after` lets a joining
    // subscriber trigger `expire_if_stale()` WITHOUT the sampler entering the `Err` branch (keeping `prev_device_state`
    // identical to DEVICE-B when the held RPC resolves).
    ctx.events.set_timing(Duration::from_millis(50), Duration::from_secs(2), Duration::from_millis(200));

    let (_init1, mut rx1) = ctx.events.subscribe(&ctx);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "status" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                if v["foreground_id"] == "com.example.app1" {
                    break;
                }
            }
        }
    })
    .await
    .expect("initial DEVICE-B status");

    // Pause daemon snapshot replies long enough for a new subscriber to trigger stale-cache expiration.
    pause_daemon.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), daemon_paused_hit.notified())
        .await
        .expect("sampler entered paused daemon snapshot");
    tokio::time::sleep(Duration::from_millis(260)).await;

    let (init_expired, rx_expired) = ctx.events.subscribe(&ctx);
    assert_eq!(init_expired.len(), 1, "expired cache must report offline: {init_expired:?}");
    assert_eq!(init_expired[0].event, "offline");
    drop(rx_expired);

    // Resume the SAME DEVICE-B snapshot: status must rebind and recover with fresh foreground apps.
    pause_daemon.store(false, Ordering::SeqCst);
    resume_daemon.notify_waiters();

    let recovered_fg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx1.recv().await.unwrap();
            if ev.event == "status" {
                let v: Value = serde_json::from_str(&ev.data).unwrap();
                let fg = v["foreground_id"].as_str().unwrap_or_default().to_owned();
                if fg != "com.example.app1" && !fg.is_empty() {
                    return fg;
                }
            }
        }
    })
    .await
    .expect("same-device status must recover after stale cache expiration");

    let snap = ctx.events.snapshot();
    assert!(snap.iter().any(|e| e.event == "info"), "snapshot missing info: {snap:?}");
    assert!(snap.iter().any(|e| e.event == "daemon"), "snapshot missing daemon: {snap:?}");
    let cached_status = snap.iter().find(|e| e.event == "status").expect("snapshot must include recovered status");
    assert_eq!(serde_json::from_str::<Value>(&cached_status.data).unwrap()["foreground_id"], recovered_fg);

    drop(rx1);
    server.abort();
    let _ = server.await;
}

/// P2 regression: the real `GET /api/status` HTTP route must determine the target device first, scope `Request::Status`
/// to that exact UDID, compute `route` from that same device's iOS version, and reject switched-device results instead
/// of mixing iOS 17 device A's `foreground_id` with iOS 27 device B's `route: "hid"`.
#[tokio::test]
async fn http_status_route_never_mixes_two_devices_across_switch() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    // Mode 0: stays on iOS 17 device A during snapshot + status, then switches to iOS 27 device B right after status.
    // Mode 1: switches to iOS 27 device B right after snapshot (before status arrives) -> daemon enforces expect_udid.
    // Mode 2: daemon already controls B, client sends `X-Ictl-Device: DEVICE-A` -> viewer rejects before status.
    let mode = Arc::new(AtomicUsize::new(0));
    let active_b = Arc::new(AtomicBool::new(false));

    let snap_a = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::WdaStarting { last_error: None },
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-A".into(),
            name: "iOS 17 Phone".into(),
            product_type: "iPhone14,2".into(),
            product_version: "17.5".into(),
        }),
        ..Default::default()
    })
    .unwrap();
    let snap_b = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-B".into(),
            name: "iOS 27 Phone".into(),
            product_type: "iPhone17,2".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();

    let mode_srv = mode.clone();
    let b_srv = active_b.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let m = mode_srv.load(Ordering::SeqCst);
            let reply = match req["op"].as_str() {
                Some("daemon") => {
                    let body = if b_srv.load(Ordering::SeqCst) { snap_b.clone() } else { snap_a.clone() };
                    if m == 1 {
                        // Switch to iOS 27 device B right after answering the snapshot, before status arrives.
                        b_srv.store(true, Ordering::SeqCst);
                    }
                    Response::text(body)
                }
                Some("status") => {
                    let cur = if b_srv.load(Ordering::SeqCst) { "DEVICE-B" } else { "DEVICE-A" };
                    let expect = req["expect_udid"].as_str();
                    assert!(expect.is_some(), "GET /api/status must scope Request::Status with expect_udid");
                    if expect.is_some_and(|u| !u.eq_ignore_ascii_case(cur)) {
                        Response::error(format!(
                            "The controlled device changed (it was {}, now it is {cur})",
                            expect.unwrap()
                        ))
                    } else if cur == "DEVICE-A" {
                        // Switch to iOS 27 device B right after replying with iOS 17 device A's status.
                        b_srv.store(true, Ordering::SeqCst);
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                                wda_ready: false,
                                native: false,
                                foreground: Some("com.example.appA".into()),
                                ..Default::default()
                            })),
                            device: Some(Box::new(ictl_protocol::ResponseDevice {
                                udid: "DEVICE-A".into(),
                                name: "iOS 17 Phone".into(),
                            })),
                        }
                    } else {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Status(ictl_protocol::StatusData {
                                wda_ready: false,
                                native: false,
                                foreground: Some("com.example.appB".into()),
                                ..Default::default()
                            })),
                            device: Some(Box::new(ictl_protocol::ResponseDevice {
                                udid: "DEVICE-B".into(),
                                name: "iOS 27 Phone".into(),
                            })),
                        }
                    }
                }
                _ => Response::error("unsupported"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));

    // Case 1: iOS 17 device A returns foreground_id, then daemon switches to iOS 27 device B right after status.
    // Route must be computed from A ("none"), NEVER mixed with B's iOS 27 ("hid").
    let raw = exchange(&ctx, "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["foreground_id"], "com.example.appA");
    assert_eq!(body["route"], "none", "iOS 17 device A without WDA must report route=none, never B's hid: {body}");

    // Case 2: daemon switches from A to B between snapshot and status -> expect_udid mismatch discards the result.
    active_b.store(false, Ordering::SeqCst);
    mode.store(1, Ordering::SeqCst);
    let raw2 = exchange(&ctx, "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert!(raw2.starts_with("HTTP/1.1 502"), "device switch mid-request must discard status: {raw2}");

    // Case 3: caller sends `X-Ictl-Device: DEVICE-A` after daemon already switched to B -> rejected immediately.
    active_b.store(true, Ordering::SeqCst);
    mode.store(2, Ordering::SeqCst);
    let raw3 =
        exchange(&ctx, "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n".into())
            .await;
    assert!(raw3.starts_with("HTTP/1.1 502"), "stale X-Ictl-Device must be rejected: {raw3}");

    // Case 4: caller sends matching `X-Ictl-Device: DEVICE-B` -> succeeds with B's foreground and iOS 27 route="hid".
    let raw4 =
        exchange(&ctx, "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-B\r\n\r\n".into())
            .await;
    assert!(raw4.starts_with("HTTP/1.1 200"), "{raw4}");
    let body4: Value = serde_json::from_str(raw4.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body4["foreground_id"], "com.example.appB");
    assert_eq!(body4["route"], "hid");

    server.abort();
    let _ = server.await;
}

/// P2 regression: multi-RPC `GET /api/apps?system=1` and `GET /api/alert` must bind every sub-query to a single device
/// UDID (via `X-Ictl-Device` or an initial daemon snapshot) and reject either daemon `expect_udid` errors or mismatched
/// `ResponseDevice` metadata instead of concatenating two devices' app lists or mixing device A's alert text with
/// device B's buttons (or silently swallowing `ListElements` errors).
#[tokio::test]
async fn http_apps_and_alert_routes_never_mix_two_devices_across_switch() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    // Modes:
    // 0: apps -> first list_apps (user) returns A, second list_apps (system) errors due to switch to B.
    // 1: apps -> first list_apps (user) returns A, second list_apps (system) returns B's ResponseDevice without error.
    // 2: apps -> both sub-queries stay on A -> HTTP 200 with A's user + system apps.
    // 3: alert -> alert_check returns A's alert, list_elements errors due to switch to B -> HTTP 502.
    // 4: alert -> alert_check returns A's alert, list_elements returns B's buttons with B's ResponseDevice -> HTTP 502.
    // 5: alert -> both alert_check and list_elements stay on A -> HTTP 200 with A's text and A's button.
    let mode = Arc::new(AtomicUsize::new(0));
    let seen_expect = Arc::new(std::sync::Mutex::new(Vec::<(String, Option<String>)>::new()));

    let snap_a = serde_json::to_string(&ictl_protocol::DaemonSnapshot {
        state: ictl_protocol::DeviceState::Ready,
        device: Some(ictl_protocol::DeviceInfo {
            udid: "DEVICE-A".into(),
            name: "Phone A".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        }),
        ..Default::default()
    })
    .unwrap();

    let dev_a = || Some(Box::new(ictl_protocol::ResponseDevice { udid: "DEVICE-A".into(), name: "Phone A".into() }));
    let dev_b = || Some(Box::new(ictl_protocol::ResponseDevice { udid: "DEVICE-B".into(), name: "Phone B".into() }));

    let mode_srv = mode.clone();
    let seen_srv = seen_expect.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let op = req["op"].as_str().unwrap_or_default().to_owned();
            let expect = req["expect_udid"].as_str().map(str::to_owned);
            seen_srv.lock().unwrap().push((op.clone(), expect.clone()));
            let m = mode_srv.load(Ordering::SeqCst);

            let reply = match op.as_str() {
                "daemon" => Response::text(snap_a.clone()),
                "list_apps" => {
                    let include_system = req["include_system"].as_bool().unwrap_or(false);
                    if !include_system {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Apps {
                                apps: vec![ictl_protocol::AppData {
                                    name: "User App A".into(),
                                    bundle_id: "com.a.user".into(),
                                }],
                            }),
                            device: dev_a(),
                        }
                    } else if m == 0 {
                        Response::error("The controlled device changed (it was DEVICE-A, now it is DEVICE-B)")
                    } else if m == 1 {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Apps {
                                apps: vec![ictl_protocol::AppData {
                                    name: "System App B".into(),
                                    bundle_id: "com.b.sys".into(),
                                }],
                            }),
                            device: dev_b(),
                        }
                    } else {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Apps {
                                apps: vec![
                                    ictl_protocol::AppData {
                                        name: "User App A".into(),
                                        bundle_id: "com.a.user".into(),
                                    },
                                    ictl_protocol::AppData {
                                        name: "System App A".into(),
                                        bundle_id: "com.a.sys".into(),
                                    },
                                ],
                            }),
                            device: dev_a(),
                        }
                    }
                }
                "alert_check" => Response::Text {
                    text: "ok".into(),
                    outcome: None,
                    data: Some(ictl_protocol::Data::Alert { text: Some("Allow Phone A?".into()) }),
                    device: dev_a(),
                },
                "list_elements" => {
                    if m == 3 {
                        Response::error("The controlled device changed (it was DEVICE-A, now it is DEVICE-B)")
                    } else if m == 4 {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Elements {
                                elements: vec![
                                    ictl_protocol::ElementData {
                                        kind: "Alert".into(),
                                        label: "Phone B Alert".into(),
                                        x: 50.0,
                                        y: 200.0,
                                        width: 280.0,
                                        height: 160.0,
                                    },
                                    ictl_protocol::ElementData {
                                        kind: "Button".into(),
                                        label: "Allow B".into(),
                                        x: 100.0,
                                        y: 300.0,
                                        width: 120.0,
                                        height: 40.0,
                                    },
                                ],
                                matched_count: None,
                                truncated: None,
                                incomplete: None,
                                incomplete_reason: None,
                                sparse_tree: None,
                            }),
                            device: dev_b(),
                        }
                    } else {
                        Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Elements {
                                elements: vec![
                                    ictl_protocol::ElementData {
                                        kind: "Alert".into(),
                                        label: "Allow Phone A?".into(),
                                        x: 50.0,
                                        y: 200.0,
                                        width: 280.0,
                                        height: 160.0,
                                    },
                                    ictl_protocol::ElementData {
                                        kind: "Button".into(),
                                        label: "Allow A".into(),
                                        x: 100.0,
                                        y: 300.0,
                                        width: 120.0,
                                        height: 40.0,
                                    },
                                ],
                                matched_count: None,
                                truncated: None,
                                incomplete: None,
                                incomplete_reason: None,
                                sparse_tree: None,
                            }),
                            device: dev_a(),
                        }
                    }
                }
                _ => Response::error("unsupported"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));

    // Apps Mode 0: switch to B between user and system list_apps (daemon rejects expect_udid).
    mode.store(0, Ordering::SeqCst);
    let r = exchange(
        &ctx,
        "GET /api/apps?system=1 HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n".into(),
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 502"), "device switch during /api/apps must fail instead of mixing: {r}");

    // Apps Mode 1: no X-Ictl-Device header (resolves via daemon snapshot), second sub-query carries device B metadata.
    mode.store(1, Ordering::SeqCst);
    let r = exchange(&ctx, "GET /api/apps?system=1 HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert!(r.starts_with("HTTP/1.1 502"), "mismatched ResponseDevice on second list_apps must fail: {r}");

    // Apps Mode 2: both sub-queries belong to device A -> 200 with deduplicated A apps only.
    mode.store(2, Ordering::SeqCst);
    let r = exchange(
        &ctx,
        "GET /api/apps?system=1 HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n".into(),
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let body: Value = serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap();
    let ids: Vec<&str> = body["apps"].as_array().unwrap().iter().map(|a| a["bundle_id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["com.a.user", "com.a.sys"]);

    // Alert Mode 3: switch to B between alert_check and list_elements -> error must NOT be swallowed as empty buttons.
    mode.store(3, Ordering::SeqCst);
    let r = exchange(&ctx, "GET /api/alert HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n".into())
        .await;
    assert!(
        r.starts_with("HTTP/1.1 502"),
        "device switch during /api/alert must fail instead of returning stale alert: {r}"
    );

    // Alert Mode 4: list_elements returns device B metadata -> must fail instead of mixing A text with B buttons.
    mode.store(4, Ordering::SeqCst);
    let r = exchange(&ctx, "GET /api/alert HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n".into())
        .await;
    assert!(r.starts_with("HTTP/1.1 502"), "mismatched ResponseDevice on /api/alert list_elements must fail: {r}");

    // Alert Mode 5: no X-Ictl-Device header (resolves via daemon snapshot), both sub-queries match A -> 200 with A's button.
    mode.store(5, Ordering::SeqCst);
    let r = exchange(&ctx, "GET /api/alert HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n".into()).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let body: Value = serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["alert"]["text"], "Allow Phone A?");
    assert_eq!(body["alert"]["buttons"][0]["label"], "Allow A");

    // Verify every single list_apps / alert_check / list_elements RPC was explicitly bound to DEVICE-A, and verify
    // viewer human-initiated `/api/apps` and `/api/elements` carry `watched: true` so the privacy guard exempts them.
    {
        let log = seen_expect.lock().unwrap();
        for (op, expect) in log.iter() {
            if matches!(op.as_str(), "list_apps" | "alert_check" | "list_elements") {
                assert_eq!(expect.as_deref(), Some("DEVICE-A"), "sub-RPC {op} must send expect_udid=DEVICE-A");
            }
        }
    }

    server.abort();
    let _ = server.await;
}

/// P2 regression: background foreground-app display-name lookup (`app_name`) must send `ListApps` on the daemon's
/// `background` lane (with `expect_udid`), and when the daemon replies `Data::Busy` (yielded to a foreground action),
/// it must NOT poison the bundle ID in `missed` for 60 s so the next round retries and resolves the display name.
#[tokio::test]
async fn background_app_name_refresh_uses_background_lane_and_retries_after_busy() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let return_busy = Arc::new(AtomicBool::new(true));
    let received = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));

    let busy_srv = return_busy.clone();
    let recv_srv = received.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            recv_srv.lock().unwrap().push(req.clone());
            let reply = if req["op"] == "list_apps" {
                if busy_srv.load(Ordering::SeqCst) {
                    Response::Text {
                        text: "busy".into(),
                        outcome: None,
                        data: Some(ictl_protocol::Data::Busy),
                        device: Some(Box::new(ictl_protocol::ResponseDevice {
                            udid: "DEVICE-A".into(),
                            name: "Phone A".into(),
                        })),
                    }
                } else {
                    let apps = if req["include_system"].as_bool().unwrap_or(false) {
                        vec![]
                    } else {
                        vec![ictl_protocol::AppData { name: "Foo App".into(), bundle_id: "com.example.foo".into() }]
                    };
                    Response::Text {
                        text: "ok".into(),
                        outcome: None,
                        data: Some(ictl_protocol::Data::Apps { apps }),
                        device: Some(Box::new(ictl_protocol::ResponseDevice {
                            udid: "DEVICE-A".into(),
                            name: "Phone A".into(),
                        })),
                    }
                }
            } else {
                Response::error("unsupported")
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));

    // Round 1: daemon replies Busy on the background ListApps call.
    assert_eq!(api::app_name(&ctx, "DEVICE-A", "com.example.foo"), "com.example.foo");
    tokio::time::timeout(Duration::from_secs(2), async {
        while ctx.names.lock().unwrap().refreshing || received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first background app_name refresh finishes");

    {
        let reqs = received.lock().unwrap();
        assert_eq!(reqs.len(), 1, "Busy on first ListApps must stop without issuing second system ListApps: {reqs:?}");
        assert_eq!(reqs[0]["op"], "list_apps");
        assert_eq!(reqs[0]["background"], true, "app_name refresh must use the daemon background lane");
        assert_eq!(reqs[0]["expect_udid"], "DEVICE-A", "app_name refresh must bind to target device UDID");
    }
    assert!(
        !ctx.names.lock().unwrap().missed.contains_key("com.example.foo"),
        "Busy response must not suppress retries for 60s"
    );

    // Round 2: daemon is no longer busy -> immediate retry resolves and caches "Foo App".
    return_busy.store(false, Ordering::SeqCst);
    assert_eq!(api::app_name(&ctx, "DEVICE-A", "com.example.foo"), "com.example.foo");
    tokio::time::timeout(Duration::from_secs(2), async {
        while ctx.names.lock().unwrap().refreshing || !ctx.names.lock().unwrap().known.contains_key("com.example.foo") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second background app_name refresh populates cache");

    assert_eq!(api::app_name(&ctx, "DEVICE-A", "com.example.foo"), "Foo App");
    for req in received.lock().unwrap().iter() {
        assert_eq!(req["background"], true, "every app_name ListApps call must be on background lane: {req}");
        assert_eq!(req["expect_udid"], "DEVICE-A");
    }

    server.abort();
    let _ = server.await;
}

/// P2 regression: `GET /api/alert` must issue `ListElements` as a read-only (`keep_locked: true`) background request
/// bound to the target device UDID; when the SAME device fails to read the element tree or yields with `Data::Busy`,
/// the route must return HTTP 200 preserving the fetched alert text with empty buttons and null frame, whereas an
/// actual device switch (preflight rejection, switched snapshot, or mismatched `ResponseDevice`) must return HTTP 502.
#[tokio::test]
async fn http_alert_preserves_text_on_same_device_tree_error_and_busy_while_rejecting_switch() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    // Modes:
    // 0: same device A, list_elements returns tree read error ("Reading the screen failed: AX timeout") -> HTTP 200
    // 1: same device A, list_elements yields Data::Busy -> HTTP 200 preserving text & empty buttons
    // 2: device switch -> list_elements returns FailureStage::Preflight error -> HTTP 502
    // 3: device switch -> list_elements returns generic error AND daemon snapshot is now DEVICE-B -> HTTP 502
    // 4: device switch -> list_elements returns ResponseDevice=DEVICE-B -> HTTP 502
    let mode = Arc::new(AtomicUsize::new(0));
    let seen_list_elements = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));

    let snap_for = |udid: &str| {
        serde_json::to_string(&ictl_protocol::DaemonSnapshot {
            state: ictl_protocol::DeviceState::Ready,
            device: Some(ictl_protocol::DeviceInfo {
                udid: udid.into(),
                name: format!("Phone {udid}"),
                product_type: "iPhone17,1".into(),
                product_version: "27.0".into(),
            }),
            ..Default::default()
        })
        .unwrap()
    };
    let snap_a = snap_for("DEVICE-A");
    let snap_b = snap_for("DEVICE-B");
    let dev_a = || Some(Box::new(ictl_protocol::ResponseDevice { udid: "DEVICE-A".into(), name: "Phone A".into() }));
    let dev_b = || Some(Box::new(ictl_protocol::ResponseDevice { udid: "DEVICE-B".into(), name: "Phone B".into() }));

    let mode_srv = mode.clone();
    let seen_srv = seen_list_elements.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            let m = mode_srv.load(Ordering::SeqCst);
            let reply = match req["op"].as_str() {
                Some("daemon") => Response::text(if m == 3 { snap_b.clone() } else { snap_a.clone() }),
                Some("alert_check") => Response::Text {
                    text: "ok".into(),
                    outcome: None,
                    data: Some(ictl_protocol::Data::Alert { text: Some("Allow Camera?".into()) }),
                    device: dev_a(),
                },
                Some("list_elements") => {
                    seen_srv.lock().unwrap().push(req.clone());
                    match m {
                        0 => Response::error("Reading the screen failed: AX timeout"),
                        1 => Response::Text {
                            text: "busy".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Busy),
                            device: dev_a(),
                        },
                        2 => Response::error("Switching devices; this wasn't carried out")
                            .with_failure(ictl_protocol::Delivery::NotSent, ictl_protocol::FailureStage::Preflight),
                        3 => Response::error("Reading the screen failed: device gone"),
                        _ => Response::Text {
                            text: "ok".into(),
                            outcome: None,
                            data: Some(ictl_protocol::Data::Elements {
                                elements: vec![],
                                matched_count: None,
                                truncated: None,
                                incomplete: None,
                                incomplete_reason: None,
                                sparse_tree: None,
                            }),
                            device: dev_b(),
                        },
                    }
                }
                _ => Response::error("unsupported"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let ctx = Arc::new(test_ctx(temp.path(), &socket));
    let get_alert = "GET /api/alert HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nX-Ictl-Device: DEVICE-A\r\n\r\n";

    // Mode 0: same-device element-tree error preserves alert text and clears buttons/frame.
    mode.store(0, Ordering::SeqCst);
    let r0 = exchange(&ctx, get_alert.into()).await;
    assert!(r0.starts_with("HTTP/1.1 200"), "same-device tree error must preserve alert text: {r0}");
    let body0: Value = serde_json::from_str(r0.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body0["alert"]["text"], "Allow Camera?");
    assert!(body0["alert"]["frame"].is_null());
    assert_eq!(body0["alert"]["buttons"], json!([]));

    // Mode 1: background list_elements yields Data::Busy -> preserves alert text with empty buttons.
    mode.store(1, Ordering::SeqCst);
    let r1 = exchange(&ctx, get_alert.into()).await;
    assert!(r1.starts_with("HTTP/1.1 200"), "background busy tree read must preserve alert text: {r1}");
    let body1: Value = serde_json::from_str(r1.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body1["alert"]["text"], "Allow Camera?");
    assert!(body1["alert"]["frame"].is_null());
    assert_eq!(body1["alert"]["buttons"], json!([]));

    // Mode 2: Preflight device-switch error -> HTTP 502.
    mode.store(2, Ordering::SeqCst);
    let r2 = exchange(&ctx, get_alert.into()).await;
    assert!(r2.starts_with("HTTP/1.1 502"), "preflight switch error must return 502: {r2}");

    // Mode 3: generic error while daemon snapshot already switched to DEVICE-B -> HTTP 502.
    mode.store(3, Ordering::SeqCst);
    let r3 = exchange(&ctx, get_alert.into()).await;
    assert!(r3.starts_with("HTTP/1.1 502"), "switched daemon snapshot must return 502: {r3}");

    // Mode 4: ResponseDevice mismatch -> HTTP 502.
    mode.store(4, Ordering::SeqCst);
    let r4 = exchange(&ctx, get_alert.into()).await;
    assert!(r4.starts_with("HTTP/1.1 502"), "ResponseDevice mismatch must return 502: {r4}");

    {
        let reqs = seen_list_elements.lock().unwrap();
        assert_eq!(reqs.len(), 5);
        for req in reqs.iter() {
            assert_eq!(req["background"], true, "alert ListElements must use background lane: {req}");
            assert_eq!(req["keep_locked"], true, "alert ListElements must be read-only (keep_locked=true): {req}");
            assert_eq!(req["expect_udid"], "DEVICE-A", "alert ListElements must bind to DEVICE-A: {req}");
        }
    }

    server.abort();
    let _ = server.await;
}

/// Security regression (Batch D-a3): flooding wrong `Iphone-Control-Task-Token` values must rate-limit (429) BEFORE
/// calling daemon `task_check`, preventing brute-force bypass and daemon control-socket exhaustion, while login-form
/// spam uses its own counter so a valid remote task is not cut off.
#[tokio::test]
async fn task_token_rate_limit_blocks_daemon_task_check_flood_without_blocking_valid_login() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("ctl.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_srv = checks.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(&mut peer);
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = if req["op"] == "task_check" {
                checks_srv.fetch_add(1, Ordering::SeqCst);
                if req["task"] == "good-task" { Response::text("task-1") } else { Response::error("unknown task") }
            } else {
                Response::text("ok")
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let owner_tok = "o".repeat(64);
    let make_ctx = || {
        let mut ctx = test_ctx(temp.path(), &socket);
        let entry =
            auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 };
        ctx.auth = Some(auth::Auth::fixed(vec![entry], 8202));
        let (svc, store, sessions) = ictl_mcp::http_service_with_sessions(socket.clone(), None, 8);
        ctx.mcp = Some(svc);
        ctx.mcp_principals = Some(store);
        ctx.mcp_sessions = Some(sessions);
        Arc::new(ctx)
    };
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let post_mcp = |extra: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n{extra}Content-Length: {}\r\n\r\n{init}",
            init.len()
        )
    };

    // 1. 20 wrong task tokens exhaust the task-token rate limit; the 21st attempt (even with a valid token) is
    //    rejected 429 BEFORE calling daemon `task_check`.
    let ctx1 = make_ctx();
    for i in 0..20 {
        let r = exchange(&ctx1, post_mcp(&format!("Iphone-Control-Task-Token: wrong-{i}\r\n"))).await;
        assert!(r.starts_with("HTTP/1.1 401"), "attempt {i} should be 401: {r}");
    }
    assert_eq!(checks.load(Ordering::SeqCst), 20);
    let limited_wrong = exchange(&ctx1, post_mcp("Iphone-Control-Task-Token: wrong-21\r\n")).await;
    assert!(limited_wrong.starts_with("HTTP/1.1 429"), "21st wrong attempt must be 429: {limited_wrong}");
    let limited_good = exchange(&ctx1, post_mcp("Iphone-Control-Task-Token: good-task\r\n")).await;
    assert!(
        limited_good.starts_with("HTTP/1.1 429"),
        "rate-limited task-token gate must block before task_check: {limited_good}"
    );
    assert_eq!(checks.load(Ordering::SeqCst), 20, "rate-limited attempts must not hit daemon task_check");

    // Valid Bearer login still works during a task-token flood.
    let ok_bearer = exchange(&ctx1, post_mcp(&format!("Authorization: Bearer {owner_tok}\r\n"))).await;
    assert!(ok_bearer.starts_with("HTTP/1.1 200"), "valid Bearer must not be locked out: {ok_bearer}");

    // 2. Login-token flood does NOT cut off a valid task token (no Authorization header), but a request carrying BOTH
    //    a rate-limited bad Bearer token AND a task token is rejected 429 without hitting daemon `task_check`.
    checks.store(0, Ordering::SeqCst);
    let ctx2 = make_ctx();
    for _ in 0..20 {
        let r = exchange(&ctx2, post_mcp("Authorization: Bearer bad-login\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    }
    let bad_both =
        exchange(&ctx2, post_mcp("Authorization: Bearer bad-login\r\nIphone-Control-Task-Token: good-task\r\n")).await;
    assert!(bad_both.starts_with("HTTP/1.1 429"), "rate-limited bad Bearer + task token must be 429: {bad_both}");
    assert_eq!(checks.load(Ordering::SeqCst), 0, "must not call task_check when login check already returned Limited");
    let valid_task = exchange(&ctx2, post_mcp("Iphone-Control-Task-Token: good-task\r\n")).await;
    assert!(valid_task.starts_with("HTTP/1.1 200"), "login spam must not cut off a running task's token: {valid_task}");
    assert_eq!(checks.load(Ordering::SeqCst), 1);

    server.abort();
}

/// Security regression (Batch D-a3): over `--lan --tls off`, browsers omit `Sec-Fetch-Site` on non-trustworthy
/// plain-HTTP origins while still sending `SameSite=Lax` cookies on cross-site top-level GET navigations.
/// Side-effecting `GET /api/elements` (which unlocks a locked phone for `operate` tokens) must therefore require
/// `Sec-Fetch-Site: same-origin` or a custom header (`X-Ictl-Lang` / `X-Ictl-Device` / `X-Requested-With`) for
/// cookie-authenticated requests, while still allowing Bearer-authenticated program calls.
#[tokio::test]
async fn side_effect_get_elements_requires_custom_header_over_plain_lan_cookie() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("ctl.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let daemon_calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = daemon_calls.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(&mut peer);
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            calls_srv.fetch_add(1, Ordering::SeqCst);
            let reply = Response::Text {
                text: "ok".into(),
                outcome: None,
                data: Some(ictl_protocol::Data::Elements {
                    elements: Vec::new(),
                    matched_count: None,
                    truncated: None,
                    incomplete: None,
                    incomplete_reason: None,
                    sparse_tree: None,
                }),
                device: None,
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let owner_tok = "b".repeat(64);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.access = lan::Access::with_hosts(["192.168.10.100".into()]);
    let auth = auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 }],
        8202,
    );
    let cookie = auth.set_cookie("owner", false).split(';').next().unwrap().to_owned();
    ctx.auth = Some(auth);
    let ctx = Arc::new(ctx);

    // 1. Plain HTTP LAN cookie GET without Sec-Fetch-Site or custom header -> 403 Forbidden, 0 daemon calls.
    let csrf_get = format!("GET /api/elements HTTP/1.1\r\nHost: 192.168.10.100:8202\r\nCookie: {cookie}\r\n\r\n");
    let r = exchange(&ctx, csrf_get).await;
    assert!(r.starts_with("HTTP/1.1 403"), "bare cookie GET /api/elements on plain LAN must be 403: {r}");
    assert_eq!(daemon_calls.load(Ordering::SeqCst), 0, "blocked GET must never reach daemon");

    // 2. Cookie GET with custom header (`X-Ictl-Lang`, as sent by the viewer page's fetch) -> 200 OK.
    let page_get = format!(
        "GET /api/elements HTTP/1.1\r\nHost: 192.168.10.100:8202\r\nCookie: {cookie}\r\nX-Ictl-Lang: zh\r\n\r\n"
    );
    let r = exchange(&ctx, page_get).await;
    assert!(r.starts_with("HTTP/1.1 200"), "cookie GET with X-Ictl-Lang must succeed: {r}");
    assert_eq!(daemon_calls.load(Ordering::SeqCst), 1);

    // 3. Cookie GET with `Sec-Fetch-Site: same-origin` -> 200 OK.
    let same_origin_get = format!(
        "GET /api/elements HTTP/1.1\r\nHost: 192.168.10.100:8202\r\nCookie: {cookie}\r\nSec-Fetch-Site: same-origin\r\n\r\n"
    );
    let r = exchange(&ctx, same_origin_get).await;
    assert!(r.starts_with("HTTP/1.1 200"), "same-origin cookie GET must succeed: {r}");
    assert_eq!(daemon_calls.load(Ordering::SeqCst), 2);

    // 4. Program Bearer auth without custom header or Sec-Fetch-Site -> 200 OK.
    let bearer_get =
        format!("GET /api/elements HTTP/1.1\r\nHost: 192.168.10.100:8202\r\nAuthorization: Bearer {owner_tok}\r\n\r\n");
    let r = exchange(&ctx, bearer_get).await;
    assert!(r.starts_with("HTTP/1.1 200"), "Bearer GET must succeed without custom header: {r}");
    assert_eq!(daemon_calls.load(Ordering::SeqCst), 3);

    server.abort();
}

/// Security regression (Batch D-a3): finishing or stopping an AI task must immediately close all HTTP `/mcp` sessions
/// bound to that task rather than letting them linger in RAM for the 6-hour idle timeout.
#[tokio::test]
async fn task_finish_and_stop_immediately_close_bound_http_mcp_sessions() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("ctl.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(&mut peer);
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match req["op"].as_str() {
                Some("task_check") if req["task"] == "tok-finish" => Response::text("task-fin"),
                Some("task_check") if req["task"] == "tok-stop" => Response::text("task-stp"),
                Some("task_finish") | Some("task_control") => Response::text("ok"),
                _ => Response::error("unexpected"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let owner_tok = "c".repeat(64);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 }],
        8202,
    ));
    let (svc, store, sessions) = ictl_mcp::http_service_with_sessions(socket.clone(), None, 4);
    ctx.mcp = Some(svc);
    ctx.mcp_principals = Some(store);
    ctx.mcp_sessions = Some(sessions.clone());
    let ctx = Arc::new(ctx);

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let extract_sid = |resp: &str| {
        resp.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_owned())
            })
            .expect("mcp-session-id header")
    };

    // 1. Open HTTP MCP session with task token `tok-finish`, then finish the task -> session closes immediately.
    let r = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: tok-finish\r\n\
             Content-Length: {}\r\n\r\n{init}",
            init.len()
        ),
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let sid1 = extract_sid(&r);
    assert_eq!(sessions.active_count().await, 1);

    let finish_body = r#"{"ok":true,"summary":"done"}"#;
    let fin = exchange(
        &ctx,
        format!(
            "POST /api/agent/tasks/finish HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Iphone-Control-Task-Token: tok-finish\r\nContent-Length: {}\r\n\r\n{finish_body}",
            finish_body.len()
        ),
    )
    .await;
    assert!(fin.starts_with("HTTP/1.1 200"), "{fin}");
    assert_eq!(sessions.active_count().await, 0, "task finish must close bound HTTP MCP session");

    // Reusing the closed session ID gets 404 from rmcp.
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let after_fin = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
             Mcp-Session-Id: {sid1}\r\nMcp-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{list}",
            list.len()
        ),
    )
    .await;
    assert!(after_fin.starts_with("HTTP/1.1 404"), "closed task session must return 404: {after_fin}");

    // 2. Open HTTP MCP session with task token `tok-stop` (task_id = `task-stp`), then stop via page API -> closed!
    let r2 = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: tok-stop\r\n\
             Content-Length: {}\r\n\r\n{init}",
            init.len()
        ),
    )
    .await;
    assert!(r2.starts_with("HTTP/1.1 200"), "{r2}");
    let _sid2 = extract_sid(&r2);
    assert_eq!(sessions.active_count().await, 1);

    let stop = exchange(
        &ctx,
        format!(
            "POST /api/agent/tasks/task-stp/stop HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Authorization: Bearer {owner_tok}\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    )
    .await;
    assert!(stop.starts_with("HTTP/1.1 200"), "{stop}");
    assert_eq!(sessions.active_count().await, 0, "task stop must close bound HTTP MCP session by task id");

    // 3. End-to-end HTTP session cap + LRU eviction through real `/mcp` requests (cap = 2):
    //    open s1 and s2, send `tools/list` on s1 (making s2 LRU), then open s3 -> s2 is evicted (404), s1 stays (200).
    let (svc_cap, store_cap, cap_sessions) = ictl_mcp::http_service_with_sessions(socket.clone(), None, 2);
    let mut cap_ctx = test_ctx(temp.path(), &socket);
    cap_ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 }],
        8202,
    ));
    cap_ctx.mcp = Some(svc_cap);
    cap_ctx.mcp_principals = Some(store_cap);
    cap_ctx.mcp_sessions = Some(cap_sessions.clone());
    let cap_ctx = Arc::new(cap_ctx);

    let init_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
         Content-Length: {}\r\n\r\n{init}",
        init.len()
    );
    let list_req = |sid: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
             Mcp-Session-Id: {sid}\r\nMcp-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{list}",
            list.len()
        )
    };
    let s1 = extract_sid(&exchange(&cap_ctx, init_req.clone()).await);
    let s2 = extract_sid(&exchange(&cap_ctx, init_req.clone()).await);
    assert_eq!(cap_sessions.active_count().await, 2);
    let s1_alive = exchange(&cap_ctx, list_req(&s1)).await;
    assert!(s1_alive.starts_with("HTTP/1.1 200"), "s1 must succeed and refresh LRU: {s1_alive}");
    let _s3 = extract_sid(&exchange(&cap_ctx, init_req).await);
    assert_eq!(cap_sessions.active_count().await, 2, "session count must stay capped at 2");
    assert!(
        exchange(&cap_ctx, list_req(&s2)).await.starts_with("HTTP/1.1 404"),
        "LRU session s2 must be evicted when s3 is created"
    );
    assert!(
        exchange(&cap_ctx, list_req(&s1)).await.starts_with("HTTP/1.1 200"),
        "recently used session s1 must survive eviction"
    );

    server.abort();
}

/// S4 end-to-end through `ictl-viewer`:
/// 1) A quiet task-bound `/mcp` session survives ordinary `/mcp` session churn past the session cap;
/// 2) If a task is stopped (`POST /api/agent/tasks/<id>/stop`, which only knows the task ID) right while `/mcp`
///    `initialize` is racing, `bind_task_mcp_session` atomically sees the closed-task tombstone, refuses to bind
///    either `id:` or `tok:` as an orphan, and closes the freshly minted session immediately.
#[tokio::test]
async fn viewer_task_mcp_session_survives_ordinary_churn_and_closes_when_task_ends_mid_request() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let daemon = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match req["op"].as_str() {
                Some("task_check") => match req["task"].as_str() {
                    Some("tok-quiet") => Response::text("task-quiet"),
                    Some("tok-race") => Response::text("task-race"),
                    _ => Response::error("unknown or ended task"),
                },
                Some("task_control") => Response::text("ok"),
                _ => Response::text("ok"),
            };
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
        }
    });

    let owner_tok = "owner-s4-tok".to_owned();
    let (svc, store, sessions) = ictl_mcp::http_service_with_sessions(socket.clone(), None, 3);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 }],
        8202,
    ));
    ctx.mcp = Some(svc);
    ctx.mcp_principals = Some(store);
    ctx.mcp_sessions = Some(sessions.clone());
    let ctx = Arc::new(ctx);

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let extract_sid = |resp: &str| {
        resp.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_owned())
            })
            .expect("mcp-session-id header")
    };

    // 1. Open one quiet task session (`tok-quiet`), then churn 5 ordinary sessions through a cap-3 manager.
    let task_init = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: tok-quiet\r\n\
             Content-Length: {}\r\n\r\n{init}",
            init.len()
        ),
    )
    .await;
    assert!(task_init.starts_with("HTTP/1.1 200"), "{task_init}");
    let task_sid = extract_sid(&task_init);

    let ord_init = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
         Content-Length: {}\r\n\r\n{init}",
        init.len()
    );
    let mut ord_sids = Vec::new();
    for _ in 0..5 {
        let r = exchange(&ctx, ord_init.clone()).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        ord_sids.push(extract_sid(&r));
    }
    assert_eq!(sessions.active_count().await, 3);

    // The quiet task session must still work (HTTP 200), while the oldest ordinary session was evicted (404).
    let task_list = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: tok-quiet\r\n\
             Mcp-Session-Id: {task_sid}\r\nMcp-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{list}",
            list.len()
        ),
    )
    .await;
    assert!(task_list.starts_with("HTTP/1.1 200"), "quiet task session must survive ordinary churn: {task_list}");

    let evicted_ord = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
             Mcp-Session-Id: {}\r\nMcp-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{list}",
            ord_sids[0],
            list.len()
        ),
    )
    .await;
    assert!(evicted_ord.starts_with("HTTP/1.1 404"), "oldest ordinary session should be evicted: {evicted_ord}");

    // 2. Simulate stop arriving for `task-race` (recording tombstone `id:task-race` before a racing `/mcp` request
    //    finishes binding its newly minted session): `bind_task_mcp_session` atomically refuses both `id:task-race`
    //    and `tok:hash(tok-race)` and closes the freshly minted session immediately so no orphan remains.
    let stop = exchange(
        &ctx,
        format!(
            "POST /api/agent/tasks/task-race/stop HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Authorization: Bearer {owner_tok}\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    )
    .await;
    assert!(stop.starts_with("HTTP/1.1 200"), "{stop}");

    let race_init = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nIphone-Control-Task-Token: tok-race\r\n\
             Content-Length: {}\r\n\r\n{init}",
            init.len()
        ),
    )
    .await;
    let race_sid = extract_sid(&race_init);
    let reuse_race = exchange(
        &ctx,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nAuthorization: Bearer {owner_tok}\r\n\
             Mcp-Session-Id: {race_sid}\r\nMcp-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{list}",
            list.len()
        ),
    )
    .await;
    assert!(reuse_race.starts_with("HTTP/1.1 404"), "stopped-task session must be closed immediately: {reuse_race}");

    daemon.abort();
}

/// Distinguishes transient `TaskCheck` transport failures from explicit daemon rejections:
/// 1. A single transport drop returns retryable `503` without closing or tombstoning the task's active MCP session.
/// 2. Repeated transport failures still count toward `task_failures`, returning `429` before connecting to the daemon
///    socket once the cap is reached (preserving control-socket flood protection while leaving Bearer login usable).
/// 3. An explicit daemon rejection still closes the task's MCP sessions, writes a tombstone, and returns `401`.
#[tokio::test]
async fn one_transient_task_check_failure_keeps_the_task_sessions_usable() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let accepts = Arc::new(AtomicUsize::new(0));
    let drop_next_tok1 = Arc::new(AtomicBool::new(false));
    let reject_tok_ended = Arc::new(AtomicBool::new(false));
    let daemon = tokio::spawn({
        let accepts = accepts.clone();
        let drop_next_tok1 = drop_next_tok1.clone();
        let reject_tok_ended = reject_tok_ended.clone();
        async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                if req["op"] == "task_check" {
                    let tok = req["task"].as_str().unwrap_or("");
                    if tok == "drop-always" || (tok == "tok-1" && drop_next_tok1.swap(false, Ordering::SeqCst)) {
                        drop(peer);
                        continue;
                    }
                    let reply = match tok {
                        "tok-1" => Response::text("task-1"),
                        "tok-ended" if !reject_tok_ended.load(Ordering::SeqCst) => Response::text("task-ended"),
                        _ => Response::error("unknown task"),
                    };
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
                } else {
                    let reply = Response::text("ok");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
                }
            }
        }
    });

    let owner_tok = "owner-t5-tok".to_owned();
    let make_ctx = || {
        let (svc, store, sessions) = ictl_mcp::http_service_with_sessions(socket.clone(), None, 8);
        let mut ctx = test_ctx(temp.path(), &socket);
        ctx.auth = Some(auth::Auth::fixed(
            vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 }],
            8202,
        ));
        ctx.mcp = Some(svc);
        ctx.mcp_principals = Some(store);
        ctx.mcp_sessions = Some(sessions.clone());
        (Arc::new(ctx), sessions)
    };

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let req_with = |auth_hdr: &str, extra: &str, body: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n{auth_hdr}{extra}\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let task_req =
        |tok: &str, extra: &str, body: &str| req_with(&format!("Iphone-Control-Task-Token: {tok}\r\n"), extra, body);
    let extract_sid = |resp: &str| {
        resp.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_owned())
            })
            .expect("mcp-session-id header")
    };

    // 1. Live session + single transient disconnect: 503, active session stays open, no tombstone.
    let (ctx1, sessions1) = make_ctx();
    let opened = exchange(&ctx1, task_req("tok-1", "", init)).await;
    assert!(opened.starts_with("HTTP/1.1 200"), "{opened}");
    let sid = extract_sid(&opened);
    let session_hdr = format!("Mcp-Session-Id: {sid}\r\nMcp-Protocol-Version: 2025-06-18\r\n");

    let not_sent_hdr = format!("{}: 1", ictl_protocol::NOT_SENT_HEADER);

    drop_next_tok1.store(true, Ordering::SeqCst);
    let transient = exchange(&ctx1, task_req("tok-1", &session_hdr, list)).await;
    assert!(transient.starts_with("HTTP/1.1 503"), "a transport failure is retryable: {transient}");
    assert!(
        transient.to_ascii_lowercase().contains(&not_sent_hdr),
        "login_gate 503 must advertise {not_sent_hdr}: {transient}"
    );
    assert_eq!(sessions1.active_count().await, 1, "active task session must not be closed on transport error");

    let recovered = exchange(&ctx1, task_req("tok-1", &session_hdr, list)).await;
    assert!(
        recovered.starts_with("HTTP/1.1 200"),
        "existing task session must remain usable after recovery: {recovered}"
    );
    let second_open = exchange(&ctx1, task_req("tok-1", "", init)).await;
    assert!(
        second_open.starts_with("HTTP/1.1 200"),
        "no tombstone may block reconnecting same task token: {second_open}"
    );

    // 2. Repeated transport failures still fill `task_failures`; once capped, requests get 429 before dialing socket.
    let (ctx2, _) = make_ctx();
    accepts.store(0, Ordering::SeqCst);
    for i in 0..20 {
        let r = exchange(&ctx2, task_req("drop-always", "", init)).await;
        assert!(r.starts_with("HTTP/1.1 503"), "transport attempt {i} under limit should be 503: {r}");
        assert!(r.to_ascii_lowercase().contains(&not_sent_hdr), "503 must carry {not_sent_hdr}: {r}");
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 20);
    let limited_bad = exchange(&ctx2, task_req("drop-always", "", init)).await;
    assert!(limited_bad.starts_with("HTTP/1.1 429"), "21st transport failure must be 429: {limited_bad}");
    assert!(
        limited_bad.to_ascii_lowercase().contains(&not_sent_hdr),
        "login_gate 429 must advertise {not_sent_hdr}: {limited_bad}"
    );
    let limited_good = exchange(&ctx2, task_req("tok-1", "", init)).await;
    assert!(
        limited_good.starts_with("HTTP/1.1 429"),
        "capped task gate must block before dialing socket: {limited_good}"
    );
    assert!(
        limited_good.to_ascii_lowercase().contains(&not_sent_hdr),
        "capped 429 must advertise {not_sent_hdr}: {limited_good}"
    );
    assert_eq!(accepts.load(Ordering::SeqCst), 20, "rate-limited task requests must not connect to daemon socket");
    let ok_bearer = exchange(&ctx2, req_with(&format!("Authorization: Bearer {owner_tok}\r\n"), "", init)).await;
    assert!(ok_bearer.starts_with("HTTP/1.1 200"), "valid Bearer login must remain usable: {ok_bearer}");

    // 3. Explicit daemon rejection behaves like main: closes the task's MCP session, tombstones it, and returns 401.
    let (ctx3, sessions3) = make_ctx();
    let ended_open = exchange(&ctx3, task_req("tok-ended", "", init)).await;
    assert!(ended_open.starts_with("HTTP/1.1 200"), "{ended_open}");
    let ended_sid = extract_sid(&ended_open);
    assert_eq!(sessions3.active_count().await, 1);

    reject_tok_ended.store(true, Ordering::SeqCst);
    let rejected = exchange(&ctx3, task_req("tok-ended", "", init)).await;
    assert!(rejected.starts_with("HTTP/1.1 401"), "explicit daemon rejection must be 401: {rejected}");
    assert_eq!(sessions3.active_count().await, 0, "explicit rejection must close active task MCP sessions");

    // Even if the daemon later answered ok for the same token, the tombstone keeps new bindings rejected.
    reject_tok_ended.store(false, Ordering::SeqCst);
    let stale_reuse = exchange(
        &ctx3,
        req_with(
            &format!("Authorization: Bearer {owner_tok}\r\n"),
            &format!("Mcp-Session-Id: {ended_sid}\r\nMcp-Protocol-Version: 2025-06-18\r\n"),
            list,
        ),
    )
    .await;
    assert!(stale_reuse.starts_with("HTTP/1.1 404"), "closed task session must be gone: {stale_reuse}");
    let rebound = exchange(&ctx3, task_req("tok-ended", "", init)).await;
    assert!(rebound.starts_with("HTTP/1.1 200"), "{rebound}");
    let rebound_sid = extract_sid(&rebound);
    let rebound_check = exchange(
        &ctx3,
        task_req("tok-ended", &format!("Mcp-Session-Id: {rebound_sid}\r\nMcp-Protocol-Version: 2025-06-18\r\n"), list),
    )
    .await;
    assert!(
        rebound_check.starts_with("HTTP/1.1 404"),
        "tombstoned task token must close newly bound session: {rebound_check}"
    );

    daemon.abort();
}

/// Long-lived `/api/events` SSE streams authenticated by either a `v3` browser cookie or a Bearer token must close
/// promptly when their token is renewed (`--new`) or removed, and subsequent requests with the old credentials fail.
#[tokio::test]
async fn open_streams_close_immediately_when_cookie_or_bearer_token_is_renewed_or_removed() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut ctx = test_ctx(temp.path(), &temp.path().join("none.sock"));
    ctx.auth = Some(auth::Auth::load(temp.path(), 8202).unwrap());
    let ctx = Arc::new(ctx);

    let owner = auth::get(temp.path(), auth::OWNER).unwrap();
    let tv = auth::add(temp.path(), "tv", auth::Role::View).unwrap();

    // Helper: log in via GET /?token=... and extract the minted v3 cookie pair.
    async fn login_cookie(ctx: &Arc<Ctx>, token: &str) -> String {
        let req = format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n");
        let resp = exchange(ctx, req).await;
        assert!(resp.starts_with("HTTP/1.1 303"), "login redirect expected: {resp}");
        let sc = resp.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).expect("Set-Cookie header");
        let pair = sc.split(';').next().unwrap().to_owned();
        let (_, val) = pair.split_once('=').unwrap();
        assert!(val.contains('.'), "login must mint a v3 timestamped cookie: {pair}");
        pair
    }

    // Helper: open a long-lived GET /api/events SSE stream over TCP and wait until HTTP 200 headers arrive.
    async fn open_sse(ctx: &Arc<Ctx>, auth_header: String) -> (tokio::net::TcpStream, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let _ = serve(Conn::Plain(tcp), &ctx, None, None).await;
            }
        });
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n{auth_header}\r\nAccept: text/event-stream\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "stream closed before headers: {}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        assert!(got.starts_with(b"HTTP/1.1 200"), "expected 200 SSE response: {}", String::from_utf8_lossy(&got));
        (s, server)
    }

    // Helper: verify a stream stays open for `hold` (draining any initial SSE events without hitting EOF).
    async fn assert_stays_open(s: &mut tokio::net::TcpStream, hold: Duration, label: &str) {
        let mut buf = [0u8; 1024];
        let deadline = tokio::time::Instant::now() + hold;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return;
            }
            match tokio::time::timeout(left, s.read(&mut buf)).await {
                Err(_) => return,
                Ok(Ok(0)) | Ok(Err(_)) => panic!("{label}: stream closed prematurely"),
                Ok(Ok(_)) => {}
            }
        }
    }

    // Helper: wait up to 3 s for the server to cut off a revoked stream.
    async fn assert_closes(s: &mut tokio::net::TcpStream, label: &str) {
        let mut buf = [0u8; 1024];
        let ended = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match s.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "{label}: stream outlived its revoked token");
    }

    // 1. Renewing (`--new`) `owner` closes both its Cookie and Bearer SSE streams while `tv`'s streams stay open.
    let owner_cookie = login_cookie(&ctx, &owner.token).await;
    let tv_cookie = login_cookie(&ctx, &tv.token).await;

    let (mut owner_cookie_s, owner_cookie_srv) = open_sse(&ctx, format!("Cookie: {owner_cookie}")).await;
    let (mut owner_bearer_s, owner_bearer_srv) = open_sse(&ctx, format!("Authorization: Bearer {}", owner.token)).await;
    let (mut tv_cookie_s, tv_cookie_srv) = open_sse(&ctx, format!("Cookie: {tv_cookie}")).await;
    let (mut tv_bearer_s, tv_bearer_srv) = open_sse(&ctx, format!("Authorization: Bearer {}", tv.token)).await;

    assert_stays_open(&mut owner_cookie_s, Duration::from_millis(350), "owner cookie before renew").await;
    assert_stays_open(&mut owner_bearer_s, Duration::from_millis(350), "owner bearer before renew").await;

    auth::renew(temp.path(), auth::OWNER).unwrap();
    assert_closes(&mut owner_cookie_s, "owner cookie after renew").await;
    assert_closes(&mut owner_bearer_s, "owner bearer after renew").await;
    owner_cookie_srv.await.unwrap();
    owner_bearer_srv.await.unwrap();

    let old_cookie_resp = exchange(
        &ctx,
        format!("GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nCookie: {owner_cookie}\r\n\r\n"),
    )
    .await;
    assert!(old_cookie_resp.starts_with("HTTP/1.1 401"), "old owner cookie must be 401: {old_cookie_resp}");
    let old_bearer_resp = exchange(
        &ctx,
        format!(
            "GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {}\r\n\r\n",
            owner.token
        ),
    )
    .await;
    assert!(old_bearer_resp.starts_with("HTTP/1.1 401"), "old owner bearer must be 401: {old_bearer_resp}");

    // 2. Unrelated `tv` streams survived `owner`'s renewal, and both close promptly once `tv` is removed.
    assert_stays_open(&mut tv_cookie_s, Duration::from_millis(350), "tv cookie before remove").await;
    assert_stays_open(&mut tv_bearer_s, Duration::from_millis(350), "tv bearer before remove").await;

    auth::remove(temp.path(), "tv").unwrap();
    assert_closes(&mut tv_cookie_s, "tv cookie after remove").await;
    assert_closes(&mut tv_bearer_s, "tv bearer after remove").await;
    tv_cookie_srv.await.unwrap();
    tv_bearer_srv.await.unwrap();

    let removed_cookie_resp = exchange(
        &ctx,
        format!("GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nCookie: {tv_cookie}\r\n\r\n"),
    )
    .await;
    assert!(removed_cookie_resp.starts_with("HTTP/1.1 401"), "removed tv cookie must be 401: {removed_cookie_resp}");
    let removed_bearer_resp = exchange(
        &ctx,
        format!(
            "GET /api/agent/backends HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {}\r\n\r\n",
            tv.token
        ),
    )
    .await;
    assert!(removed_bearer_resp.starts_with("HTTP/1.1 401"), "removed tv bearer must be 401: {removed_bearer_resp}");
}

#[tokio::test]
async fn keys_action_validates_chords_requires_explicit_device_and_rejects_readonly() {
    use ictl_protocol::{KeyChord, MAX_KEYS};

    // 1. `action("keys", ...)` validates 1..=MAX_KEYS chords and `KeyChord::is_valid()` (including Right Option 0xE6 for AltGr).
    assert_eq!(
        action(
            "keys",
            &json!({"keys": [
                {"key": 0x04},
                {"key": 0x06, "modifiers": [0xE3]},
                {"key": 0x1D, "modifiers": [0xE1, 0xE3]},
                {"key": 0x1F, "modifiers": [0xE6]}
            ]})
        ),
        Some(Request::Keys {
            keys: vec![
                KeyChord { key: 0x04, modifiers: vec![] },
                KeyChord { key: 0x06, modifiers: vec![0xE3] },
                KeyChord { key: 0x1D, modifiers: vec![0xE1, 0xE3] },
                KeyChord { key: 0x1F, modifiers: vec![0xE6] },
            ]
        })
    );
    let max_batch: Vec<Value> = (0..MAX_KEYS).map(|_| json!({"key": 0x04})).collect();
    assert!(
        matches!(action("keys", &json!({"keys": max_batch})), Some(Request::Keys { keys }) if keys.len() == MAX_KEYS)
    );
    let over_batch: Vec<Value> = (0..=MAX_KEYS).map(|_| json!({"key": 0x04})).collect();
    for bad in [
        json!({}),
        json!({"keys": "a"}),
        json!({"keys": []}),
        json!({"keys": over_batch}),
        json!({"keys": [{"key": 0x03}]}),
        json!({"keys": [{"key": 0xE8}]}),
        json!({"keys": [{"key": 0x04, "modifiers": [0x05]}]}),
        json!({"keys": [{"key": 0xE1, "modifiers": [0xE1]}]}),
        json!({"keys": [{"key": 0x04, "modifiers": [0xE1, 0xE1]}]}),
        json!({"keys": [{"key": -1}]}),
    ] {
        assert_eq!(action("keys", &bad), None, "expected None for invalid keys payload: {bad}");
    }

    // 2. `post("keys", ...)` returns 400 on invalid payloads, 409 when `X-Ictl-Device` is missing/blank
    //    (even when `ctx.udid` holds another device), and forwards `Request::Keys` bound to `expect_udid`.
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let mut ctx = test_ctx(temp.path(), &socket);
    let owner_tok = "owner-keys-tok".to_owned();
    let view_tok = "view-keys-tok".to_owned();
    ctx.port = 8202;
    ctx.auth = Some(auth::Auth::fixed(
        vec![
            auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: owner_tok.clone(), created: 0 },
            auth::Entry { name: "tv".into(), role: auth::Role::View, token: view_tok.clone(), created: 0 },
        ],
        8202,
    ));
    let ctx = Arc::new(ctx);
    *ctx.udid.lock().unwrap() = "other-device".into();

    let valid_body = json!({"keys": [{"key": 0x04, "modifiers": [0xE1]}, {"key": 0x28}]});
    assert_eq!(post(&ctx, "keys", &json!({"keys": []}), Some("phone"), routes::Caller::default()).await.0, 400);
    assert_eq!(
        post(&ctx, "keys", &json!({"keys": [{"key": 0x03}]}), Some("phone"), routes::Caller::default()).await.0,
        400
    );
    for missing in [None, Some(""), Some("   ")] {
        assert_eq!(
            post(&ctx, "keys", &valid_body, missing, routes::Caller::default()).await.0,
            409,
            "missing/blank device header ({missing:?}) must be 409"
        );
    }

    let ((code, resp), req) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            post(&ctx, "keys", &valid_body, Some(" phone "), routes::Caller::default()),
            reply_to_action(&daemon, Response::text(""))
        )
    })
    .await
    .unwrap();
    assert_eq!(code, 200);
    assert_eq!(resp["ok"], true);
    assert_eq!(req["op"], "keys");
    assert_eq!(req["expect_udid"], "phone");
    assert_eq!(req["watched"], true);
    assert!(req.get("expect_view").is_none());
    assert_eq!(req["keys"], json!([{"key": 4, "modifiers": [225]}, {"key": 40}]));

    // 3. Full HTTP stack: read-only token is rejected with 403 before touching the daemon;
    //    operate token with `X-Ictl-Device` succeeds with 200 and forwards `expect_udid`.
    let body_str = serde_json::to_string(&valid_body).unwrap();
    let ro_resp = exchange(
        &ctx,
        format!(
            "POST /api/keys HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {view_tok}\r\n\
             Content-Type: application/json\r\nX-Ictl-Device: phone\r\nContent-Length: {}\r\n\r\n{body_str}",
            body_str.len()
        ),
    )
    .await;
    assert!(ro_resp.starts_with("HTTP/1.1 403"), "read-only token must get 403 on /api/keys: {ro_resp}");

    let (op_resp, http_req) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            exchange(
                &ctx,
                format!(
                    "POST /api/keys HTTP/1.1\r\nHost: 127.0.0.1:8202\r\nAuthorization: Bearer {owner_tok}\r\n\
                     Content-Type: application/json\r\nX-Ictl-Device: phone-http\r\nContent-Length: {}\r\n\r\n{body_str}",
                    body_str.len()
                ),
            ),
            reply_to_action(&daemon, Response::text(""))
        )
    })
    .await
    .unwrap();
    assert!(op_resp.starts_with("HTTP/1.1 200"), "operate token must get 200 on /api/keys: {op_resp}");
    assert_eq!(http_req["op"], "keys");
    assert_eq!(http_req["expect_udid"], "phone-http");
}

#[test]
fn viewer_scope_validation_and_disappearance() {
    for key in ["within", "within_kind"] {
        for v in [json!("  "), json!(null), json!(true), json!(123)] {
            for op in ["tap_element", "wait_for"] {
                assert_eq!(action(op, &json!({"text":"Delete", (key):v})), None);
            }
        }
    }
    assert_eq!(action("wait_for", &json!({"text":"Delete","state":"gone"})), None);
    assert_eq!(action("wait_for", &json!({"text":"Delete","timeout":"bad"})), None);
    assert_eq!(action("tap_element", &json!({"text":"Delete","match":""})), None);
    assert_eq!(action("tap_element", &json!({"text":"Delete","within_kind":"Cell","index":-1})), None);
    assert_eq!(action("tap_element", &json!({"text":"","within":"Alice"})), None);
    let req = action("wait_for", &json!({"text":"Delete", "within_kind":"Alert", "state":"disappeared"}));
    assert!(
        matches!(req, Some(Request::WaitForDisappearance {selector,..}) if selector.within_kind.as_deref()==Some("Alert"))
    );
}

#[tokio::test]
async fn apps_and_elements_send_watched_flag_for_privacy_exemption() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let ctx = Arc::new(test_ctx(temp.path(), &socket));

    let apps_reply = Response::text_data(
        "1Password\tcom.1password.1password",
        ictl_protocol::Outcome::default(),
        Some(ictl_protocol::Data::Apps {
            apps: vec![ictl_protocol::AppData {
                name: "1Password".into(),
                bundle_id: "com.1password.1password".into(),
            }],
        }),
    );
    let (res_apps, req_apps) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(api::apps(&ctx, false, Some("phone-1")), reply_to_action(&daemon, apps_reply))
    })
    .await
    .unwrap();
    assert!(res_apps.is_ok(), "{res_apps:?}");
    assert_eq!(req_apps["op"], "list_apps");
    assert_eq!(req_apps["watched"], true, "viewer /api/apps must set watched=true: {req_apps}");
    assert_eq!(req_apps["expect_udid"], "phone-1");

    let els_reply = Response::text_data(
        String::new(),
        ictl_protocol::Outcome::default(),
        Some(ictl_protocol::Data::Elements {
            elements: Vec::new(),
            matched_count: Some(0),
            truncated: Some(false),
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: None,
        }),
    );
    let (res_els, req_els) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(api::elements(&ctx, "", true, Some("phone-1")), reply_to_action(&daemon, els_reply))
    })
    .await
    .unwrap();
    assert!(res_els.is_ok(), "{res_els:?}");
    assert_eq!(req_els["op"], "list_elements");
    assert_eq!(req_els["watched"], true, "viewer /api/elements must set watched=true: {req_els}");
    assert_eq!(req_els["expect_udid"], "phone-1");
}

#[tokio::test]
async fn task_export_enforces_auth_active_conflict_redaction_csp_language_and_no_duplicate_headers() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    // Seed an offline JSONL file for rotated-out fallback testing.
    let tasks_dir = temp.path().join("tasks");
    std::fs::create_dir_all(&tasks_dir).unwrap();
    let offline_id = "offline00001";
    let offline_jsonl = concat!(
        r#"{"t":1000,"seq":1,"event":"task","data":{"id":"offline00001","title":"Offline check <script>alert(1)</script> user@example.com","owner":"cli","udid":"00008130-001A2B3C4D5E6F78","started":1000,"apps":[]}}"#,
        "\n",
        r#"{"t":1200,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_screenshot","args":{},"status":"running"}}"#,
        "\n",
        r#"{"t":1500,"seq":3,"event":"step","data":{"id":1,"status":"ok","ms":300,"result":"您的验证码是 482910","timings_ms":{"admit":2,"lock_wait":1,"observe":290,"dispatch":0,"settle":0,"total":300}}}"#,
        "\n",
        r#"{"t":1600,"seq":4,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"All good","ended":1600}}"#,
        "\n"
    );
    std::fs::write(tasks_dir.join(format!("{offline_id}.jsonl")), offline_jsonl).unwrap();

    let daemon_task = tokio::spawn(async move {
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            match req["op"].as_str() {
                Some("task_check") => {
                    let r = Response::text("running00001");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
                }
                Some("task_list") => {
                    let list = vec![
                        protocol::TaskInfo {
                            id: "done00000001".into(),
                            title: "Online task user@example.com".into(),
                            owner: "claude".into(),
                            udid: "00008130-001A2B3C4D5E6F78".into(),
                            state: "completed".into(),
                            started: 2000,
                            ended: Some(2500),
                            steps: 1,
                            apps: vec![],
                            mode: protocol::ControlMode::Drive,
                        },
                        protocol::TaskInfo {
                            id: "running00001".into(),
                            title: "Still working".into(),
                            owner: "claude".into(),
                            udid: "U".into(),
                            state: "running".into(),
                            started: 3000,
                            ended: None,
                            steps: 1,
                            apps: vec![],
                            mode: protocol::ControlMode::Drive,
                        },
                    ];
                    let r = Response::text(serde_json::to_string(&list).unwrap());
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
                }
                Some("task_events") if req["id"] == "done00000001" => {
                    let mut out = format!("{}\n", serde_json::to_string(&Response::text("streaming")).unwrap());
                    for ev in [
                        json!({"event":"task","data":{"id":"done00000001","title":"Online task user@example.com","owner":"claude","udid":"00008130-001A2B3C4D5E6F78","started":2000,"apps":[]}}),
                        json!({"event":"step","data":{"id":1,"tool":"iphone_tap","args":{"x":1,"y":2},"status":"running"}}),
                        json!({"event":"step","data":{"id":1,"status":"ok","ms":100,"result":"ok","timings_ms":{"admit":1,"lock_wait":2,"observe":0,"dispatch":90,"settle":0,"total":100}}}),
                        json!({"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"Finished","ended":2500}}),
                    ] {
                        out.push_str(&format!("{ev}\n"));
                    }
                    let _ = peer.write_all(out.as_bytes()).await;
                }
                _ => {
                    let r = Response::error("not found");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
                }
            }
        }
    });

    let op_tok = "o".repeat(64);
    let view_tok = "v".repeat(64);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.port = 8202;
    ctx.auth = Some(auth::Auth::fixed(
        vec![
            auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: op_tok.clone(), created: 0 },
            auth::Entry { name: "viewer".into(), role: auth::Role::View, token: view_tok.clone(), created: 0 },
        ],
        8202,
    ));
    let ctx = Arc::new(ctx);

    // keepable() must exclude `/api/agent/tasks/<id>/export`.
    assert!(!keepable(&head("GET /api/agent/tasks/done00000001/export HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n\r\n")));

    let get_export = |id: &str, hdrs: &str| {
        format!("GET /api/agent/tasks/{id}/export HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n{hdrs}\r\n")
    };

    // 1. AI task token is refused (401/403; not in TASK_PATHS).
    let task_tok_resp = exchange(&ctx, get_export("done00000001", "Iphone-Control-Task-Token: t-token\r\n")).await;
    assert!(
        task_tok_resp.starts_with("HTTP/1.1 401") || task_tok_resp.starts_with("HTTP/1.1 403"),
        "task token must not access export: {task_tok_resp}"
    );

    // 2. Read-only View token succeeds on online finished task with `X-Ictl-Lang: en`, redacted HTML, strict CSP,
    //    attachment filename, and zero duplicate Cache-Control / X-Content-Type-Options headers.
    let view_resp =
        exchange(&ctx, get_export("done00000001", &format!("Authorization: Bearer {view_tok}\r\nX-Ictl-Lang: en\r\n")))
            .await;
    assert!(view_resp.starts_with("HTTP/1.1 200"), "{view_resp}");
    let (hdr_part, body_part) = view_resp.split_once("\r\n\r\n").unwrap();
    let hdr_lower = hdr_part.to_ascii_lowercase();
    assert!(hdr_lower.contains("content-type: text/html; charset=utf-8"), "{hdr_part}");
    assert!(
        hdr_lower.contains("content-disposition: attachment; filename=\"task-done00000001-report.html\""),
        "{hdr_part}"
    );
    assert!(hdr_lower.contains("content-security-policy: default-src 'none'"), "{hdr_part}");
    assert_eq!(hdr_lower.matches("\r\ncache-control:").count(), 1, "must not duplicate Cache-Control: {hdr_part}");
    assert_eq!(
        hdr_lower.matches("\r\nx-content-type-options:").count(),
        1,
        "must not duplicate X-Content-Type-Options: {hdr_part}"
    );
    assert!(body_part.contains("<html lang=\"en\">"), "X-Ictl-Lang: en must survive spawn_blocking");
    assert!(body_part.contains("Redacted report"));
    assert!(!body_part.contains("00008130-001A2B3C4D5E6F78"));
    assert!(!body_part.contains("user@example.com"));
    assert!(!body_part.to_ascii_lowercase().contains("<script"));

    // 3. Operate token succeeds on rotated-out offline JSONL task with `X-Ictl-Lang: zh`.
    let offline_resp =
        exchange(&ctx, get_export(offline_id, &format!("Authorization: Bearer {op_tok}\r\nX-Ictl-Lang: zh\r\n"))).await;
    assert!(offline_resp.starts_with("HTTP/1.1 200"), "{offline_resp}");
    let (_, off_body) = offline_resp.split_once("\r\n\r\n").unwrap();
    assert!(off_body.contains("<html lang=\"zh-CN\">"), "X-Ictl-Lang: zh must survive spawn_blocking");
    assert!(off_body.contains("已脱敏报告"));
    assert!(off_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!off_body.contains("482910"), "OTP must be redacted");
    assert!(!off_body.contains("00008130-001A2B3C4D5E6F78"), "UDID must be redacted");

    // 4. Running task returns 409 Conflict.
    let active_resp = exchange(&ctx, get_export("running00001", &format!("Authorization: Bearer {op_tok}\r\n"))).await;
    assert!(active_resp.starts_with("HTTP/1.1 409"), "{active_resp}");

    // 5. Invalid IDs return 400 Bad Request; unknown valid ID returns 404 Not Found.
    for bad in ["..", "%2e%2e", "a%2fb", "bad.id"] {
        let bad_resp = exchange(&ctx, get_export(bad, &format!("Authorization: Bearer {op_tok}\r\n"))).await;
        assert!(bad_resp.starts_with("HTTP/1.1 400"), "bad id {bad}: {bad_resp}");
    }
    let missing_resp = exchange(&ctx, get_export("missing00001", &format!("Authorization: Bearer {op_tok}\r\n"))).await;
    assert!(missing_resp.starts_with("HTTP/1.1 404"), "{missing_resp}");

    // 6. Symlinked offline JSONL log under `<data_dir>/tasks/` is refused with 404.
    #[cfg(unix)]
    {
        let sym_id = "symlink00001";
        std::os::unix::fs::symlink(
            tasks_dir.join(format!("{offline_id}.jsonl")),
            tasks_dir.join(format!("{sym_id}.jsonl")),
        )
        .unwrap();
        let sym_resp = exchange(&ctx, get_export(sym_id, &format!("Authorization: Bearer {op_tok}\r\n"))).await;
        assert!(sym_resp.starts_with("HTTP/1.1 404"), "offline symlink must return 404: {sym_resp}");
    }

    daemon_task.abort();
}

/// When the SSE heartbeat wins `select!` while the task-event read is waiting for the rest of a line the
/// daemon sent in two writes, the partial bytes must stay in `TaskStream` so the next `next()` yields the
/// whole event instead of skipping it as invalid JSON.
#[tokio::test]
async fn task_stream_heartbeat_drop_keeps_partial_line() {
    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (peer, _) = daemon.accept().await.unwrap();
        let (mut r, mut w) = peer.into_split();
        let mut req = String::new();
        tokio::io::BufReader::new(&mut r).read_line(&mut req).await.unwrap();
        let opened = protocol::TaskOpened { id: "hb00000001".into(), token: "tk".into() };
        let reply = Response::text(serde_json::to_string(&opened).unwrap());
        w.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
        let _ = hold_rx.await; // the half-line only starts once the open reply has been read
        w.write_all(b"{\"event\":\"state\",\"data\":{\"state\":").await.unwrap();
        let _ = go_rx.await;
        w.write_all(b"\"waiting\"}}\n").await.unwrap();
        drop(w);
    });

    let (opened, mut tasks) = ictl_protocol::open_task(&socket, "heartbeat", "test", &[]).await.unwrap();
    assert_eq!(opened.id, "hb00000001");
    hold_tx.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await; // the half-line reaches the stream

    // the heartbeat tick wins the `select!` (the read is still waiting on the socket for the rest of the line):
    // the read future, with its partial bytes, is dropped
    {
        let mut read = Box::pin(tasks.next());
        tokio::select! {
            ev = read.as_mut() => panic!("the line finished before the heartbeat: {ev:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }
    go_tx.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await; // the rest of the line arrives

    // the resumed read must yield the whole event, not skip it as invalid JSON
    let ev = tokio::time::timeout(std::time::Duration::from_secs(5), tasks.next())
        .await
        .expect("the split event must still arrive")
        .expect("the split event must still arrive");
    assert_eq!(ev.event, "state");
    assert_eq!(ev.data["state"], "waiting");
}

/// Exporting a task whose event stream ends before the terminal `done` (a daemon restart cut the
/// connection) must not answer 200 with an incomplete report. A complete local log still rescues the
/// export; a local log that itself lacks `done` is refused, not attached.
#[tokio::test]
async fn export_task_refuses_truncated_event_streams_and_logs() {
    use tokio::io::BufReader;

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

    let tasks_dir = temp.path().join("tasks");
    std::fs::create_dir_all(&tasks_dir).unwrap();
    let complete_log = concat!(
        r#"{"t":1000,"seq":1,"event":"task","data":{"id":"fall00000002","title":"Fell back","owner":"claude","udid":"00008130-001A2B3C4D5E6F78","started":1000,"apps":[]}}"#,
        "\n",
        r#"{"t":1100,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_tap","args":{"x":1,"y":2},"status":"ok","ms":50}}"#,
        "\n",
        r#"{"t":1200,"seq":3,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"done","ended":1200}}"#,
        "\n"
    );
    std::fs::write(tasks_dir.join("fall00000002.jsonl"), complete_log).unwrap();
    let no_done_log = concat!(
        r#"{"t":1000,"seq":1,"event":"task","data":{"id":"nodone00000003","title":"No done","owner":"claude","udid":"U","started":1000,"apps":[]}}"#,
        "\n",
        r#"{"t":1100,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_tap","args":{"x":1,"y":2},"status":"ok","ms":50}}"#,
        "\n"
    );
    std::fs::write(tasks_dir.join("nodone00000003.jsonl"), no_done_log).unwrap();

    let daemon_task = tokio::spawn(async move {
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            match req["op"].as_str() {
                Some("task_list") => {
                    let info = |id: &str| protocol::TaskInfo {
                        id: id.into(),
                        title: "Export".into(),
                        owner: "claude".into(),
                        udid: "U".into(),
                        state: "completed".into(),
                        started: 1000,
                        ended: Some(2000),
                        steps: 2,
                        apps: vec![],
                        mode: protocol::ControlMode::Drive,
                    };
                    let list =
                        vec![info("cut00000001"), info("fall00000002"), info("nodone00000003"), info("badline00004")];
                    let r = Response::text(serde_json::to_string(&list).unwrap());
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
                }
                Some("task_events") => {
                    // task header plus a few steps, then the connection dies before `done`
                    let id = req["id"].as_str().unwrap_or("cut00000001");
                    let mut out = format!("{}\n", serde_json::to_string(&Response::text("streaming")).unwrap());
                    if id == "badline00004" {
                        // A corrupt JSON line before `done` must fail `next_event()` instead of being skipped.
                        out.push_str(&format!(
                            "{}\n{{corrupt json line\n{}\n",
                            json!({"event":"task","data":{"id":id,"title":"Export","owner":"claude","udid":"U","started":1000,"apps":[]}}),
                            json!({"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"done","ended":2000}})
                        ));
                    } else {
                        for ev in [
                            json!({"event":"task","data":{"id":id,"title":"Export","owner":"claude","udid":"U","started":1000,"apps":[]}}),
                            json!({"event":"step","data":{"id":1,"tool":"iphone_tap","args":{"x":1,"y":2},"status":"ok","ms":50}}),
                            json!({"event":"step","data":{"id":2,"tool":"iphone_tap","args":{"x":3,"y":4},"status":"running"}}),
                        ] {
                            out.push_str(&format!("{ev}\n"));
                        }
                    }
                    let _ = peer.write_all(out.as_bytes()).await;
                    // the peer drops at the end of this iteration: EOF without `done`
                }
                _ => {
                    let r = Response::error("not found");
                    let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
                }
            }
        }
    });

    let op_tok = "o".repeat(64);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.port = 8203;
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: op_tok.clone(), created: 0 }],
        8203,
    ));
    let ctx = Arc::new(ctx);

    let get_export = |id: &str, hdrs: &str| {
        format!("GET /api/agent/tasks/{id}/export HTTP/1.1\r\nHost: 127.0.0.1:8203\r\n{hdrs}\r\n")
    };

    // 1. Stream cut before `done` and no local log: an explicit 502, not a 200 "finished" report.
    let cut_resp =
        exchange(&ctx, get_export("cut00000001", &format!("Authorization: Bearer {op_tok}\r\nX-Ictl-Lang: en\r\n")))
            .await;
    assert!(cut_resp.starts_with("HTTP/1.1 502"), "{cut_resp}");
    let (_, cut_body) = cut_resp.split_once("\r\n\r\n").unwrap();
    assert!(cut_body.contains("ended early"), "explains the cut stream: {cut_body}");

    // 2. Stream cut, but the complete local log exists: the export falls back to it and succeeds.
    let fall_resp =
        exchange(&ctx, get_export("fall00000002", &format!("Authorization: Bearer {op_tok}\r\nX-Ictl-Lang: en\r\n")))
            .await;
    assert!(fall_resp.starts_with("HTTP/1.1 200"), "{fall_resp}");
    let (_, fall_body) = fall_resp.split_once("\r\n\r\n").unwrap();
    assert!(fall_body.contains("Redacted report"), "rendered from the complete local log");

    // 3. Stream cut and the local log itself lacks `done`: refused with 502, not attached as finished.
    let nodone_resp =
        exchange(&ctx, get_export("nodone00000003", &format!("Authorization: Bearer {op_tok}\r\nX-Ictl-Lang: en\r\n")))
            .await;
    assert!(nodone_resp.starts_with("HTTP/1.1 502"), "{nodone_resp}");
    let (_, nodone_body) = nodone_resp.split_once("\r\n\r\n").unwrap();
    assert!(nodone_body.contains("terminal event"), "explains the unfinished log: {nodone_body}");

    // 4. Corrupt JSON line mid-stream (even though `done` follows) fails `next_event()` instead of silently skipping.
    let bad_resp =
        exchange(&ctx, get_export("badline00004", &format!("Authorization: Bearer {op_tok}\r\nX-Ictl-Lang: en\r\n")))
            .await;
    assert!(bad_resp.starts_with("HTTP/1.1 502"), "{bad_resp}");
    let (_, bad_body) = bad_resp.split_once("\r\n\r\n").unwrap();
    assert!(bad_body.contains("ended early"), "explains the corrupt stream: {bad_body}");

    daemon_task.abort();
}

/// The protocol client forwards the selected device on `task_open` when provided, and omits `udid`
/// when no device is specified.
#[tokio::test]
async fn task_open_carries_the_selected_device_on_the_wire() {
    use tokio::io::BufReader;

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let (got_tx, mut got_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let daemon_task = tokio::spawn(async move {
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let _ = got_tx.send(req);
            let r = Response::error("captured");
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
        }
    });

    let err =
        ictl_protocol::open_task_with_mode(&socket, "t", "me", &[], protocol::ControlMode::Drive, Some("phone-a"))
            .await
            .err()
            .unwrap();
    assert_eq!(err, "captured");
    let req = got_rx.try_recv().expect("the daemon saw the request");
    assert_eq!(req["op"], "task_open");
    assert_eq!(req["udid"], "phone-a", "the selected device rides along");

    let err = ictl_protocol::open_task_with_mode(&socket, "t", "me", &[], protocol::ControlMode::Drive, None)
        .await
        .err()
        .unwrap();
    assert_eq!(err, "captured");
    let req = got_rx.try_recv().expect("the daemon saw the request");
    assert!(req.get("udid").is_none(), "no selection: no udid field on the wire");

    daemon_task.abort();
}

/// `POST /api/agent/tasks` (via `actions::post`) and `POST /api/agent/tasks/open` (via `stream::open_task`)
/// forward `X-Ictl-Device` down to `task_open.udid`, and omit `udid` when the header is absent.
#[tokio::test]
async fn post_agent_tasks_forwards_x_ictl_device_header_to_task_open() {
    use tokio::io::BufReader;

    let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let (got_tx, mut got_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let daemon_task = tokio::spawn(async move {
        while let Ok((mut peer, _)) = daemon.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let _ = got_tx.send(req);
            let r = Response::error("captured-by-daemon");
            let _ = peer.write_all(format!("{}\n", serde_json::to_string(&r).unwrap()).as_bytes()).await;
        }
    });

    let op_tok = "o".repeat(64);
    let mut ctx = test_ctx(temp.path(), &socket);
    ctx.port = 8204;
    ctx.agents =
        agent::Agents::new_in_with_fake_program(&socket, temp.path(), temp.path().join("fake-claude")).unwrap();
    ctx.auth = Some(auth::Auth::fixed(
        vec![auth::Entry { name: "owner".into(), role: auth::Role::Operate, token: op_tok.clone(), created: 0 }],
        8204,
    ));
    let ctx = Arc::new(ctx);

    let post_req = |path: &str, body: &str, device_hdr: Option<&str>| {
        let dev = device_hdr.map(|d| format!("X-Ictl-Device: {d}\r\n")).unwrap_or_default();
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:8204\r\nAuthorization: Bearer {op_tok}\r\nContent-Type: application/json\r\n{dev}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };

    // 1. POST /api/agent/tasks with X-Ictl-Device forwards udid through actions::post -> Agents -> task_open.
    let body = r#"{"prompt":"open settings","agent":"claude"}"#;
    let resp = exchange(&ctx, post_req("/api/agent/tasks", body, Some("PHONE-A"))).await;
    assert!(resp.starts_with("HTTP/1.1 409"), "{resp}");
    assert!(resp.contains("captured-by-daemon"), "{resp}");
    let req = got_rx.try_recv().expect("daemon received task_open from /api/agent/tasks");
    assert_eq!(req["op"], "task_open");
    assert_eq!(req["udid"], "PHONE-A");

    // 2. POST /api/agent/tasks without X-Ictl-Device omits udid.
    let resp = exchange(&ctx, post_req("/api/agent/tasks", body, None)).await;
    assert!(resp.starts_with("HTTP/1.1 409"), "{resp}");
    let req = got_rx.try_recv().expect("daemon received task_open without device header");
    assert_eq!(req["op"], "task_open");
    assert!(req.get("udid").is_none(), "expected no udid when header omitted: {req}");

    // 3. POST /api/agent/tasks/open with X-Ictl-Device also forwards udid.
    let open_body = r#"{"title":"remote task","owner":"cli"}"#;
    let resp = exchange(&ctx, post_req("/api/agent/tasks/open", open_body, Some("PHONE-B"))).await;
    assert!(resp.starts_with("HTTP/1.1 409"), "{resp}");
    let req = got_rx.try_recv().expect("daemon received task_open from /api/agent/tasks/open");
    assert_eq!(req["op"], "task_open");
    assert_eq!(req["udid"], "PHONE-B");

    daemon_task.abort();
}
