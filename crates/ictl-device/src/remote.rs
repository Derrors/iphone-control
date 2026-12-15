//! iOS 27+ device-initiated pairing. Discovery is a hint; only a verified tunnel establishes identity.
mod browse;
mod route;
use crate::{DeviceError, Result, discovery::valid_udid};
pub use browse::Browser;
use idevice::remote_pairing::{
    PAIRABLE_HOST_SERVICE_TYPE, PairableHost, PairableHostInfo, RpPairingFile, RpPairingSocket,
};
use mdns_sd::{ServiceDaemon, ServiceInfo};
pub(crate) use route::Route;
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::TcpListener;

fn failure(e: impl std::fmt::Display) -> DeviceError {
    DeviceError::Idevice(format!("RemotePairing: {e}"))
}

/// A host identity shared by this installation's named instances. Each peer has a separate signing key.
#[derive(Serialize, Deserialize)]
struct Host {
    identifier: String,
    alt_irk: [u8; 16],
    name: String,
    model: String,
}

/// The daemon and local pairing command share the same private store, never the PIN or keys over RPC.
pub struct Store(PathBuf);

impl Store {
    pub fn new(root: &Path) -> Self {
        Self(root.join("remote-pairing"))
    }

    fn host(&self, name: &str) -> Result<PairableHostInfo> {
        if name.trim().is_empty() || name.len() > 63 || name.chars().any(char::is_control) {
            return Err(failure("invalid host name"));
        }
        ictl_fs::ensure_private_dir(&self.0)?;
        let path = self.0.join("host.json");
        if !path.try_exists()? {
            let info = PairableHostInfo::generate(name, "Mac17,7");
            let host = Host {
                identifier: uuid::Uuid::new_v4().to_string().to_uppercase(),
                alt_irk: info.alt_irk,
                name: info.name,
                model: info.model,
            };
            ictl_fs::write_atomic_create_new(
                &self.0,
                "host.json",
                &serde_json::to_vec(&host).map_err(failure)?,
                0o600,
            )?;
        }
        let h: Host = serde_json::from_slice(&ictl_fs::read_no_follow(&path)?).map_err(failure)?;
        uuid::Uuid::parse_str(&h.identifier).map_err(failure)?;
        Ok(PairableHostInfo {
            identifier: h.identifier,
            alt_irk: h.alt_irk,
            model: h.model,
            name: name.to_owned(),
            ..Default::default()
        })
    }

    fn peers(&self) -> Result<PathBuf> {
        ictl_fs::ensure_private_dir(&self.0)?;
        let dir = self.0.join("peers");
        ictl_fs::ensure_private_dir(&dir)?;
        Ok(dir)
    }

    fn filename(udid: &str) -> Result<String> {
        if !valid_udid(udid) {
            return Err(failure("invalid UDID"));
        }
        Ok(format!("{}.plist", udid.to_ascii_uppercase()))
    }

    fn check(record: &RpPairingFile) -> Result<()> {
        if record.peer_public_key.is_none()
            || record.peer_identifier().is_none_or(str::is_empty)
            || record.alt_irk().is_none_or(|v| v.len() != 16)
            || record.e_public_key != record.e_private_key.verifying_key()
        {
            return Err(DeviceError::IdentityVerification);
        }
        Ok(())
    }

    fn save(&self, udid: &str, record: &RpPairingFile) -> Result<()> {
        let file = Self::filename(udid)?;
        Self::check(record)?;
        if !ictl_fs::write_atomic_create_new(&self.peers()?, &file, &record.to_bytes(), 0o600)? {
            return Err(failure(ictl_l10n::tr!(
                "已有凭证，请先执行 remote unpair",
                "record already exists; run remote unpair first"
            )));
        }
        Ok(())
    }

    fn load(&self, udid: &str) -> Result<RpPairingFile> {
        let file = Self::filename(udid)?;
        let bytes = ictl_fs::read_no_follow(&self.peers()?.join(file))?;
        let record = RpPairingFile::from_bytes(&bytes)?;
        Self::check(&record)?;
        Ok(record)
    }

    pub fn verify_record(&self, udid: &str) -> Result<()> {
        self.load(udid).map(drop)
    }

    pub fn list(&self) -> Result<Vec<String>> {
        if !self.0.try_exists()? {
            return Ok(vec![]);
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(self.peers()?)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && let Some(u) = entry.file_name().to_str().and_then(|s| s.strip_suffix(".plist"))
                && valid_udid(u)
            {
                entries.push(u.to_owned());
            }
        }
        entries.sort();
        Ok(entries)
    }

