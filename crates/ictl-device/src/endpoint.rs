//! usbmuxd discovery. Listings and notifications do not contact the phones.
use std::fmt;

use idevice::usbmuxd::{Connection, UsbmuxdDevice};

use crate::{QUERY, Result, UsbDevice, limit, usbmuxd_addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Usb,
    Wifi,
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub udid: String,
    pub device_id: u32,
    pub link: Link,
    /// Scoped address advertised by usbmuxd, without a service port.
    pub network_address: Option<std::net::SocketAddr>,
}

impl Endpoint {
    pub(crate) fn from_mux(d: UsbmuxdDevice) -> Option<Self> {
        let (link, network_address) = match d.connection_type {
            Connection::Usb => (Link::Usb, None),
            Connection::Network(addr) => (Link::Wifi, Some(addr)),
            Connection::Unknown(_) => return None,
        };
        Some(Self { udid: d.udid, device_id: d.device_id, link, network_address })
    }
}

pub async fn list_endpoints() -> Result<Vec<Endpoint>> {
    limit(ictl_l10n::text!("列出 usbmuxd 设备", "list usbmuxd devices"), QUERY, async {
        let mut mux = usbmuxd_addr().connect(0).await?;
        Ok(mux.get_devices().await?.into_iter().filter_map(Endpoint::from_mux).collect())
    })
    .await
}

