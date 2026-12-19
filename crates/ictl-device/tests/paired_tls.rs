//! Exercise the same paired TLS session used for lockdown and its service sockets.
use std::sync::Arc;

use idevice::network_session::NetworkSession;
use idevice::{Idevice, IdeviceError, lockdown::LockdownClient, pairing_file::PairingFile};
use rcgen::{CertificateParams, KeyPair};
use rustls::{
    ServerConfig, SupportedProtocolVersion,
    crypto::ring,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    sign::{CertifiedKey, SingleCertAndKey},
    version::{TLS12, TLS13},
};
use tokio_rustls::TlsAcceptor;

fn cert(key: &KeyPair, serial: u64) -> CertificateDer<'static> {
    let mut params = CertificateParams::default();
    params.serial_number = Some(serial.into());
    params.self_signed(key).unwrap().der().clone()
}

fn pairing(device_certificate: CertificateDer<'static>) -> PairingFile {
    let host_key = KeyPair::generate().unwrap();
    let host_cert = cert(&host_key, 1);
    PairingFile {
        device_certificate,
        host_private_key: host_key.serialize_pem().into_bytes(),
        host_certificate: host_cert.clone(),
        root_private_key: vec![],
        root_certificate: host_cert,
        system_buid: "test".into(),
        host_id: "test".into(),
        escrow_bag: None,
        wifi_mac_address: String::new(),
        udid: None,
    }
}

fn acceptor(
    version: &'static SupportedProtocolVersion,
    presented: CertificateDer<'static>,
    signing_key: &KeyPair,
) -> TlsAcceptor {
    // rustls 0.23.48+ deprecated ring::default_provider (no PQ support); intentionally kept per Cargo.toml
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let key =
        provider.key_provider.load_private_key(PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into()).unwrap();
    // A resolver lets the negative test exercise an inconsistent leaf and signing key.
    let resolver = SingleCertAndKey::from(CertifiedKey::new(vec![presented], key));
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    TlsAcceptor::from(Arc::new(config))
}

async fn handshake(
    version: &'static SupportedProtocolVersion,
    record: &PairingFile,
    presented: CertificateDer<'static>,
    signing_key: &KeyPair,
) -> Result<(), IdeviceError> {
    let acceptor = acceptor(version, presented, signing_key);
    let (client, server) = tokio::io::duplex(16384);
    let mut socket = Idevice::new(Box::new(client), "test");
    let failed = NetworkSession::default();
    socket.require_network_tls(failed.clone());
    let (client_result, server_result) = tokio::join!(socket.start_session(record, false), acceptor.accept(server));
    if client_result.is_ok() {
        server_result.unwrap();
    }
    assert_eq!(failed.identity_failed(), matches!(client_result, Err(IdeviceError::DeviceIdentityVerification)));
    client_result
}

#[tokio::test]
async fn tls12_and_tls13_verify_the_pairing_key_and_proof_of_possession() {
    let device = KeyPair::generate().unwrap();
    let other = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    for version in [&TLS12, &TLS13] {
        // A reissued certificate with no DNS SAN has the same pairing identity.
        handshake(version, &record, cert(&device, 2), &device).await.unwrap();
        let wrong_key = handshake(version, &record, cert(&other, 2), &other).await;
        assert!(matches!(wrong_key, Err(IdeviceError::DeviceIdentityVerification)), "{wrong_key:?}");
        let wrong_signature = handshake(version, &record, cert(&device, 2), &other).await;
        assert!(matches!(wrong_signature, Err(IdeviceError::DeviceIdentityVerification)), "{wrong_signature:?}");
    }
}

async fn command(s: &mut (impl tokio::io::AsyncRead + Unpin)) -> plist::Dictionary {
    use tokio::io::AsyncReadExt;
    let len = s.read_u32().await.unwrap();
    let mut bytes = vec![0; len as usize];
    s.read_exact(&mut bytes).await.unwrap();
    plist::from_bytes(&bytes).unwrap()
}