    pub fn forget(&self, udid: &str) -> Result<()> {
        let file = Self::filename(udid)?;
        Ok(ictl_fs::remove(&self.peers()?, &file)?)
    }

    /// Only advertise while the local user has explicitly requested pairing.
    pub async fn pair(&self, name: &str, wait: Duration, show_pin: impl Fn(String)) -> Result<String> {
        let host = self.host(name)?;
        let listener = TcpListener::bind("[::]:0").await?;
        let port = listener.local_addr()?.port();
        let mdns = Mdns(ServiceDaemon::new().map_err(failure)?);
        mdns.0.set_service_name_len_max(30).map_err(failure)?;
        let id = &host.identifier;
        let properties = host.mdns_txt_records(id);
        let props: Vec<_> = properties.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let ad = ServiceInfo::new(PAIRABLE_HOST_SERVICE_TYPE, id, &format!("ictl-{id}.local."), "", port, &props[..])
            .map_err(failure)?
            .enable_addr_auto();
        mdns.0.register(ad).map_err(failure)?;
        crate::limit(ictl_l10n::text!("等待手机配对", "wait for iPhone pairing"), wait, async {
            loop {
                let (socket, peer) = listener.accept().await?;
                // Ignore port checks and idle connections while waiting for the phone's first message.
                if !acceptable(peer)
                    || !matches!(tokio::time::timeout(Duration::from_secs(3), socket.peek(&mut [0])).await, Ok(Ok(1)))
                {
                    continue;
                }
                let mut record = RpPairingFile::generate(name);
                record.identifier = host.identifier.clone();
                let mut responder = PairableHost::new(RpPairingSocket::new_device(socket), host.clone());
                let mut displayed = false;
                let attempt = responder.accept(&mut record, |pin| {
                    displayed = true;
                    show_pin(pin);
                    std::future::ready(())
                });
                let result = tokio::time::timeout(Duration::from_secs(60), attempt).await;
                // Discard probes that disconnected before the PIN exchange.
                if !displayed && !matches!(result, Ok(Ok(_))) {
                    continue;
                }
                let phone = result.map_err(|_| failure("PIN timeout"))??;
                let udid = phone.remotepairing_udid.to_ascii_uppercase();
                self.save(&udid, &record)?;
                return Ok(udid);
            }
        })
        .await
    }
}

fn acceptable(peer: SocketAddr) -> bool {
    let ip = peer.ip().to_canonical();
    !ip.is_loopback() && !ip.is_multicast() && !ip.is_unspecified()
}

struct Mdns(ServiceDaemon);
impl Drop for Mdns {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::browse::Advert;
    use super::*;
    use base64::Engine;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn remote_pairing_record_is_private_pinned_and_never_replaced() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path());
        let host = store.host("test").unwrap();
        assert_eq!(host.identifier, store.host("test").unwrap().identifier);
        assert_eq!(host.alt_irk, store.host("test").unwrap().alt_irk);
        let mut rp = idevice::remote_pairing::RpPairingFile::generate("local");
        assert!(store.save("A", &rp).is_err());
        rp.peer_public_key = Some(rp.e_public_key);
        rp.peer_identifier = Some("peer".into());
        rp.alt_irk = Some(vec![5; 16]);
        assert!(store.save("../A", &rp).is_err());
        store.save("A", &rp).unwrap();
        assert!(store.save("A", &rp).is_err());
        assert_eq!(store.load("A").unwrap().peer_identifier(), Some("peer"));
        let p = t.path().join("remote-pairing/peers/A.plist");
        assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(p.parent().unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o700);
        store.forget("A").unwrap();
        assert!(store.load("A").is_err());
    }
    #[test]
    fn remote_discovery_uses_rotating_authenticated_adverts_and_dynamic_ports() {
        let tag = base64::engine::general_purpose::STANDARD
            .encode(idevice::remote_pairing::compute_auth_tag(&[1; 16], "rotated"));
        let ad = Advert { identifier: "rotated".into(), tag, addresses: vec!["192.168.1.10:56572".parse().unwrap()] };
        assert_eq!(ad.candidates(&[1; 16])[0].port(), 56572);
        assert!(ad.candidates(&[2; 16]).is_empty());
        assert!(!acceptable("127.0.0.1:1".parse().unwrap()));
        assert!(!acceptable("[::ffff:127.0.0.1]:1".parse().unwrap()));
    }
}
