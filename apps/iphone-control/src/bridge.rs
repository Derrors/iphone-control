//! `iphone-control wda-bridge`: loopback TCP bridge to WebDriverAgent on port 8100, with Host checks.

use std::path::Path;
use std::time::Duration;

use anyhow::bail;

use crate::client::{snapshot, target_from_snapshot};

/// 显式开启：127.0.0.1:port → 手机上的 WDA 8100。只绑本机回环地址。
/// 本机的其他用户、浏览器里的网页都能访问到，而 WDA 没有认证。
/// 浏览器那条路（DNS rebinding）靠检查 Host 头挡住；本机其他用户挡不住，用完就停。
pub(crate) async fn wda_bridge(socket: &Path, data_dir: &Path, port: u16) -> anyhow::Result<()> {
    // 和守护进程控制同一台（WDA 只在那台上跑着）
    let snap = snapshot(socket).await.ok();
    let target = target_from_snapshot(snap.as_ref(), data_dir, None).await?;
    if snap.is_some_and(|s| {
        s.link == Some(ictl_device::Link::Wifi)
            && s.device.as_ref().is_some_and(|d| d.udid.eq_ignore_ascii_case(&target.udid))
    }) {
        bail!("{}", ictl_l10n::tr!("wda-bridge 需要 USB 连接", "wda-bridge requires a USB connection"));
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "{}",
        ictl_l10n::trf!(
            "WDA 桥接 127.0.0.1:{port} → 手机 {} 的 8100 端口（Ctrl-C 停止）",
            "WDA bridge 127.0.0.1:{port} → port 8100 on phone {} (Ctrl-C to stop)",
            target.udid
        )
    );
    println!(
        "{}",
        ictl_l10n::tr!(
            "注意：本机所有用户都能经这个端口控制手机（WDA 没有认证），用完就停掉。",
            "Note: every user on this machine can control the phone through this port (WDA has no authentication); stop it when you're done."
        )
    );
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (client, _) = listener.accept().await?;
        // 连接太多就不接新的（见 MAX_CONNECTIONS）
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let (socket, udid) = (socket.to_owned(), target.udid.clone());
        tokio::spawn(async move {
            if let Err(e) = bridge_conn(client, &socket, &udid).await {
                tracing::warn!("{}", ictl_l10n::log_trf!("桥接连接出错：{e}", "Bridge connection error: {e}"));
            }
            drop(slot);
        });
    }
}

/// 先读到第一个请求的头部，Host 必须是本机回环地址才转发：恶意网页借 DNS rebinding 发到 127.0.0.1 的请求，
/// Host 头是它自己的域名。转发经守护进程（`Request::WdaForward`）：控制这台设备的实例开这条连接，任务进行中、
/// 切换设备时它会拒绝或结束（docs/dev/multi-instance-plan.md 4.5），本命令不自己连手机
async fn bridge_conn(mut client: tokio::net::TcpStream, socket: &Path, udid: &str) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let (head, body) = read_head(&mut client).await?;
    match check_host_header(&head) {
        HostCheck::Loopback => {}
        HostCheck::BadRequest => {
            client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            return Ok(());
        }
        HostCheck::Forbidden => {
            client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            return Ok(());
        }
    }
    let mut remote = match ictl_daemon::protocol::open_wda_forward(socket, udid).await? {
        Ok(r) => r,
        Err(why) => {
            let body = format!("{why}\n");
            let head = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            client.write_all(head.as_bytes()).await?;
            client.write_all(body.as_bytes()).await?;
            anyhow::bail!("{why}");
        }
    };
    remote.write_all(&head).await?;
    remote.write_all(&body).await?;
    tokio::io::copy_bidirectional(&mut client, &mut remote).await?;
    Ok(())
}

/// 本机端口（`wda-bridge`、`viewer`）同时接的连接数上限，满了新连接直接断开（比如开了太多标签页）
const MAX_CONNECTIONS: usize = 32;
const MAX_HEAD: usize = 16 * 1024;
/// 客户端发请求头、请求体时单次读的等待上限：连上不发的连接不能一直占着名额
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// 整个请求头（以及 TLS 握手）的时限：每隔几秒发一个字节的连接也不能一直占着名额
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// 读到请求头结束；返回头部和跟着一起到的那部分请求体
async fn read_head(client: &mut (impl tokio::io::AsyncRead + Unpin)) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    read_head_from(client, Vec::new()).await
}

/// [`read_head`] for the next request on a connection kept open: `data` is what already came of it
async fn read_head_from(
    client: &mut (impl tokio::io::AsyncRead + Unpin),
    data: Vec<u8>,
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let read = async {
        let mut data = data;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let body = data.split_off(i + 4);
                return Ok((data, body));
            }
            if data.len() > MAX_HEAD {
                bail!("{}", ictl_l10n::tr!("请求头太长", "request headers too long"));
            }
            let n = tokio::time::timeout(READ_TIMEOUT, client.read(&mut buf)).await??;
            if n == 0 {
                bail!("{}", ictl_l10n::tr!("连接已关闭", "connection closed"));
            }
            data.extend_from_slice(&buf[..n]);
        }
    };
    tokio::time::timeout(HEAD_TIMEOUT, read)
        .await
        .map_err(|_| anyhow::anyhow!("{}", ictl_l10n::tr!("请求头没有按时发完", "request headers took too long")))?
}