async fn reply(s: &mut (impl tokio::io::AsyncWrite + Unpin), fields: &[(&str, plist::Value)]) {
    use tokio::io::AsyncWriteExt;
    let dict: plist::Dictionary = fields.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &dict).unwrap();
    s.write_u32(bytes.len() as u32).await.unwrap();
    s.write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn a_plaintext_network_session_never_accepts_a_device_request() {
    let (phone, mut peer) = tokio::io::duplex(16384);
    let mut socket = Idevice::new(Box::new(phone), "test");
    let failed = NetworkSession::default();
    socket.require_network_tls(failed.clone());
    assert!(matches!(socket.send_raw(b"plain").await, Err(IdeviceError::UnencryptedNetworkService)));
    assert!(matches!(socket.read_raw(4).await, Err(IdeviceError::UnencryptedNetworkService)));
    assert!(matches!(socket.read_any(4).await, Err(IdeviceError::UnencryptedNetworkService)));
    let mut lockdown = LockdownClient::new(socket);
    assert!(matches!(
        lockdown.set_value("test", true.into(), None).await,
        Err(IdeviceError::UnencryptedNetworkService)
    ));
    let record = pairing(cert(&KeyPair::generate().unwrap(), 1));
    let (result, ()) = tokio::join!(lockdown.start_session(&record), async {
        assert_eq!(command(&mut peer).await["Request"].as_string(), Some("StartSession"));
        reply(&mut peer, &[("EnableSessionSSL", false.into())]).await;
    });
    assert!(matches!(result, Err(IdeviceError::UnexpectedResponse(_))));
    assert!(!failed.identity_failed(), "a plaintext refusal cannot revoke a device grant");
    assert!(lockdown.idevice.get_socket().is_none());

    let (raw_phone, _raw_peer) = tokio::io::duplex(64);
    let mut unverified = Idevice::new(Box::new(raw_phone), "test");
    unverified.require_network_tls(NetworkSession::default());
    assert!(unverified.get_socket().is_none(), "pre-TLS network sockets cannot be extracted");
}

#[tokio::test]
async fn a_plaintext_refusal_backs_off_only_the_endpoint_that_replied() {
    use idevice::{
        provider::{IdeviceProvider, UsbmuxdProvider},
        usbmuxd::{Connection, UsbmuxdAddr},
    };
    let phone = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = phone.local_addr().unwrap();
    let old = UsbmuxdProvider {
        addr: UsbmuxdAddr::TcpSocket(addr),
        device_id: 1,
        tag: 1,
        udid: "TEST".into(),
        label: "test".into(),
        connection_type: Connection::Network(addr),
        network_session: Default::default(),
    };
    let (socket, peer) = tokio::join!(old.connect(addr.port()), phone.accept());
    let (mut peer, _) = peer.unwrap();
    let record = pairing(cert(&KeyPair::generate().unwrap(), 1));
    let mut lockdown = LockdownClient::new(socket.unwrap());
    let (refused, ()) = tokio::join!(lockdown.start_session(&record), async {
        assert_eq!(command(&mut peer).await["Request"].as_string(), Some("StartSession"));
        // Derrors/idevice (since v0.1.68-1) defers retry on endpoint/protocol refusals while letting
        // normal device-state replies (e.g. DeviceLocked, InvalidHostID) avoid a 30 s lockout.
        reply(&mut peer, &[("EnableSessionSSL", false.into())]).await;
    });
    assert!(matches!(refused, Err(IdeviceError::UnexpectedResponse(_))), "{refused:?}");
    assert!(!old.network_session.identity_failed());
    assert!(
        matches!(old.connect(addr.port()).await, Err(IdeviceError::Socket(e)) if e.kind() == std::io::ErrorKind::WouldBlock)
    );
    let replacement = UsbmuxdProvider { device_id: 2, network_session: Default::default(), ..old };
    let (connected, _) = tokio::join!(replacement.connect(addr.port()), phone.accept());
    assert!(connected.is_ok(), "other attachments for the same UDID may authenticate immediately");
}

