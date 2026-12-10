//! WDA's MJPEG picture for the control page ([`crate::protocol::Request::MjpegStream`], iOS 17–26).
//!
//! The viewer uses the route published when the controlled phone's WDA became ready. Switching the phone,
//! link or WDA session ends any relay on the previous route, even when its socket is still usable.
//! Opening a stream takes no device lock, so rendering can continue during a long command.

use std::time::Duration;

use ictl_wda::http::DeviceTransport;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::watch;

use crate::core::Daemon;
use crate::protocol::Response;

/// Connecting to WDA's port and sending the request, at most
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// Read buffer size for the offloaded MJPEG relay worker (covers a full 60 fps JPEG frame in one copy)
const RELAY_BUF_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub(crate) struct PublishedRoute {
    pub udid: String,
    pub transport: DeviceTransport,
    pub usb_mux_generation: Option<u64>,
}

impl Daemon {
    pub(crate) fn mux_generation(&self) -> u64 {
        *self.mux_session.borrow()
    }

    pub(crate) fn usb_route_invalidated(&self, g: &crate::core::Inner) -> bool {
        g.conn.device.as_ref().is_some_and(|d| d.link() == ictl_device::Link::Usb)
            && g.conn.usb_mux_generation != self.mux_generation()
    }
}

/// Serves one [`crate::protocol::Request::MjpegStream`] connection until either side closes it
pub(crate) async fn stream(
    d: &Daemon,
    reader: BufReader<OwnedReadHalf>,
    mut w: OwnedWriteHalf,
    expect_udid: Option<String>,
) {
    let pass = match d.gate.admit(None) {
        Ok(pass) => pass,
        Err(e) => return answer(&mut w, Response::error(e)).await,
    };
    let mut routes = d.mjpeg_route.subscribe();
    let mut mux = d.mux_session.subscribe();
    let route = match selected(d, expect_udid.as_deref(), &mut routes) {
        Ok(t) => t,
        Err(e) => return answer(&mut w, Response::error(e)).await,
    };
    let until = async {
        tokio::select! {
            _ = routes.changed() => {}
            () = pass.revoked() => {}
            () = d.controlled_changes_from(&route.udid) => {}
            _ = mux.wait_for(|current| Some(*current) != route.usb_mux_generation), if route.usb_mux_generation.is_some() => {}
        }
    };
    tokio::pin!(until);
    let phone = tokio::select! {
        biased;
        () = &mut until => return answer(&mut w, Response::error(route_changed())).await,
        opened = tokio::time::timeout(OPEN_TIMEOUT, open(&route.transport)) => match opened {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return answer(&mut w, Response::error(e.to_string())).await,
            Err(_) => {
                let e = ictl_l10n::tr!("连接 WDA 的画面端口超时", "Connecting to WDA's picture port timed out");
                return answer(&mut w, Response::error(e)).await;
            }
        },
    };
    let mut line = serde_json::to_string(&Response::text("streaming")).unwrap_or_default();
    line.push('\n');
    if w.write_all(line.as_bytes()).await.is_err() {
        return;
    }
    relay(phone, reader, w, until).await;
}

async fn answer(w: &mut OwnedWriteHalf, r: Response) {
    let mut line = serde_json::to_string(&r).unwrap_or_default();
    line.push('\n');
    let _ = w.write_all(line.as_bytes()).await;
}

fn route_changed() -> &'static str {
    ictl_l10n::tr!("正在控制的设备或连接变了", "The controlled device or connection changed")
}

fn selected(
    d: &Daemon,
    expect_udid: Option<&str>,
    routes: &mut watch::Receiver<Option<PublishedRoute>>,
) -> Result<PublishedRoute, String> {
    let udid = d.controlled_udid().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
    if expect_udid.is_some_and(|u| !u.eq_ignore_ascii_case(&udid)) {
        return Err(route_changed().into());
    }
    let current = routes.borrow_and_update();
    let route = current.as_ref().ok_or(ictl_l10n::tr!("WDA 还未就绪", "WDA is not ready"))?;
    if !udid.eq_ignore_ascii_case(&route.udid)
        || route.usb_mux_generation.is_some_and(|generation| generation != d.mux_generation())
    {
        return Err(route_changed().into());
    }
    Ok(route.clone())
}

