//! Device attach/detach event streams via usbmuxd's `Listen` protocol.
//!
//! Connects via [`crate::usbmuxd_addr`] (honoring `USBMUXD_SOCKET_ADDRESS`), bounds the
//! connect + `Listen` handshake by [`crate::QUERY`], and then reads events indefinitely without a
//! short read timeout.

use std::future::{Future, poll_fn};
use std::time::Duration;

use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdListenEvent};
use tokio::time::Instant;

use crate::{DeviceError, Endpoint, QUERY, Result};

/// A USB or Wi-Fi attachment on usbmuxd's Listen connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxEvent {
    Attached(Endpoint),
    Detached(u64),
}

/// Connects to the configured usbmuxd ([`crate::usbmuxd_addr`]), completes the `Listen` handshake
/// within the standard query timeout (15 s), invokes `on_connected`, and then delivers USB and
/// network attach/detach events to `on_event` until the stream closes or errors.
pub async fn watch_endpoints(on_connected: impl FnOnce(), on_event: impl FnMut(MuxEvent)) -> Result<()> {
    watch_endpoints_at(&crate::usbmuxd_addr(), QUERY, on_connected, on_event).await
}

/// Like [`watch_endpoints`], using the specified usbmuxd address and handshake timeout.
pub async fn watch_endpoints_at(
    addr: &UsbmuxdAddr,
    handshake_timeout: Duration,
    on_connected: impl FnOnce(),
    mut on_event: impl FnMut(MuxEvent),
) -> Result<()> {
    listen(addr, handshake_timeout, on_connected, |event| match event {
        UsbmuxdListenEvent::Connected(device) => {
            if let Some(endpoint) = Endpoint::from_mux(device) {
                on_event(MuxEvent::Attached(endpoint));
            }
        }
        UsbmuxdListenEvent::Disconnected(id) => on_event(MuxEvent::Detached(id)),
    })
    .await
}

async fn listen(
    addr: &UsbmuxdAddr,
    handshake_timeout: Duration,
    on_connected: impl FnOnce(),
    mut on_event: impl FnMut(UsbmuxdListenEvent),
) -> Result<()> {
    let deadline = Instant::now() + handshake_timeout;
    // 不用 UsbmuxdConnection::default()：它固定连 /var/run/usbmuxd，不看 USBMUXD_SOCKET_ADDRESS
    let mut mux =
        limit_until(ictl_l10n::text!("连接 usbmuxd", "connect to usbmuxd"), handshake_timeout, deadline, async {
            crate::endpoint::connect_mux(addr, 0).await.map_err(DeviceError::from)
        })
        .await?;
    let mut stream = limit_until(
        ictl_l10n::text!("监听 usbmuxd 设备事件", "listen for usbmuxd device events"),
        handshake_timeout,
        deadline,
        async { mux.listen().await.map_err(DeviceError::from) },
    )
    .await?;
    on_connected();

    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        on_event(item?);
    }
    Ok(())
}

async fn limit_until<T>(
    what: ictl_l10n::Text,
    budget: Duration,
    deadline: Instant,
    f: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout_at(deadline, f).await.map_err(|_| DeviceError::Timeout(what.with_secs(budget.as_secs())))?
}

#[cfg(all(test, unix))]
mod tests {
    use std::net::IpAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    use super::*;
    use crate::Link;