#[tokio::test]
async fn an_authenticated_network_session_is_not_frozen_by_a_transient_refusal() {
    use idevice::{
        provider::{IdeviceProvider, UsbmuxdProvider},
        usbmuxd::{Connection, UsbmuxdAddr},
    };
    let phone = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = phone.local_addr().unwrap();
    let provider = UsbmuxdProvider {
        addr: UsbmuxdAddr::TcpSocket(addr),
        device_id: 1,
        tag: 1,
        udid: "TEST".into(),
        label: "test".into(),
        connection_type: Connection::Network(addr),
        network_session: Default::default(),
    };
    let device = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    let accept = acceptor(&TLS13, cert(&device, 2), &device);

    // First connection authenticates the shared NetworkSession.
    let (first, peer) = tokio::join!(provider.connect(addr.port()), phone.accept());
    let mut first = first.unwrap();
    let (peer, _) = peer.unwrap();
    let (ok, accepted) = tokio::join!(first.start_session(&record, false), accept.accept(peer));
    ok.unwrap();
    accepted.unwrap();

    // A transient pre-TLS refusal on a later dial does not freeze the authenticated session.
    let (second, peer) = tokio::join!(provider.connect(addr.port()), phone.accept());
    let mut lockdown = LockdownClient::new(second.unwrap());
    let (mut peer, _) = peer.unwrap();
    let (refused, ()) = tokio::join!(lockdown.start_session(&record), async {
        assert_eq!(command(&mut peer).await["Request"].as_string(), Some("StartSession"));
        reply(&mut peer, &[("EnableSessionSSL", false.into())]).await;
    });
    assert!(refused.is_err());
    assert!(!provider.network_session.identity_failed());
    let (third, _) = tokio::join!(provider.connect(addr.port()), phone.accept());
    assert!(third.is_ok(), "an already authenticated session must not enter WouldBlock backoff: {third:?}");
}

#[tokio::test]
async fn an_authenticated_network_session_still_requires_tls_on_each_service() {
    let device = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    let accept = acceptor(&TLS13, cert(&device, 2), &device);
    let (phone, mut peer) = tokio::io::duplex(16384);
    let mut socket = Idevice::new(Box::new(phone), "test");
    socket.require_network_tls(NetworkSession::default());
    let mut lockdown = LockdownClient::new(socket);
    tokio::join!(
        async {
            lockdown.start_session(&record).await.unwrap();
            for _ in 0..3 {
                assert!(matches!(lockdown.start_service("test").await, Err(IdeviceError::UnencryptedNetworkService)));
            }
            assert_eq!(lockdown.start_service("test").await.unwrap(), (1234, true));
        },
        async {
            assert_eq!(command(&mut peer).await["Request"].as_string(), Some("StartSession"));
            reply(&mut peer, &[("EnableSessionSSL", true.into())]).await;
            let mut tls = accept.accept(peer).await.unwrap();
            for ssl in [None, Some(false.into()), Some("HandshakeOnly".into()), Some(true.into())] {
                assert_eq!(command(&mut tls).await["Request"].as_string(), Some("StartService"));
                let mut fields = vec![("Port", 1234.into())];
                if let Some(value) = ssl {
                    fields.push(("EnableServiceSSL", value));
                }
                reply(&mut tls, &fields).await;
            }
        }
    );
}

#[tokio::test]
async fn network_provider_dials_the_listed_address_and_blocks_after_bad_identity() {
    use idevice::{
        provider::{IdeviceProvider, UsbmuxdProvider},
        usbmuxd::{Connection, UsbmuxdAddr},
    };
    let phone = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = phone.local_addr().unwrap().port();
    let failed = NetworkSession::default();
    let provider = UsbmuxdProvider {
        // A network service is not opened via usbmuxd's Connect command.
        addr: UsbmuxdAddr::TcpSocket("127.0.0.1:0".parse().unwrap()),
        device_id: 5,
        tag: 1,
        udid: "paired".into(),
        label: "test".into(),
        connection_type: Connection::Network("127.0.0.1:0".parse().unwrap()),
        network_session: failed.clone(),
    };
    let device = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    let valid_tls = acceptor(&TLS13, cert(&device, 2), &device);
    let (sibling, peer) = tokio::join!(provider.connect(port), phone.accept());
    let mut sibling = sibling.unwrap();
    let (sibling_peer, _) = peer.unwrap();
    let (tls_ok, sibling_peer) = tokio::join!(sibling.start_session(&record, false), valid_tls.accept(sibling_peer));
    tls_ok.unwrap();
    let mut sibling_peer = sibling_peer.unwrap();
    let _extracted_socket = sibling.get_socket().unwrap();
    let (socket, peer) = tokio::join!(provider.connect(port), phone.accept());
    let (mut peer, _) = peer.unwrap();
    let mut lockdown = LockdownClient::new(socket.unwrap());
    assert!(matches!(lockdown.get_value(Some("DeviceName"), None).await, Err(IdeviceError::UnencryptedNetworkService)));
    let wrong = KeyPair::generate().unwrap();
    let tls = acceptor(&TLS13, cert(&wrong, 2), &wrong);
    let (result, _) = tokio::join!(lockdown.start_session(&record), async {
        assert_eq!(command(&mut peer).await["Request"].as_string(), Some("StartSession"));
        reply(&mut peer, &[("EnableSessionSSL", true.into())]).await;
        tls.accept(peer).await
    });
    assert!(matches!(result, Err(IdeviceError::DeviceIdentityVerification)));
    assert!(failed.identity_failed());
    use tokio::io::AsyncReadExt;
    let eof = tokio::time::timeout(std::time::Duration::from_secs(2), sibling_peer.read(&mut [0])).await.unwrap();
    // Windows reports the same close as a reset
    let closed = if cfg!(windows) { std::io::ErrorKind::ConnectionReset } else { std::io::ErrorKind::UnexpectedEof };
    assert_eq!(eof.unwrap_err().kind(), closed);
    assert!(matches!(provider.connect(port).await, Err(IdeviceError::DeviceIdentityVerification)));
}

