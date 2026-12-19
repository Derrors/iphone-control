//! `wda-bridge` through the daemon (docs/dev/multi-instance-plan.md 4.5): each connection to WDA's port is relayed by
//! the instance that controls the device ([`crate::protocol::Request::WdaForward`]), never opened by the CLI itself.
//!
//! A forward is refused while a task is active (a task's scope and its pause can't be kept by a bridge), and opening
//! a task ends every forward first and waits for them to close ([`Forwards::end_all`]); both under the selection
//! latch, so neither comes in between the other's check and its start. A forward holds an admission pass: switching
//! devices or replacing the WDA session ends it. Raw WDA forwarding is available only over USB.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ictl_protocol::ipc::{OwnedReadHalf, OwnedWriteHalf};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

use crate::core::Daemon;
use crate::protocol::Response;

/// How long opening a task waits for the forwards to close
const END_WAIT: Duration = Duration::from_secs(5);

/// The forwards open now
#[derive(Debug)]
pub(crate) struct Forwards {
    open: AtomicUsize,
    closed: tokio::sync::Notify,
    /// Moved on to end them all
    end: tokio::sync::watch::Sender<u64>,
}

impl Default for Forwards {
    fn default() -> Self {
        Self { open: AtomicUsize::new(0), closed: tokio::sync::Notify::new(), end: tokio::sync::watch::channel(0).0 }
    }
}

/// One open forward, counted until dropped
struct Open(Arc<Forwards>, u64);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
        self.0.closed.notify_waiters();
    }
}

impl Forwards {
    fn open(self: &Arc<Self>) -> Open {
        self.open.fetch_add(1, Ordering::SeqCst);
        Open(self.clone(), *self.end.borrow())
    }

    /// Ends every forward and waits (a bounded time) for them to close. With the selection latch held. `false`: some
    /// are still open (a task isn't opened then)
    pub(crate) async fn end_all(&self) -> bool {
        self.end.send_modify(|e| *e += 1);
        let deadline = tokio::time::Instant::now() + END_WAIT;
        loop {
            let closed = self.closed.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if self.open.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, closed).await.is_err() {
                return self.open.load(Ordering::SeqCst) == 0;
            }
        }
    }

    async fn ended(&self, from: u64) {
        let _ = self.end.subscribe().wait_for(|e| *e != from).await;
    }
}

impl Daemon {
    /// Serves one [`crate::protocol::Request::WdaForward`] connection until either side closes it
    pub(crate) async fn wda_forward(&self, mut reader: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf, udid: &str) {
        let mut route = self.mjpeg_route.subscribe();
        let opened = tokio::select! {
            biased;
            _ = route.changed() => Err(crate::admission::switching()),
            opened = self.open_forward(udid) => opened,
        };
        let (phone, pass, open) = match opened {
            Ok(o) => o,
            Err(e) => {
                let mut line = serde_json::to_string(&Response::error(e)).unwrap_or_default();
                line.push('\n');
                let _ = w.write_all(line.as_bytes()).await;
                return;
            }
        };
        let mut line = serde_json::to_string(&Response::text("streaming")).unwrap_or_default();
        line.push('\n');
        if w.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        let (mut from_phone, mut to_phone) = tokio::io::split(phone);
        let forwards = self.forwards.clone();
        tokio::select! {
            biased;
            _ = route.changed() => {}
            () = pass.revoked() => {}
            () = forwards.ended(open.1) => {}
            _ = tokio::io::copy(&mut from_phone, &mut w) => {}
            _ = async {
                let mut b = [0u8; 16 * 1024];
                while let Ok(n) = reader.read(&mut b).await {
                    if n == 0 || to_phone.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                }
            } => {}
        }
        drop(open);
    }