    async fn read_mux_packet(stream: &mut UnixStream) -> (u32, u32, u32, plist::Dictionary) {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).await.unwrap();
        let size = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let message = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let tag = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        let mut body = vec![0u8; (size - 16) as usize];
        stream.read_exact(&mut body).await.unwrap();
        let dict: plist::Dictionary = plist::from_bytes(&body).unwrap();
        (version, message, tag, dict)
    }

    async fn write_mux_plist(stream: &mut UnixStream, tag: u32, dict: &plist::Dictionary) {
        let mut xml = Vec::new();
        plist::to_writer_xml(&mut xml, dict).unwrap();
        let size = (xml.len() + 16) as u32;
        let mut pkt = Vec::with_capacity(size as usize);
        pkt.extend_from_slice(&size.to_le_bytes());
        pkt.extend_from_slice(&1u32.to_le_bytes()); // XML plist protocol version
        pkt.extend_from_slice(&8u32.to_le_bytes()); // plist message type
        pkt.extend_from_slice(&tag.to_le_bytes());
        pkt.extend_from_slice(&xml);
        stream.write_all(&pkt).await.unwrap();
    }

    fn result_plist(number: u64) -> plist::Dictionary {
        let mut d = plist::Dictionary::new();
        d.insert("MessageType".into(), plist::Value::String("Result".into()));
        d.insert("Number".into(), plist::Value::Integer(number.into()));
        d
    }

    fn attached_usb_plist(device_id: u32, udid: &str) -> plist::Dictionary {
        let mut props = plist::Dictionary::new();
        props.insert("ConnectionType".into(), plist::Value::String("USB".into()));
        props.insert("SerialNumber".into(), plist::Value::String(udid.into()));
        let mut d = plist::Dictionary::new();
        d.insert("MessageType".into(), plist::Value::String("Attached".into()));
        d.insert("DeviceID".into(), plist::Value::Integer(u64::from(device_id).into()));
        d.insert("Properties".into(), plist::Value::Dictionary(props));
        d
    }

    fn attached_network_plist(device_id: u32, udid: &str) -> plist::Dictionary {
        // Standard 16-byte sockaddr_in (macOS sin_len=0x10, AF_INET=2, 192.168.1.10)
        let sockaddr = vec![0x10, 0x02, 0x00, 0x00, 192, 168, 1, 10, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut props = plist::Dictionary::new();
        props.insert("ConnectionType".into(), plist::Value::String("Network".into()));
        props.insert("SerialNumber".into(), plist::Value::String(udid.into()));
        props.insert("NetworkAddress".into(), plist::Value::Data(sockaddr));
        let mut d = plist::Dictionary::new();
        d.insert("MessageType".into(), plist::Value::String("Attached".into()));
        d.insert("DeviceID".into(), plist::Value::Integer(u64::from(device_id).into()));
        d.insert("Properties".into(), plist::Value::Dictionary(props));
        d
    }

    fn detached_plist(device_id: u64) -> plist::Dictionary {
        let mut d = plist::Dictionary::new();
        d.insert("MessageType".into(), plist::Value::String("Detached".into()));
        d.insert("DeviceID".into(), plist::Value::Integer(device_id.into()));
        d
    }

    #[tokio::test]
    async fn watch_endpoints_at_streams_usb_and_network_over_usbmuxd_plist_protocol() {
        let dir = ictl_fs::short_temp_dir("mw");
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let (version, message, tag, req) = read_mux_packet(&mut conn).await;
            assert_eq!((version, message), (1, 8));
            assert_eq!(req.get("MessageType").and_then(|v| v.as_string()), Some("Listen"));
            write_mux_plist(&mut conn, tag, &result_plist(0)).await;
            write_mux_plist(&mut conn, 0, &attached_usb_plist(1, "UDID-USB-1")).await;
            write_mux_plist(&mut conn, 0, &attached_network_plist(2, "UDID-WIFI-2")).await;
            write_mux_plist(&mut conn, 0, &detached_plist(2)).await;
            write_mux_plist(&mut conn, 0, &detached_plist(99)).await;
            write_mux_plist(&mut conn, 0, &detached_plist(1)).await;
            drop(conn);
        });

        let addr = UsbmuxdAddr::UnixSocket(sock.to_string_lossy().into_owned());
        let connected = Arc::new(AtomicUsize::new(0));
        let connected_ref = connected.clone();
        let mut events = Vec::new();
        let res = watch_endpoints_at(
            &addr,
            Duration::from_secs(5),
            move || {
                connected_ref.fetch_add(1, Ordering::Relaxed);
            },
            |ev| events.push(ev),
        )
        .await;

        // EOF from the peer ends the stream with a socket error (or Ok if upstream ever yields None).
        assert!(
            matches!(res, Ok(()) | Err(DeviceError::Idevice(_))),
            "expected clean stream end or socket error on EOF, got {res:?}"
        );
        assert_eq!(connected.load(Ordering::Relaxed), 1);
        assert_eq!(events.len(), 5, "{events:?}");
        match &events[0] {
            MuxEvent::Attached(ep) => {
                assert_eq!(ep.udid, "UDID-USB-1");
                assert_eq!(ep.link, Link::Usb);
            }
            other => panic!("expected USB attach, got {other:?}"),
        }
        match &events[1] {
            MuxEvent::Attached(ep) => {
                assert_eq!(ep.udid, "UDID-WIFI-2");
                assert_eq!(ep.link, Link::Wifi);
                assert_eq!(ep.network_address.map(|a| a.ip()), Some(IpAddr::from([192, 168, 1, 10])));
            }
            other => panic!("expected Wi-Fi attach, got {other:?}"),
        }
        assert_eq!(events[2], MuxEvent::Detached(2));
        assert_eq!(events[3], MuxEvent::Detached(99));
        assert_eq!(events[4], MuxEvent::Detached(1));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn watch_endpoints_at_times_out_when_handshake_stalls() {
        let dir = ictl_fs::short_temp_dir("ms");
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_conn, _) = listener.accept().await.unwrap();
            let _ = hold_rx.await;
        });

        let addr = UsbmuxdAddr::UnixSocket(sock.to_string_lossy().into_owned());
        let mut connected = false;
        let err = watch_endpoints_at(&addr, Duration::from_millis(150), || connected = true, |_| {})
            .await
            .expect_err("stalled Listen handshake must time out");

        assert!(!connected);
        assert!(matches!(err, DeviceError::Timeout(_)), "expected Timeout, got {err:?}");
        let _ = hold_tx.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn watch_endpoints_at_errors_when_listen_rejected() {
        let dir = ictl_fs::short_temp_dir("mr");
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let (_, _, tag, _) = read_mux_packet(&mut conn).await;
            write_mux_plist(&mut conn, tag, &result_plist(2)).await;
        });

        let addr = UsbmuxdAddr::UnixSocket(sock.to_string_lossy().into_owned());
        let mut connected = false;
        let err = watch_endpoints_at(&addr, Duration::from_secs(5), || connected = true, |_| {})
            .await
            .expect_err("non-zero Listen Result must error");

        assert!(!connected);
        assert!(matches!(err, DeviceError::Idevice(_)), "expected Idevice error, got {err:?}");
        server.await.unwrap();
    }
}