#[tokio::test]
async fn wifi_tunnel_requests_the_ipv6_minimum_and_clamps_the_peer_reply() {
    use idevice::core_device_proxy::CoreDeviceProxy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let device = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    let accept = acceptor(&TLS13, cert(&device, 2), &device);
    let (phone, peer) = tokio::io::duplex(16384);
    let mut socket = Idevice::new(Box::new(phone), "test");
    socket.require_network_tls(NetworkSession::default());
    tokio::join!(
        async {
            socket.start_session(&record, false).await.unwrap();
            let proxy = CoreDeviceProxy::new(socket).await.unwrap();
            assert_eq!(proxy.tunnel_info().mtu, 1280);
        },
        async {
            let mut tls = accept.accept(peer).await.unwrap();
            let mut magic = [0; 8];
            tls.read_exact(&mut magic).await.unwrap();
            assert_eq!(&magic, b"CDTunnel");
            let size = tls.read_u16().await.unwrap();
            let mut body = vec![0; size as usize];
            tls.read_exact(&mut body).await.unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["mtu"], 1280);
            let response = br#"{"clientParameters":{"address":"fd00::1","mtu":16000},"serverAddress":"fd00::2","serverRSDPort":1234}"#;
            tls.write_all(&magic).await.unwrap();
            tls.write_u16(response.len() as u16).await.unwrap();
            tls.write_all(response).await.unwrap();
            tls.flush().await.unwrap();
        }
    );
}

