//! A single mutually authenticated session supplies both setup queries and native controls.
//! No lockdown pairing record exists on this transport.
use super::{Store, acceptable, failure};
use crate::{DeviceError, DeviceInfo, LABEL, Result, Tunnel, limit};
use idevice::{
    IdeviceError, RsdService,
    remote_pairing::{
        RemotePairingClient, RpPairingFile, RpPairingSocket, connect_tls_psk_tunnel_native_with_mtu,
        errors::RemotePairingError,
    },
    rsd::RsdHandshake,
    tcp::{adapter::Adapter, handle::AdapterHandle},
};
use std::{
    net::{Shutdown, SocketAddr},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpStream;

#[derive(Clone)]
pub(crate) struct Channel {
    pub adapter: AdapterHandle,
    pub handshake: RsdHandshake,
}

pub(crate) struct Route {
    addresses: Vec<SocketAddr>,
    record: Option<RpPairingFile>,
    identity_failed: AtomicBool,
    channel: tokio::sync::Mutex<Option<Channel>>,
    // Revocation also interrupts streams that escaped the device lock, e.g. a live viewer.
    socket: Mutex<SocketState>,
}
#[derive(Clone, Copy, Default)]
enum Stage {
    #[default]
    Discovered,
    Control,
    Verify,
    Listener,
    Data,
    Tunnel,
    Verified,
}

#[derive(Default)]
struct SocketState {
    stage: Stage,
    revoked: bool,
    socket: Option<std::net::TcpStream>,
}

impl Route {
    pub fn new(addresses: Vec<SocketAddr>, store: Option<&Store>, udid: &str) -> Self {
        Self {
            addresses,
            record: store.and_then(|s| s.load(udid).ok()),
            identity_failed: AtomicBool::new(false),
            channel: Default::default(),
            socket: Default::default(),
        }
    }
    fn stage(&self, stage: Stage) {
        self.socket.lock().unwrap_or_else(|p| p.into_inner()).stage = stage;
    }

    /// Diagnostic reads never dial a phone or preempt another instance.
    pub fn diagnostic(&self) -> &'static str {
        if self.identity_failed() {
            return ictl_l10n::tr!("身份校验失败", "identity verification failed");
        }
        match self.socket.lock().unwrap_or_else(|p| p.into_inner()).stage {
            Stage::Discovered => ictl_l10n::tr!("已发现", "discovered"),
            Stage::Control => ictl_l10n::tr!(
                "控制端口未连通，检查网络隔离和防火墙",
                "control port unreachable, check network isolation and firewall"
            ),
            Stage::Verify => ictl_l10n::tr!(
                "Pair-Verify 未完成，请检查手机配对记录",
                "Pair-Verify incomplete, check the pairing on the phone"
            ),
            Stage::Listener => {
                ictl_l10n::tr!("已认证，等待手机分配动态端口", "authenticated, waiting for createListener")
            }
            Stage::Data => ictl_l10n::tr!(
                "控制端口已认证，动态数据端口未连通，请检查防火墙",
                "authenticated, dynamic port unreachable, check the firewall"
            ),
            Stage::Tunnel => {
                ictl_l10n::tr!("动态端口已连通，TLS / RSD 握手未完成", "dynamic port reachable, TLS / RSD incomplete")
            }
            Stage::Verified => ictl_l10n::tr!("RSD 身份已校验", "RSD identity verified"),
        }
    }

    pub fn paired(&self) -> bool {
        self.record.is_some()
    }
    pub fn identity_failed(&self) -> bool {
        self.identity_failed.load(Ordering::Acquire)
    }
    pub fn disconnect(&self) {
        let mut state = self.socket.lock().unwrap_or_else(|p| p.into_inner());
        state.revoked = true;
        if let Some(socket) = state.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub async fn channel(&self, udid: &str) -> Result<Channel> {
        let mut slot = self.channel.lock().await;
        if self.identity_failed() {
            return Err(DeviceError::IdentityVerification);
        }
        if self.socket.lock().unwrap_or_else(|p| p.into_inner()).revoked {
            return Err(DeviceError::NotConnected);
        }
        if let Some(c) = slot.as_ref().filter(|c| !c.adapter.is_closed()) {
            return Ok(c.clone());
        }
        let record = self.record.as_ref().ok_or(DeviceError::NotPaired)?;
        let mut last = DeviceError::NotConnected;
        for &addr in self.addresses.iter().filter(|a| acceptable(**a)).take(4) {
            match limit("RemotePairing", Duration::from_secs(5), Box::pin(self.open(addr, udid, record.clone()))).await
            {
                Ok(c) => {
                    *slot = Some(c.clone());
                    return Ok(c);
                }
                Err(DeviceError::IdentityVerification) => {
                    self.identity_failed.store(true, Ordering::Release);
                    return Err(DeviceError::IdentityVerification);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn open(&self, addr: SocketAddr, udid: &str, mut record: RpPairingFile) -> Result<Channel> {
        self.stage(Stage::Control);
        let control = TcpStream::connect(addr).await?;
        control.set_nodelay(true)?;
        self.stage(Stage::Verify);
        let mut client = RemotePairingClient::new(RpPairingSocket::new(control), LABEL);
        client.attempt_pair_verify().await?;
        client.validate_pairing(&mut record).await.map_err(|e| match e {
            IdeviceError::RemotePairing(RemotePairingError::PairVerifyFailed) => DeviceError::IdentityVerification,
            e => e.into(),
        })?;
        self.stage(Stage::Listener);
        let mut target = addr;
        target.set_port(client.create_tcp_listener().await?);
        self.stage(Stage::Data);
        let data = TcpStream::connect(target).await?.into_std()?;
        data.set_nodelay(true)?;
        let interrupt = data.try_clone()?;
        let data = TcpStream::from_std(data)?;
        #[cfg(target_os = "linux")]
        let data = quick_ack(data);
        self.stage(Stage::Tunnel);
        let tunnel = connect_tls_psk_tunnel_native_with_mtu(data, client.encryption_key(), 1280).await?;
        let info = tunnel.info.clone();
        let mut tcp = Adapter::new(
            Box::new(tunnel.into_inner()),
            info.client_address.parse().map_err(failure)?,
            info.server_address.parse().map_err(failure)?,
        );
        tcp.set_mss(usize::from(info.mtu.min(1280)).saturating_sub(60));
        let mut adapter = tcp.to_async_handle();
        let handshake = crate::rsd_handshake(&mut adapter, info.server_rsd_port).await?;
        check_identity(udid, &handshake)?;
        let mut state = self.socket.lock().unwrap_or_else(|p| p.into_inner());
        if state.revoked {
            return Err(DeviceError::NotConnected);
        }
        state.stage = Stage::Verified;
        state.socket = Some(interrupt);
        Ok(Channel { adapter, handshake })
    }

    pub async fn service<S: RsdService>(&self, udid: &str) -> Result<S> {
        let mut ch = self.channel(udid).await?;
        Ok(ch.handshake.connect(&mut ch.adapter).await?)
    }
    pub async fn shim(&self, udid: &str, name: &str) -> Result<idevice::Idevice> {
        let mut ch = self.channel(udid).await?;
        let port = ch.handshake.services.get(&format!("{name}.shim.remote")).ok_or(IdeviceError::ServiceNotFound)?.port;
        let mut stream = idevice::Idevice::new(Box::new(ch.adapter.connect(port).await?), LABEL);
        stream.rsd_checkin().await?;
        Ok(stream)
    }
    pub async fn info(&self, udid: &str) -> Result<DeviceInfo> {
        let mut client = self.service::<idevice::lockdown::LockdownClient>(udid).await?;
        let (info, _) = crate::read_device_info(udid, &mut client).await?;
        Ok(info)
    }
    pub async fn tunnel(&self, udid: &str) -> Result<Tunnel> {
        let c = self.channel(udid).await?;
        Ok(Tunnel::from_rsd(c.adapter, c.handshake))
    }
}

fn check_identity(udid: &str, h: &RsdHandshake) -> Result<()> {
    if !h
        .properties
        .get("UniqueDeviceID")
        .and_then(plist::Value::as_string)
        .is_some_and(|v| v.eq_ignore_ascii_case(udid))
    {
        return Err(DeviceError::IdentityVerification);
    }
    Ok(())
}

// Linux delayed ACKs on the outer TLS stream can stall the phone's next record for ~40 ms.
// Like NetworkSession on the lockdown path, rearm QUICKACK after each successful TCP read.
#[cfg(target_os = "linux")]
fn quick_ack(socket: TcpStream) -> impl idevice::ReadWrite {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, ReadBuf};
    #[derive(Debug)]
    struct Reader(tokio::net::tcp::OwnedReadHalf);
    impl AsyncRead for Reader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let result = Pin::new(&mut self.0).poll_read(cx, buf);
            if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() > before {
                let _ = socket2::SockRef::from(self.0.as_ref()).set_tcp_quickack(true);
            }
            result
        }
    }
    let (reader, writer) = socket.into_split();
    tokio::io::join(Reader(reader), writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_requires_exact_rsd_identity() {
        let mut h = RsdHandshake {
            properties: Default::default(),
            services: Default::default(),
            uuid: String::new(),
            protocol_version: 1,
        };
        assert!(check_identity("phone-A", &h).is_err());
        h.properties.insert("UniqueDeviceID".into(), "PHONE-A".into());
        assert!(check_identity("phone-a", &h).is_ok());
        assert!(check_identity("phone-B", &h).is_err());
    }
    #[tokio::test]
    async fn remote_device_cannot_fall_back_to_mux_or_open_after_disconnect() {
        let ep = crate::Endpoint { udid: "A".into(), device_id: 0, network_address: None, link: crate::Link::Remote };
        let d = crate::Device::from_endpoint(&ep);
        assert!(!d.paired().await.unwrap());
        assert!(d.usb_provider().is_err());
        assert!(matches!(d.info().await, Err(DeviceError::NotPaired)));
        let other = d.clone();
        d.disconnect_wifi();
        assert!(matches!(other.open_tunnel().await, Err(DeviceError::NotConnected)));
    }
}