    async fn open_forward(
        &self,
        udid: &str,
    ) -> Result<(impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin, crate::admission::Pass, Open), String> {
        let lock = self
            .lock_select_inner_if(|| -> Result<(), String> {
                if self.tasks.active().is_some() {
                    return Err(ictl_l10n::tr!(
                        "有任务进行中，不开 WDA 桥接（任务的范围、暂停和接管管不到桥接上的操作）；任务结束后再试",
                        "A task is active, so no WDA bridge is opened (the task's scope, pause and takeover can't reach what goes through a bridge); try again once it ends"
                    )
                    .into());
                }
                Ok(())
            })
            .await?;
        let (device, pass) = {
            let device = lock
                .conn
                .device()
                .cloned()
                .filter(|d| d.udid.eq_ignore_ascii_case(udid) && lock.conn.lease().is_some_and(|l| l.is_for(udid)))
                .ok_or_else(|| {
                    ictl_l10n::trf!("这个实例没有在控制 {udid}", "This instance isn't controlling {udid}")
                })?;
            if lock.waiting() || device.link() != ictl_device::Link::Usb || self.usb_route_invalidated(&lock) {
                return Err(ictl_l10n::tr!(
                    "WDA 桥接仅支持 USB，请用数据线连接并等待 USB 就绪",
                    "The WDA bridge requires USB. Connect the cable and wait for USB to be ready"
                )
                .into());
            }
            (device, self.gate.admit(None)?)
        };
        let latch = lock.release_inner();
        let open = self.forwards.open();
        // Release the selection latch before network/usbmuxd I/O so supervision, switches, and task opens aren't
        // stalled by a slow connect_port; `open` is already counted, so `TaskOpen::end_all` cancels us via `ended()`.
        drop(latch);
        let phone = tokio::select! {
            biased;
            () = pass.revoked() => return Err(crate::admission::switching()),
            () = self.forwards.ended(open.1) => return Err(ictl_l10n::tr!(
                "有任务打开，WDA 桥接已关闭",
                "A task opened, so the WDA bridge was closed"
            )
            .into()),
            result = device.connect_port(ictl_wda::runner::WDA_PORT) => result.map_err(|e| e.to_string())?,
        };
        Ok((phone, pass, open))
    }
}

