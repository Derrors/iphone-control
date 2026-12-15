use super::{Mdns, Store, acceptable, failure};
use crate::{Endpoint, Link, Result, discovery::resolved_addresses};
use idevice::remote_pairing::PeerDevice;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex},
};

pub(super) struct Advert {
    pub identifier: String,
    pub tag: String,
    pub addresses: Vec<SocketAddr>,
}
impl Advert {
    pub fn candidates(&self, key: &[u8]) -> &[SocketAddr] {
        if PeerDevice::validate_auth_tag(key, &self.identifier, &self.tag) { &self.addresses } else { &[] }
    }
}

type Adverts = VecDeque<(String, Advert)>;
/// Passive browsing only. Never open a tunnel before the daemon owns the device lease.
pub struct Browser {
    _mdns: Mdns,
    adverts: Arc<Mutex<Adverts>>,
    targets: BTreeMap<String, [u8; 16]>,
}
impl Browser {
    pub fn start(wake: impl Fn() + Send + 'static) -> Result<Self> {
        let mdns = Mdns(ServiceDaemon::new().map_err(failure)?);
        let events = mdns.0.browse("_remotepairing._tcp.local.").map_err(failure)?;
        let adverts = Arc::new(Mutex::new(Adverts::new()));
        let weak = Arc::downgrade(&adverts);
        std::thread::Builder::new().name("ictl-rp-mdns".into()).spawn(move || {
            while let Ok(event) = events.recv() {
                let Some(shared) = weak.upgrade() else { break };
                let mut ads = shared.lock().unwrap_or_else(|p| p.into_inner());
                match event {
                    ServiceEvent::ServiceResolved(s) => {
                        let (Some(id), Some(tag)) =
                            (s.get_property_val_str("identifier"), s.get_property_val_str("authTag"))
                        else {
                            continue;
                        };
                        let mut addresses = resolved_addresses(&s);
                        addresses.retain(|a| acceptable(*a));
                        if s.get_port() == 0 || addresses.is_empty() {
                            continue;
                        }
                        for a in &mut addresses {
                            a.set_port(s.get_port());
                        }
                        ads.retain(|(n, _)| n != s.get_fullname());
                        ads.push_front((
                            s.get_fullname().to_owned(),
                            Advert { identifier: id.into(), tag: tag.into(), addresses },
                        ));
                        ads.truncate(128);
                    }
                    ServiceEvent::ServiceRemoved(_, n) => ads.retain(|(name, _)| *name != n),
                    _ => continue,
                }
                drop(ads);
                wake();
            }
        })?;
        Ok(Self { _mdns: mdns, adverts, targets: Default::default() })
    }

    pub fn set_targets(&mut self, store: &Store, targets: &[&str]) {
        self.targets.retain(|u, _| targets.contains(&u.as_str()));
        for &udid in targets {
            if !self.targets.contains_key(udid)
                && let Ok(r) = store.load(udid)
                && let Some(key) = r.alt_irk().and_then(|k| k.try_into().ok())
            {
                self.targets.insert(udid.to_owned(), key);
            }
        }
    }

    pub fn addresses(&self, udid: &str) -> Vec<SocketAddr> {
        let Some(key) = self.targets.get(udid) else { return vec![] };
        let mut out = vec![];
        for (_, ad) in self.adverts.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            for addr in ad.candidates(key) {
                if !out.contains(addr) {
                    out.push(*addr);
                }
            }
        }
        out
    }

    pub fn endpoints(&self) -> Vec<Endpoint> {
        self.targets
            .keys()
            .filter_map(|udid| {
                let addr = *self.addresses(udid).first()?;
                Some(Endpoint { udid: udid.clone(), device_id: 0, link: Link::Remote, network_address: Some(addr) })
            })
            .collect()
    }
}