async fn open(transport: &DeviceTransport) -> std::io::Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    let mut phone = transport.connect_port(ictl_wda::MJPEG_PORT).await?;
    phone.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await?;
    phone.flush().await?;
    Ok(phone)
}

/// Passes what the phone sends to the client on a worker task (`tokio::spawn`, 256 KiB `copy_buf`) so 60 fps MJPEG
/// byte copies never tie up the daemon's single-threaded `LocalSet`. The client sends nothing after its request:
/// end of input from it means it went away (a still screen would otherwise never show that, nothing being written).
async fn relay(
    phone: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    mut client_r: impl AsyncRead + Unpin + Send + 'static,
    mut client_w: impl AsyncWrite + Unpin + Send + 'static,
    until: impl Future<Output = ()>,
) {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    // Cancellation invariant: if the outer `relay` future is cancelled (e.g. `conns.abort_all()` during shutdown),
    // dropping `stop_tx` resolves `stop_rx` in the worker's `biased; select!` so the worker exits immediately.
    let mut worker = tokio::spawn(async move {
        let (from_phone, _to_phone) = tokio::io::split(phone);
        let mut buffered = BufReader::with_capacity(RELAY_BUF_BYTES, from_phone);
        tokio::select! {
            biased;
            _ = stop_rx => {}
            _ = tokio::io::copy_buf(&mut buffered, &mut client_w) => {}
            _ = async {
                let mut b = [0u8; 64];
                while matches!(client_r.read(&mut b).await, Ok(n) if n > 0) {}
            } => {}
        }
    });
    tokio::select! {
        biased;
        () = until => {
            let _ = stop_tx.send(());
            let _ = (&mut worker).await;
        }
        _ = &mut worker => {}
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    use super::*;

    struct DropTrackIo<T> {
        inner: T,
        dropped: Arc<AtomicBool>,
    }

    impl<T> Drop for DropTrackIo<T> {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl<T: AsyncRead + Unpin> AsyncRead for DropTrackIo<T> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for DropTrackIo<T> {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// The phone's bytes reach the client as they are; the client going away closes the phone's side, also on a
    /// still screen (nothing to write that would fail)
    #[tokio::test]
    async fn the_phone_s_bytes_pass_through_until_the_page_goes() {
        let (mut phone, phone_end) = tokio::io::duplex(1024);
        let (client, mut page) = tokio::io::duplex(1024);
        let (client_r, client_w) = tokio::io::split(client);
        let relayed = tokio::spawn(relay(phone_end, client_r, client_w, std::future::pending()));
        let part = b"HTTP/1.1 200 OK\r\n\r\n--wda\r\nContent-Length: 4\r\n\r\n\xff\xd8\xff\xd9\r\n";
        phone.write_all(part).await.unwrap();
        let mut got = vec![0u8; part.len()];
        page.read_exact(&mut got).await.unwrap();
        assert_eq!(got, part);
        drop(page);
        tokio::time::timeout(Duration::from_secs(2), relayed).await.expect("ends with the page").unwrap();
        assert_eq!(phone.read(&mut [0]).await.unwrap(), 0, "the phone's side is closed");
    }

    #[tokio::test]
    async fn a_route_change_ends_a_still_stream_for_the_same_device() {
        let (mut phone, phone_end) = tokio::io::duplex(64);
        let (client, mut page) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(client);
        let (route, mut observed) = watch::channel(1);
        let stream = tokio::spawn(async move {
            relay(phone_end, reader, writer, async {
                let _ = observed.changed().await;
            })
            .await
        });
        route.send_replace(2);
        tokio::time::timeout(Duration::from_secs(1), stream).await.unwrap().unwrap();
        assert_eq!(page.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(phone.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn relay_copies_large_payload_and_cancels_even_when_writer_is_stalled() {
        // 1. Multi-frame payload larger than RELAY_BUF_BYTES transfers intact.
        let payload: Vec<u8> = (0..(RELAY_BUF_BYTES + 17_321)).map(|i| (i % 251) as u8).collect();
        let (mut phone, phone_end) = tokio::io::duplex(64 * 1024);
        let (client, mut page) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let relayed = tokio::spawn(relay(phone_end, client_r, client_w, std::future::pending()));
        let expected = payload.clone();
        let writer = tokio::spawn(async move {
            phone.write_all(&payload).await.unwrap();
            phone.shutdown().await.unwrap();
        });
        let mut got = Vec::new();
        page.read_to_end(&mut got).await.unwrap();
        writer.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), relayed).await.unwrap().unwrap();
        assert_eq!(got, expected);

        // 2. When the client stops reading and fills the write buffer, `until` must await the spawned worker and
        // drop the phone stream BEFORE `relay` returns (no `.await` between return and assertion under current-thread
        // tokio, so omitting `(&mut worker).await` fails deterministically).
        let (mut phone, phone_end) = tokio::io::duplex(64);
        let dropped = Arc::new(AtomicBool::new(false));
        let tracked = DropTrackIo { inner: phone_end, dropped: dropped.clone() };
        let (client, _stalled_page) = tokio::io::duplex(64);
        let (client_r, client_w) = tokio::io::split(client);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let feeder = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(50), phone.write_all(&vec![0xAA; 1024])).await;
            let _ = stop_tx.send(());
            phone
        });
        tokio::time::timeout(
            Duration::from_secs(1),
            relay(tracked, client_r, client_w, async move {
                let _ = stop_rx.await;
            }),
        )
        .await
        .expect("until cancels stalled copy_buf immediately");
        assert!(
            dropped.load(Ordering::SeqCst),
            "relay must await its worker and drop the phone stream before returning"
        );
        let mut phone = feeder.await.unwrap();
        assert_eq!(phone.read(&mut [0]).await.unwrap(), 0, "phone socket closed after cancel");
    }

    /// The daemon switching to another device ends the relay (the page asks again, for the new one)
    #[tokio::test]
    async fn a_switch_to_another_device_ends_the_stream() {
        let (d, dir) = crate::core::tests::test_daemon("mjpeg-switch");
        d.fake_controlled("phone");
        let (_phone, phone_end) = tokio::io::duplex(1024);
        let (client, _page) = tokio::io::duplex(1024);
        let (client_r, client_w) = tokio::io::split(client);
        let relayed = relay(phone_end, client_r, client_w, d.controlled_changes_from("phone"));
        tokio::pin!(relayed);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut relayed).await.is_err(), "same device: goes on");
        d.fake_controlled("tablet");
        tokio::time::timeout(Duration::from_secs(1), relayed).await.expect("ended by the switch");
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    #[tokio::test]
    async fn a_mux_restart_rejects_the_previous_usb_route_despite_the_same_udid_and_number() {
        let (d, dir) = crate::core::tests::test_daemon("mjpeg-mux-restart");
        let usb = ictl_device::Device::from_usb(&ictl_device::UsbDevice { udid: "phone".into(), device_id: 4 });
        d.fake_controlled("phone");
        let route = PublishedRoute {
            udid: usb.udid.clone(),
            transport: DeviceTransport::new(usb.usb_provider().unwrap(), ictl_wda::runner::WDA_PORT),
            usb_mux_generation: Some(d.mux_generation()),
        };
        d.mjpeg_route.send_replace(Some(route));
        let mut routes = d.mjpeg_route.subscribe();
        assert!(selected(&d, Some("PHONE"), &mut routes).is_ok());
        d.mux_session.send_modify(|generation| *generation += 1);
        assert!(selected(&d, Some("PHONE"), &mut routes).is_err());
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }

    /// Asked for a device the daemon doesn't control (the page hasn't noticed a switch): refused, nothing opened
    #[tokio::test]
    async fn another_device_than_the_controlled_one_is_refused() {
        let (d, dir) = crate::core::tests::test_daemon("mjpeg-other");
        let mut routes = d.mjpeg_route.subscribe();
        let e = selected(&d, Some("phone"), &mut routes).err().unwrap();
        assert!(e.contains("not connected") || e.contains("未连接"), "{e}");
        d.fake_controlled("phone");
        let e = selected(&d, Some("tablet"), &mut routes).err().unwrap();
        assert!(e.contains("changed") || e.contains("变了"), "{e}");
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }
}