// against a fake usbmuxd, which takes its Unix socket
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::lease::{self, Claim};
    use ictl_device::{Device, Endpoint, Link, UsbmuxdAddr};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    async fn claim_usb(d: &crate::core::tests::TestDaemon, udid: &str, mux: Option<&std::path::Path>) {
        let mut g = d.inner.lock().await;
        let Claim::Got(lease) = lease::try_claim(&d.cfg.devices_dir(), udid, d.holder(&g)).unwrap() else {
            panic!("the test device should be free");
        };
        d.took(&mut g, lease);
        let ep = Endpoint { udid: udid.into(), device_id: 7, link: Link::Usb, network_address: None };
        let dev = match mux {
            Some(p) => Device::from_endpoint_at(&ep, UsbmuxdAddr::UnixSocket(p.to_string_lossy().into_owned())),
            None => Device::from_endpoint(&ep),
        };
        g.conn.set_device_for_test(Some(dev));
        g.conn.connected = vec![ep];
    }

    /// Reads one usbmuxd plist packet (16-byte LE header + payload) and returns its tag.
    async fn read_mux_tag(stream: &mut tokio::net::UnixStream) -> u32 {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).await.unwrap();
        let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let tag = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        let mut payload = vec![0u8; len.saturating_sub(16)];
        stream.read_exact(&mut payload).await.unwrap();
        tag
    }

    async fn write_mux_xml(stream: &mut tokio::net::UnixStream, tag: u32, xml: &[u8]) {
        let total = (16 + xml.len()) as u32;
        let mut buf = Vec::with_capacity(total as usize);
        buf.extend_from_slice(&total.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // version = 1 (plist)
        buf.extend_from_slice(&8u32.to_le_bytes()); // message = Plist
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(xml);
        stream.write_all(&buf).await.unwrap();
    }

    /// Replies to `ListDevices` with one USB device matching `device_id` and `udid`.
    async fn write_mux_devices(stream: &mut tokio::net::UnixStream, tag: u32, device_id: u32, udid: &str) {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict><key>DeviceList</key><array><dict>\
             <key>DeviceID</key><integer>{device_id}</integer>\
             <key>MessageType</key><string>Attached</string>\
             <key>Properties</key><dict>\
             <key>ConnectionType</key><string>USB</string>\
             <key>DeviceID</key><integer>{device_id}</integer>\
             <key>SerialNumber</key><string>{udid}</string>\
             </dict></dict></array></dict></plist>"
        );
        write_mux_xml(stream, tag, xml.as_bytes()).await;
    }

    /// Replies with a usbmuxd `Result` packet (`Number = 0`), turning the Unix socket into the bridged TCP stream.
    async fn write_mux_ok(stream: &mut tokio::net::UnixStream, tag: u32) {
        const XML: &[u8] = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
            <plist version=\"1.0\"><dict><key>MessageType</key><string>Result</string>\
            <key>Number</key><integer>0</integer></dict></plist>";
        write_mux_xml(stream, tag, XML).await;
    }

    fn assert_requires_usb_guard(error: &str) {
        assert!(
            error == "WDA 桥接仅支持 USB，请用数据线连接并等待 USB 就绪"
                || error == "The WDA bridge requires USB. Connect the cable and wait for USB to be ready",
            "expected open_forward's USB guard message, got: {error}"
        );
    }

    fn assert_not_controlling_guard(error: &str, udid: &str) {
        assert!(
            error == format!("这个实例没有在控制 {udid}") || error == format!("This instance isn't controlling {udid}"),
            "expected open_forward's not-controlling guard message for {udid}, got: {error}"
        );
    }

    #[tokio::test]
    async fn a_lease_for_the_wireless_phone_does_not_allow_a_wda_bridge() {
        let d = crate::core::tests::test_daemon("forward-wifi");
        let udid = "00008130-00000000000000AB";
        let mut g = d.inner.lock().await;
        let Claim::Got(lease) = lease::try_claim(&d.cfg.devices_dir(), udid, d.holder(&g)).unwrap() else {
            panic!("the test device should be free");
        };
        d.took(&mut g, lease);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint {
            udid: udid.into(),
            device_id: 2,
            link: Link::Wifi,
            network_address: None,
        })));
        drop(g);

        let error = d.open_forward(udid).await.err().expect("Wi-Fi bridge refused");
        assert_requires_usb_guard(&error);
        assert_eq!(d.gate.in_progress(), 0);
    }

    #[tokio::test]
    async fn open_forward_refuses_when_device_matches_but_lease_is_missing_or_for_other_udid() {
        let d = crate::core::tests::test_daemon("forward-lease-guard");
        let udid_a = "00008130-00000000000000AA";
        let udid_b = "00008130-00000000000000BB";
        let absent_mux = d.path().join("absent-usbmuxd.sock");
        let ep_a = Endpoint { udid: udid_a.into(), device_id: 7, link: Link::Usb, network_address: None };
        let dev_a = Device::from_endpoint_at(&ep_a, UsbmuxdAddr::UnixSocket(absent_mux.to_string_lossy().into_owned()));

        // 1) Connected USB device matches `udid_a`, but no lease is held.
        {
            let mut g = d.inner.lock().await;
            g.conn.set_device_for_test(Some(dev_a));
            g.conn.connected = vec![ep_a];
        }
        let err = d.open_forward(udid_a).await.err().expect("missing lease must refuse bridge");
        assert_not_controlling_guard(&err, udid_a);
        assert_eq!(d.gate.in_progress(), 0);

        // 2) Connected USB device matches `udid_a`, but the held lease belongs to `udid_b`.
        {
            let mut g = d.inner.lock().await;
            let Claim::Got(lease_b) = lease::try_claim(&d.cfg.devices_dir(), udid_b, d.holder(&g)).unwrap() else {
                panic!("other test device should be free");
            };
            d.took(&mut g, lease_b);
        }
        let err = d.open_forward(udid_a).await.err().expect("lease for another UDID must refuse bridge");
        assert_not_controlling_guard(&err, udid_a);
        assert_eq!(d.gate.in_progress(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn forwards_end_all_wakes_and_waits_for_open_handles_or_returns_false_on_timeout() {
        let forwards = Arc::new(Forwards::default());
        assert!(forwards.end_all().await, "no open forwards returns true immediately");

        // Two open handles close promptly once `ended` fires -> end_all returns true.
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let f = forwards.clone();
            let h = f.open();
            tasks.push(tokio::spawn(async move {
                f.ended(h.1).await;
                drop(h);
            }));
        }
        assert_eq!(forwards.open.load(Ordering::SeqCst), 2);
        assert!(forwards.end_all().await, "closing handles must unblock end_all");
        assert_eq!(forwards.open.load(Ordering::SeqCst), 0);
        for t in tasks {
            t.await.unwrap();
        }

        // A handle that refuses to drop causes end_all to time out after END_WAIT and return false.
        let stuck = forwards.open();
        let start = tokio::time::Instant::now();
        assert!(!forwards.end_all().await, "stuck forward must make end_all return false");
        assert!(start.elapsed() >= END_WAIT, "must wait END_WAIT before giving up: {:?}", start.elapsed());
        assert_eq!(forwards.open.load(Ordering::SeqCst), 1);
        drop(stuck);
        assert!(forwards.end_all().await, "once dropped, end_all succeeds again");
    }

    #[tokio::test]
    async fn open_forward_refuses_when_task_active_wrong_device_waiting_or_invalidated_usb() {
        let d = crate::core::tests::test_daemon("forward-guards");
        let udid = "00008130-00000000000000AA";
        let absent_mux = d.path().join("absent-usbmuxd.sock");
        claim_usb(&d, udid, Some(&absent_mux)).await;

        // 1) Active task blocks opening a WDA bridge.
        let (task, _token) = d.tasks.open("running task", "test", Some(udid), vec![], None).unwrap();
        let err = d.open_forward(udid).await.err().expect("active task must refuse bridge");
        assert!(err.contains("任务") || err.contains("task"), "{err}");
        assert_eq!(d.gate.in_progress(), 0);
        task.end(ictl_tasks::End::Completed, "done");

        // 2) Wrong UDID is refused.
        let other = "00008130-00000000000000BB";
        let err = d.open_forward(other).await.err().expect("wrong UDID refused");
        assert_not_controlling_guard(&err, other);
        assert_eq!(d.gate.in_progress(), 0);

        // 3) Waiting/missing connection is refused.
        d.inner.lock().await.conn.missing = Some(crate::devices::Missing {
            udid: udid.into(),
            link: Link::Usb,
            since: std::time::Instant::now(),
            was_ready: true,
        });
        let err = d.open_forward(udid).await.err().expect("waiting device refused");
        assert_requires_usb_guard(&err);
        assert_eq!(d.gate.in_progress(), 0);
        d.inner.lock().await.conn.missing = None;

        // 4) Invalidated USB route (usbmuxd watch saw disconnect) is refused.
        d.mux_session.send_modify(|g| *g += 1);
        let err = d.open_forward(udid).await.err().expect("invalidated USB route refused");
        assert_requires_usb_guard(&err);
        assert_eq!(d.gate.in_progress(), 0);
    }

    #[tokio::test]
    async fn open_forward_releases_selection_latch_during_connect_and_cancels_on_end_all_or_revocation() {
        let d = crate::core::tests::test_daemon("forward-cancel");
        let udid = "00008130-00000000000000AA";
        let mux_sock = d.path().join("usbmuxd.sock");
        let listener = tokio::net::UnixListener::bind(&mux_sock).unwrap();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let accepted_srv = accepted.clone();
        let mux_server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                accepted_srv.notify_one();
                held.push(conn);
            }
        });
        claim_usb(&d, udid, Some(&mux_sock)).await;

        // 1) Stalled connect_port does not hold the selection latch and cancels cleanly on forwards.end_all().
        let d_arc = d.clone();
        let handle = tokio::spawn(async move { d_arc.open_forward(udid).await.map(|_| ()) });
        tokio::time::timeout(Duration::from_secs(2), accepted.notified()).await.expect("connect_port dialed usbmuxd");

        // Selection latch must be free while connect_port is in flight.
        let lock = tokio::time::timeout(Duration::from_millis(200), d.lock_select_inner())
            .await
            .expect("selection latch must be released before connect_port I/O");
        drop(lock);

        assert!(d.forwards.end_all().await, "end_all cancels stalled open_forward and waits for Open drop");
        let err = handle.await.unwrap().expect_err("open_forward must fail when task opens");
        assert!(err.contains("任务打开") || err.contains("task opened"), "{err}");
        assert_eq!(d.gate.in_progress(), 0);

        // 2) Revoking streams cancels an in-flight connect_port with switching().
        let d_arc = d.clone();
        let handle2 = tokio::spawn(async move { d_arc.open_forward(udid).await.map(|_| ()) });
        tokio::time::timeout(Duration::from_secs(2), accepted.notified()).await.expect("second connect_port dialed");

        d.gate.revoke_streams();
        let err2 = tokio::time::timeout(Duration::from_secs(2), handle2)
            .await
            .expect("revocation must cancel open_forward promptly")
            .unwrap()
            .expect_err("stream revocation must cancel open_forward");
        assert_eq!(err2, crate::admission::switching());
        assert_eq!(d.gate.in_progress(), 0);
        assert_eq!(d.forwards.open.load(Ordering::SeqCst), 0);

        mux_server.abort();
        let _ = mux_server.await;
    }

    #[tokio::test]
    async fn wda_forward_relays_bytes_bidirectionally_and_closes_on_end_all_route_change_and_error() {
        let d = crate::core::tests::test_daemon("forward-relay");
        let udid = "00008130-00000000000000AA";
        let mux_sock = d.path().join("usbmuxd.sock");
        let listener = tokio::net::UnixListener::bind(&mux_sock).unwrap();

        // Mock usbmuxd that handles ListDevices + Connect and turns the socket into a raw WDA echo server.
        let mux_server = tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let list_tag = read_mux_tag(&mut conn).await;
                    write_mux_devices(&mut conn, list_tag, 7, udid).await;
                    let connect_tag = read_mux_tag(&mut conn).await;
                    write_mux_ok(&mut conn, connect_tag).await;
                    let mut buf = [0u8; 256];
                    if let Ok(n) = conn.read(&mut buf).await
                        && n > 0
                    {
                        let mut reply = b"ECHO:".to_vec();
                        reply.extend_from_slice(&buf[..n]);
                        let _ = conn.write_all(&reply).await;
                    }
                    // Keep the phone side open until the daemon closes the forward.
                    let _ = conn.read(&mut buf).await;
                });
            }
        });
        claim_usb(&d, udid, Some(&mux_sock)).await;

        // 1) Happy path: relays bytes in both directions and tears down cleanly on forwards.end_all().
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (srv_r, srv_w) = server.into_split();
        let d_arc = d.clone();
        let fwd = tokio::spawn(async move { d_arc.wda_forward(BufReader::new(srv_r), srv_w, udid).await });

        let (cli_r, mut cli_w) = client.into_split();
        let mut cli_r = BufReader::new(cli_r);
        let mut header = String::new();
        cli_r.read_line(&mut header).await.unwrap();
        let resp: Response = serde_json::from_str(&header).unwrap();
        assert!(matches!(resp, Response::Text { ref text, .. } if text == "streaming"), "{resp:?}");

        cli_w.write_all(b"ping-wda").await.unwrap();
        let mut got = [0u8; 13];
        cli_r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ECHO:ping-wda");

        assert!(d.forwards.end_all().await, "end_all closes active wda_forward");
        tokio::time::timeout(Duration::from_secs(2), fwd).await.expect("wda_forward exited").unwrap();
        assert_eq!(d.gate.in_progress(), 0);
        assert_eq!(d.forwards.open.load(Ordering::SeqCst), 0);

        // 2) Route change (mjpeg_route.send_replace) closes an active forward promptly.
        let (client2, server2) = tokio::net::UnixStream::pair().unwrap();
        let (srv_r2, srv_w2) = server2.into_split();
        let d_arc = d.clone();
        let fwd2 = tokio::spawn(async move { d_arc.wda_forward(BufReader::new(srv_r2), srv_w2, udid).await });
        let mut cli_r2 = BufReader::new(client2);
        let mut header2 = String::new();
        cli_r2.read_line(&mut header2).await.unwrap();
        assert!(header2.contains("streaming"), "{header2}");

        d.mjpeg_route.send_replace(None);
        tokio::time::timeout(Duration::from_secs(2), fwd2).await.expect("route change closes forward").unwrap();
        assert_eq!(d.gate.in_progress(), 0);
        assert_eq!(d.forwards.open.load(Ordering::SeqCst), 0);

        // 3) Refused open_forward writes a single Response::Error JSON line and returns.
        let (client3, server3) = tokio::net::UnixStream::pair().unwrap();
        let (srv_r3, srv_w3) = server3.into_split();
        d.wda_forward(BufReader::new(srv_r3), srv_w3, "00008130-WRONG-UDID").await;
        let mut cli_r3 = BufReader::new(client3);
        let mut err_line = String::new();
        cli_r3.read_line(&mut err_line).await.unwrap();
        let err_resp: Response = serde_json::from_str(&err_line).unwrap();
        assert!(
            matches!(err_resp, Response::Error { ref message, .. } if message.contains("00008130-WRONG-UDID")),
            "{err_resp:?}"
        );

        mux_server.abort();
        let _ = mux_server.await;
    }
}
