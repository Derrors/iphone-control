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

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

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

#[cfg(test)]
mod tests {
    use crate::lease::{self, Claim};
    use ictl_device::{Device, Endpoint, Link};

    #[tokio::test]
    async fn a_lease_for_the_wireless_phone_does_not_allow_a_wda_bridge() {
        let (d, dir) = crate::core::tests::test_daemon("forward-wifi");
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
        assert!(error.contains("USB"), "{error}");
        assert_eq!(d.gate.in_progress(), 0);
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }
}