/// Classification of the HTTP `Host` header for `wda-bridge` (RFC 9112 §3.2, aligned with `ictl-viewer/src/head.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostCheck {
    /// Exactly one well-formed loopback `Host` header (`localhost`, `127.0.0.1`, or `[::1]`, with optional valid port).
    Loopback,
    /// Exactly one well-formed `Host` header pointing to a non-loopback host (`403 Forbidden`).
    Forbidden,
    /// Missing, duplicate, or syntactically malformed request headers / `Host` value (`400 Bad Request`).
    BadRequest,
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn clean_head(head: &[u8]) -> bool {
    let mut i = 0;
    while i < head.len() {
        match head[i] {
            b'\r' if head.get(i + 1) == Some(&b'\n') => i += 2,
            b'\t' => i += 1,
            b if b < 0x20 || b == 0x7f => return false,
            _ => i += 1,
        }
    }
    true
}

/// Validates HTTP request headers and classifies the `Host` header per RFC 9112 §3.2:
/// missing, duplicate, or malformed headers / `Host` values yield [`HostCheck::BadRequest`] (`400`),
/// a single well-formed non-loopback `Host` yields [`HostCheck::Forbidden`] (`403`),
/// and a single well-formed loopback `Host` (`localhost` / `127.0.0.1` / `[::1]`) yields [`HostCheck::Loopback`].
fn check_host_header(head: &[u8]) -> HostCheck {
    if !clean_head(head) {
        return HostCheck::BadRequest;
    }
    let Ok(text) = std::str::from_utf8(head) else {
        return HostCheck::BadRequest;
    };
    let mut lines = text.trim_end_matches("\r\n").split("\r\n");
    if lines.next().is_none_or(str::is_empty) {
        return HostCheck::BadRequest;
    }
    let mut host_value: Option<&str> = None;
    let mut hosts = 0usize;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else {
            return HostCheck::BadRequest;
        };
        if k.is_empty() || !k.bytes().all(is_tchar) {
            return HostCheck::BadRequest;
        }
        if k.eq_ignore_ascii_case("host") {
            hosts += 1;
            if hosts > 1 {
                return HostCheck::BadRequest;
            }
            host_value = Some(v.trim());
        }
    }
    let Some(val) = host_value else {
        return HostCheck::BadRequest;
    };
    if val.is_empty() || val.bytes().any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'@' | b'?' | b'#' | b'\\')) {
        return HostCheck::BadRequest;
    }
    let name = if let Some(rest) = val.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return HostCheck::BadRequest;
        };
        if addr.is_empty() {
            return HostCheck::BadRequest;
        }
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return HostCheck::BadRequest;
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
                return HostCheck::BadRequest;
            }
        }
        format!("[{}]", addr.to_ascii_lowercase())
    } else {
        if val.contains(['[', ']']) {
            return HostCheck::BadRequest;
        }
        let host_part = match val.split_once(':') {
            Some((h, port)) => {
                if h.is_empty()
                    || port.is_empty()
                    || !port.bytes().all(|b| b.is_ascii_digit())
                    || port.parse::<u16>().is_err()
                {
                    return HostCheck::BadRequest;
                }
                h
            }
            None => val,
        };
        host_part.to_ascii_lowercase()
    };
    if matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        HostCheck::Loopback
    } else {
        HostCheck::Forbidden
    }
}

#[cfg(test)]
mod tests {
    use super::{HostCheck, bridge_conn, check_host_header};
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn bridge_only_accepts_loopback_host() {
        assert_eq!(check_host_header(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1:8100\r\n\r\n"), HostCheck::Loopback);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n"), HostCheck::Loopback);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: [::1]:8100\r\n\r\n"), HostCheck::Loopback);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: [::1]\r\n\r\n"), HostCheck::Loopback);

        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: evil.example:8100\r\n\r\n"), HostCheck::Forbidden);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: localhost.evil.example\r\n\r\n"), HostCheck::Forbidden);

        // Missing, duplicate, or malformed Host headers must be rejected with 400 Bad Request (RFC 9112 §3.2).
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(
            check_host_header(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8100\r\nHost: 127.0.0.1:8100\r\n\r\n"),
            HostCheck::BadRequest
        );
        assert_eq!(
            check_host_header(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8100\r\nHost: evil.example\r\n\r\n"),
            HostCheck::BadRequest
        );
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: \r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:notaport\r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:99999\r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: [::1\r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost : 127.0.0.1\r\n\r\n"), HostCheck::BadRequest);
        assert_eq!(check_host_header(b"GET / HTTP/1.1\r\nHost: 127.0.0.1/path\r\n\r\n"), HostCheck::BadRequest);
    }

    #[tokio::test]
    async fn bridge_conn_returns_400_for_duplicate_or_missing_host_and_403_for_non_loopback() {
        async fn send_request(raw: &[u8]) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                bridge_conn(stream, Path::new("/nonexistent/ctl.sock"), "PHONE").await.unwrap();
            });
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client.write_all(raw).await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            srv.await.unwrap();
            String::from_utf8_lossy(&reply).into_owned()
        }

        let dup = send_request(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1:8100\r\nHost: evil.example\r\n\r\n").await;
        assert!(dup.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{dup}");

        let missing = send_request(b"GET /status HTTP/1.1\r\n\r\n").await;
        assert!(missing.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{missing}");

        let malformed = send_request(b"GET /status HTTP/1.1\r\nHost: [::1]:abc\r\n\r\n").await;
        assert!(malformed.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{malformed}");

        let forbidden = send_request(b"GET /status HTTP/1.1\r\nHost: evil.example:8100\r\n\r\n").await;
        assert!(forbidden.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{forbidden}");
    }
}