/// Physical USB endpoints only, including for pairing and setup.
pub async fn list_devices() -> Result<Vec<UsbDevice>> {
    Ok(list_endpoints()
        .await?
        .into_iter()
        .filter(|e| e.link == Link::Usb)
        .map(|e| UsbDevice { udid: e.udid, device_id: e.device_id })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Device, DeviceError};

    #[test]
    fn same_udid_can_have_two_distinct_connections() {
        let usb = Endpoint { udid: "paired".into(), device_id: 4, link: Link::Usb, network_address: None };
        let wifi = Endpoint { device_id: 5, link: Link::Wifi, ..usb.clone() };
        let d = Device::from_endpoint(&usb);
        assert!(d.is_endpoint(&usb));
        assert!(!d.is_endpoint(&wifi));
        assert!(d.is_connection(&UsbDevice { udid: "paired".into(), device_id: 4 }));
    }

    #[tokio::test]
    async fn an_open_usb_port_checks_the_pair_of_mux_id_and_udid_on_its_own_connection() {
        use idevice::usbmuxd::{
            RawPacket, UsbmuxdAddr,
            server::{UsbmuxdServerRequest as Request, UsbmuxdServerResponse as Response},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn request(peer: &mut TcpStream) -> Request {
            let size = peer.read_u32_le().await.unwrap();
            let mut bytes = vec![0; size as usize];
            bytes[..4].copy_from_slice(&size.to_le_bytes());
            peer.read_exact(&mut bytes[4..]).await.unwrap();
            Request::decode(&RawPacket::try_from(bytes.as_slice()).unwrap()).unwrap()
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut target = Device::from_usb(&UsbDevice { udid: "Phone-A".into(), device_id: 4 });
        std::sync::Arc::make_mut(&mut target.provider).addr = UsbmuxdAddr::TcpSocket(listener.local_addr().unwrap());
        for (udid, expected) in [("Phone-B", false), ("PHONE-A", true)] {
            let (opened, ()) = tokio::join!(target.connect_port(9100), async {
                let (mut peer, _) = listener.accept().await.unwrap();
                assert!(matches!(request(&mut peer).await, Request::ListDevices));
                let props: plist::Dictionary =
                    [("ConnectionType", plist::Value::from("USB")), ("SerialNumber", udid.into())]
                        .into_iter()
                        .collect();
                let record: plist::Dictionary =
                    [("DeviceID", plist::Value::from(4u32)), ("Properties", props.into())].into_iter().collect();
                peer.write_all(&Vec::from(Response::DeviceList(vec![record.into()]).into_packet(4))).await.unwrap();
                if expected {
                    assert!(matches!(request(&mut peer).await, Request::Connect { device_id: 4, port: 9100 }));
                    peer.write_all(&Vec::from(Response::Result(0).into_packet(4))).await.unwrap();
                } else {
                    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0, "no Connect sent to the reassigned ID");
                }
            });
            assert_eq!(opened.is_ok(), expected);
        }
    }

    #[tokio::test]
    async fn list_devices_decodes_darwin_sockaddrs_and_scope_ids() {
        use idevice::usbmuxd::{UsbmuxdConnection, server::UsbmuxdServerResponse};
        use tokio::io::AsyncWriteExt;

        fn record(id: u32, bytes: Vec<u8>, index: u32) -> plist::Value {
            let props: plist::Dictionary = [
                ("ConnectionType", "Network".into()),
                ("SerialNumber", "test".into()),
                ("NetworkAddress", plist::Value::Data(bytes)),
                ("InterfaceIndex", index.into()),
            ]
            .into_iter()
            .collect();
            let record: plist::Dictionary =
                [("DeviceID", plist::Value::from(id)), ("Properties", props.into())].into_iter().collect();
            record.into()
        }
        let mut v4 = vec![0; 16];
        v4[..2].copy_from_slice(&[16, 2]);
        v4[4..8].copy_from_slice(&[192, 0, 2, 1]);
        let mut v6 = vec![0; 28];
        v6[..2].copy_from_slice(&[28, 30]); // Darwin AF_INET6, including on Linux test hosts
        v6[8..24].copy_from_slice(&"fe80::42".parse::<std::net::Ipv6Addr>().unwrap().octets());
        let from_interface = record(2, v6.clone(), 9);
        v6[24..28].copy_from_slice(&7u32.to_le_bytes());
        let entries = vec![record(1, v4, 0), from_interface, record(3, v6, 9), record(4, vec![28, 30], 9)];
        let (client, mut server) = tokio::io::duplex(8192);
        let reply = UsbmuxdServerResponse::DeviceList(entries).into_packet(0);
        server.write_all(&Vec::<u8>::from(reply)).await.unwrap();
        let mut mux = UsbmuxdConnection::new(Box::new(client), 0);
        let addresses = mux
            .get_devices()
            .await
            .unwrap()
            .into_iter()
            .filter_map(Endpoint::from_mux)
            .map(|e| e.network_address.unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(addresses, ["192.0.2.1:0", "[fe80::42%9]:0", "[fe80::42%7]:0"]);
    }

    #[tokio::test]
    async fn disconnect_closes_extracted_sockets_and_rejects_clones() {
        use idevice::provider::IdeviceProvider;
        use tokio::io::AsyncReadExt;
        let phone = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = phone.local_addr().unwrap();
        let dev = Device::from_endpoint(&Endpoint {
            udid: "paired".into(),
            device_id: 5,
            link: Link::Wifi,
            network_address: Some(addr),
        });
        let original = dev.clone();
        let (client, server) = tokio::join!(original.provider.connect(addr.port()), phone.accept());
        let _active_connection = client.unwrap();
        let (mut server, _) = server.unwrap();
        dev.disconnect_wifi();
        let closed = tokio::time::timeout(std::time::Duration::from_secs(2), server.read(&mut [0])).await.unwrap();
        assert_eq!(closed.unwrap(), 0);
        assert!(!original.identity_failed());
        assert!(matches!(original.provider.connect(addr.port()).await, Err(idevice::IdeviceError::DeviceNotFound)));
    }

    #[tokio::test]
    async fn wifi_forbids_usb_operations_before_connecting() {
        let d = Device::from_endpoint(&Endpoint {
            udid: "paired".into(),
            device_id: 5,
            link: Link::Wifi,
            network_address: None,
        });
        assert!(matches!(d.usb_provider(), Err(DeviceError::UsbRequired)));
        assert!(matches!(d.connect_port(8100).await, Err(DeviceError::UsbRequired)));
        assert!(matches!(d.set_wifi_connections(true).await, Err(DeviceError::UsbRequired)));
        assert!(matches!(d.pair("host").await, Err(DeviceError::UsbRequired)));
    }
}