#[derive(Debug)]
struct OutboundWireTap<S> {
    inner: S,
    sent: Arc<std::sync::Mutex<Vec<u8>>>,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for OutboundWireTap<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for OutboundWireTap<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match std::pin::Pin::new(&mut self.inner).poll_write(cx, buf) {
            std::task::Poll::Ready(Ok(n)) => {
                self.sent.lock().unwrap().extend_from_slice(&buf[..n]);
                std::task::Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn tls_app_data_plaintext_lengths(wire: &[u8], total_plaintext: usize) -> Vec<usize> {
    let mut pos = 0;
    let mut rec_lens = Vec::new();
    while pos < wire.len() {
        assert!(pos + 5 <= wire.len(), "truncated TLS record header");
        let content_type = wire[pos];
        let rec_len = u16::from_be_bytes([wire[pos + 3], wire[pos + 4]]) as usize;
        assert!(pos + 5 + rec_len <= wire.len(), "truncated TLS record body");
        if content_type == 0x17 {
            rec_lens.push(rec_len);
        }
        pos += 5 + rec_len;
    }
    assert!(!rec_lens.is_empty(), "expected at least one TLS application-data record");
    let total_cipher: usize = rec_lens.iter().sum();
    let total_overhead = total_cipher.checked_sub(total_plaintext).expect("ciphertext must exceed plaintext");
    assert_eq!(total_overhead % rec_lens.len(), 0, "AEAD record overhead must be uniform: {rec_lens:?}");
    let per_rec = total_overhead / rec_lens.len();
    assert!(matches!(per_rec, 16 | 17 | 24), "unexpected AEAD per-record overhead {per_rec}");
    rec_lens.into_iter().map(|n| n - per_rec).collect()
}

/// Regression guard (case 324): iOS `CoreDeviceProxy` drains its lockdown TLS socket with an 8192-byte
/// buffer per readiness event without draining residual plaintext left in the TLS buffer, so any outbound
/// TLS application record larger than 8192 bytes plaintext stalls the tunnel. Verify through a real paired
/// TLS loopback (TLS 1.2 and TLS 1.3, both `CoreDeviceProxy::new` and `CoreDeviceProxy::with_mtu`) that
/// `idevice` caps every outbound TLS record to <= 8192 bytes plaintext.
#[tokio::test]
async fn core_device_proxy_caps_outbound_tls_records_to_8192_bytes() {
    use idevice::core_device_proxy::CoreDeviceProxy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let device = KeyPair::generate().unwrap();
    let record = pairing(cert(&device, 1));
    let payload_big: Vec<u8> = (0..25_476).map(|i| (i % 251) as u8).collect();
    let payload_exact: Vec<u8> = (0..8_192).map(|i| ((i * 3) % 251) as u8).collect();

    for (version, mtu) in [(&TLS12, None), (&TLS13, None), (&TLS12, Some(16000u16)), (&TLS13, Some(16000u16))] {
        let accept = acceptor(version, cert(&device, 2), &device);
        let (phone, peer) = tokio::io::duplex(256 * 1024);
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tapped = OutboundWireTap { inner: phone, sent: Arc::clone(&sent) };
        let mut socket = Idevice::new(Box::new(tapped), "test");
        if mtu.is_none() {
            socket.require_network_tls(NetworkSession::default());
        }

        let expected_big = payload_big.clone();
        let expected_exact = payload_exact.clone();
        let ((), ()) = tokio::join!(
            async {
                socket.start_session(&record, false).await.unwrap();
                let mut proxy = match mtu {
                    Some(m) => CoreDeviceProxy::with_mtu(socket, m).await.unwrap(),
                    None => CoreDeviceProxy::new(socket).await.unwrap(),
                };
                // 1) Large burst via CoreDeviceProxy::send (mirrors batched jktcp outbox flush).
                sent.lock().unwrap().clear();
                proxy.send(&payload_big).await.unwrap();
                let send_plain = tls_app_data_plaintext_lengths(&sent.lock().unwrap(), payload_big.len());
                assert_eq!(send_plain, vec![8192, 8192, 8192, 900], "CoreDeviceProxy::send ({version:?}, mtu={mtu:?})");

                // 2) Large burst + exact 8192-byte packet via the inner tunnel stream handed to jktcp.
                let mut stream = proxy.into_tunnel().into_inner();
                sent.lock().unwrap().clear();
                stream.write_all(&payload_big).await.unwrap();
                stream.flush().await.unwrap();
                let stream_plain = tls_app_data_plaintext_lengths(&sent.lock().unwrap(), payload_big.len());
                assert_eq!(
                    stream_plain,
                    vec![8192, 8192, 8192, 900],
                    "CoreDeviceProxy tunnel write_all ({version:?}, mtu={mtu:?})"
                );

                sent.lock().unwrap().clear();
                stream.write_all(&payload_exact).await.unwrap();
                stream.flush().await.unwrap();
                let exact_plain = tls_app_data_plaintext_lengths(&sent.lock().unwrap(), payload_exact.len());
                assert_eq!(exact_plain, vec![8192], "exact 8192-byte write ({version:?}, mtu={mtu:?})");
            },
            async {
                let mut tls = accept.accept(peer).await.unwrap();
                let mut magic = [0; 8];
                tls.read_exact(&mut magic).await.unwrap();
                assert_eq!(&magic, b"CDTunnel");
                let size = tls.read_u16().await.unwrap();
                let mut body = vec![0; size as usize];
                tls.read_exact(&mut body).await.unwrap();
                let response = br#"{"clientParameters":{"address":"fd00::1","mtu":16000},"serverAddress":"fd00::2","serverRSDPort":1234}"#;
                tls.write_all(&magic).await.unwrap();
                tls.write_u16(response.len() as u16).await.unwrap();
                tls.write_all(response).await.unwrap();
                tls.flush().await.unwrap();

                let mut got_send = vec![0; expected_big.len()];
                tls.read_exact(&mut got_send).await.unwrap();
                assert_eq!(got_send, expected_big);

                let mut got_stream = vec![0; expected_big.len()];
                tls.read_exact(&mut got_stream).await.unwrap();
                assert_eq!(got_stream, expected_big);

                let mut got_exact = vec![0; expected_exact.len()];
                tls.read_exact(&mut got_exact).await.unwrap();
                assert_eq!(got_exact, expected_exact);
            }
        );
    }
}
