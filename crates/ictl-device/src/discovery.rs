//! Finding Wi-Fi phones without usbmuxd's help, and keeping them reachable (docs/dev/wifi.md 8.4).
//!
//! Linux's usbmuxd lists USB devices only, and exits once the last phone is unplugged. For the phones Wi-Fi control
//! is on for ([`Discovery::set_targets`]) this browses Bonjour `_apple-mobdev2._tcp`, recognises a phone by the
//! `authTag` it publishes for this host's pairing record (iOS 26.4 and later; before, by the Wi-Fi MAC address in the
//! instance name), and holds lockdown's heartbeat to it: without one the phone closes, within seconds, every
//! service it starts for this host. While the heartbeat lives the phone is listed by [`crate::list_endpoints`] as a
//! Wi-Fi endpoint, and [`crate::Device`] reaches it straight at its address over paired, pinned TLS with the pairing
//! record kept here, as it does the network devices macOS's usbmuxd lists.
//!
//! One heartbeat per phone and host: a phone this process found is kept alive by this process only.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use idevice::pairing_file::PairingFile;

use crate::{Device, DeviceError, Endpoint, Link, Result, limit};

const SERVICE: &str = "_apple-mobdev2._tcp.local.";
/// The first id given to a phone found here: far above usbmuxd's, which count up from 1, so one listing never has
/// two the same. Each attachment gets a new one, which is how the daemon tells a reconnection from the same session
const FIRST_ID: u32 = 0x7000_0000;
/// Waiting after a failed attempt to reach a phone: doubles from the first to the last
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Connecting, the paired TLS session and starting the heartbeat service
const ATTACH: Duration = Duration::from_secs(10);
/// The phone's first heartbeat interval before it says one (it says 10 s)
const FIRST_INTERVAL: u64 = 10;
/// A heartbeat this much later than the interval the phone gave means it is gone
const INTERVAL_SLACK: u64 = 5;
/// Where Linux's usbmuxd keeps pairing records: read directly while usbmuxd isn't running
const LOCKDOWN_DIR: &str = "/var/lib/lockdown";

static DISCOVERY: OnceLock<Discovery> = OnceLock::new();
static NEXT_ID: AtomicU32 = AtomicU32::new(FIRST_ID);

/// Starts browsing for, and keeping alive, the phones later named by [`Discovery::set_targets`]. Once per process;
/// later calls return the running one. `on_change` is called (from any thread) whenever a phone is found or lost, so
/// the caller lists the endpoints again. Must be called within a Tokio runtime
pub fn start(on_change: impl Fn() + Send + Sync + 'static) -> Result<&'static Discovery> {
    if let Some(d) = DISCOVERY.get() {
        return Ok(d);
    }
    let mdns = mdns_sd::ServiceDaemon::new().map_err(|e| DeviceError::Idevice(format!("mDNS: {e}")))?;
    let events = mdns.browse(SERVICE).map_err(|e| DeviceError::Idevice(format!("mDNS: {e}")))?;
    let shared = Arc::new(Shared {
        targets: Mutex::new(HashMap::new()),
        adverts: Mutex::new(HashMap::new()),
        kick: tokio::sync::Notify::new(),
        on_change: Box::new(on_change),
        _mdns: mdns,
    });
    let d = DISCOVERY.get_or_init(|| Discovery(shared.clone()));
    if Arc::ptr_eq(&d.0, &shared) {
        let browsing = shared.clone();
        std::thread::Builder::new().name("ictl-mdns".into()).spawn(move || browse(&browsing, &events))?;
        tokio::spawn(manage(shared));
        tracing::info!(
            "{}",
            ictl_l10n::log_tr!(
                "开始在局域网里找打开了 Wi-Fi 控制的手机",
                "Browsing the network for Wi-Fi-enabled phones"
            )
        );
    }
    Ok(d)
}

/// The running discovery, if [`start`] was called
pub fn get() -> Option<&'static Discovery> {
    DISCOVERY.get()
}

/// The pairing record kept for the phone found as `ep`, for [`Device::from_endpoint`]
pub(crate) fn pairing_for(ep: &Endpoint) -> Option<PairingFile> {
    let shared = &get()?.0;
    let targets = shared.targets.lock().unwrap_or_else(|p| p.into_inner());
    let t = targets.get(&key(&ep.udid))?;
    (t.last_id == Some(ep.device_id)).then(|| t.pairing.clone()).flatten()
}

pub struct Discovery(Arc<Shared>);

/// What [`Discovery`] knows of one phone, for `doctor`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Its heartbeat is held: it is listed
    pub reachable: bool,
    /// It advertises itself on the network now
    pub advertised: bool,
    /// The address last tried or held
    pub address: Option<SocketAddr>,
    /// Why the last attempt failed, or why it was lost
    pub last_error: Option<String>,
}

impl Discovery {
    /// The phones to look for and keep alive (the ones Wi-Fi control is on for). The others are let go of at once
    pub fn set_targets<'a>(&self, udids: impl IntoIterator<Item = &'a str>) {
        let wanted: Vec<String> = udids.into_iter().map(key).collect();
        let mut changed = false;
        {
            let mut targets = self.0.lock_targets();
            if targets.len() == wanted.len() && wanted.iter().all(|u| targets.contains_key(u)) {
                return;
            }
            targets.retain(|udid, t| {
                let keep = wanted.contains(udid);
                if !keep {
                    if let Some(task) = t.task.take() {
                        task.abort();
                    }
                    changed |= t.attached.is_some();
                }
                keep
            });
            for udid in wanted {
                targets.entry(udid).or_default();
            }
        }
        if changed {
            (self.0.on_change)();
        }
        self.0.kick.notify_one();
    }

    /// The phones reachable now, as Wi-Fi endpoints
    pub fn endpoints(&self) -> Vec<Endpoint> {
        self.0.lock_targets().values().filter_map(|t| t.attached.clone()).collect()
    }

    pub fn report(&self, udid: &str) -> Option<Report> {
        let targets = self.0.lock_targets();
        let t = targets.get(&key(udid))?;
        let advertised = t
            .pairing
            .as_ref()
            .is_some_and(|p| self.0.adverts.lock().unwrap_or_else(|p| p.into_inner()).values().any(|a| a.matches(p)));
        Some(Report {
            reachable: t.attached.is_some(),
            advertised,
            address: t.last_address,
            last_error: t.last_error.clone(),
        })
    }
}

struct Shared {
    targets: Mutex<HashMap<String, Target>>,
    /// Advertisements seen, by instance name
    adverts: Mutex<HashMap<String, Advert>>,
    kick: tokio::sync::Notify,
    on_change: Box<dyn Fn() + Send + Sync>,
    /// Browsing stops when it is dropped
    _mdns: mdns_sd::ServiceDaemon,
}

impl Shared {
    fn lock_targets(&self) -> std::sync::MutexGuard<'_, HashMap<String, Target>> {
        self.targets.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Default)]
struct Target {
    pairing: Option<PairingFile>,
    /// The attachment kept alive now
    attached: Option<Endpoint>,
    /// The id of the last attachment tried (whose heartbeat may be running)
    last_id: Option<u32>,
    /// An attempt or a held heartbeat
    task: Option<tokio::task::AbortHandle>,
    last_address: Option<SocketAddr>,
    retry_at: Option<Instant>,
    failures: u32,
    last_error: Option<String>,
}

/// One phone's advertisement
#[derive(Debug, Clone, PartialEq, Eq)]
struct Advert {
    identifier: Option<Vec<u8>>,
    auth_tags: Vec<Vec<u8>>,
    /// From the instance name `<MAC>@<…>`: a private, rotating address from iOS 26.4
    mac: Option<String>,
    /// IPv4 first; IPv6 with its interface
    addresses: Vec<SocketAddr>,
}

impl Advert {
    fn from_resolved(s: &mdns_sd::ResolvedService) -> Self {
        let props = s.get_properties();
        let auth_tags = props
            .iter()
            .filter(|p| p.key() == "authTag" || p.key().starts_with("authTag#"))
            .filter_map(|p| p.val().map(<[u8]>::to_vec))
            .collect();
        let mut addresses: Vec<SocketAddr> = s
            .get_addresses()
            .iter()
            .map(|a| match a {
                mdns_sd::ScopedIp::V6(v6) => SocketAddr::V6(SocketAddrV6::new(*v6.addr(), 0, 0, v6.scope_id().index)),
                other => SocketAddr::new(other.to_ip_addr(), 0),
            })
            .collect();
        addresses.sort_by_key(address_rank);
        Self {
            identifier: s.get_property_val("identifier").flatten().map(<[u8]>::to_vec),
            auth_tags,
            mac: s.get_fullname().split_once('@').map(|(mac, _)| mac.to_owned()),
            addresses,
        }
    }

    /// Published for this host's pairing with the phone `p` is the record of
    fn matches(&self, p: &PairingFile) -> bool {
        self.matches_pairing(&p.host_id, &p.wifi_mac_address)
    }

    /// By the auth tag for the pairing's `HostID`, else by the phone's Wi-Fi MAC address in the name
    fn matches_pairing(&self, host_id: &str, wifi_mac: &str) -> bool {
        if let Some(identifier) = &self.identifier
            && !self.auth_tags.is_empty()
        {
            let tags: Vec<&[u8]> = self.auth_tags.iter().map(Vec::as_slice).collect();
            if idevice::mdns::txt_record_matches(host_id.as_bytes(), identifier, &tags) {
                return true;
            }
        }
        self.mac.as_deref().is_some_and(|mac| !wifi_mac.is_empty() && mac.eq_ignore_ascii_case(wifi_mac))
    }
}

/// IPv4 before IPv6, routable IPv6 before link-local
fn address_rank(a: &SocketAddr) -> u8 {
    match a.ip() {
        IpAddr::V4(_) => 0,
        IpAddr::V6(v6) if !v6.is_unicast_link_local() => 1,
        IpAddr::V6(_) => 2,
    }
}

fn key(udid: &str) -> String {
    udid.to_ascii_uppercase()
}

/// mDNS's events, on its own thread: keeps [`Shared::adverts`] and kicks the manager when a phone shows up
fn browse(shared: &Shared, events: &mdns_sd::Receiver<mdns_sd::ServiceEvent>) {
    while let Ok(event) = events.recv() {
        match event {
            mdns_sd::ServiceEvent::ServiceResolved(s) => {
                let advert = Advert::from_resolved(&s);
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!("mDNS：{} 在 {:?}", "mDNS: {} at {:?}", s.get_fullname(), advert.addresses)
                );
                shared.adverts.lock().unwrap_or_else(|p| p.into_inner()).insert(s.get_fullname().to_owned(), advert);
                // a phone back on the network (woken, reconnected): try it now rather than at its next retry
                for t in shared.lock_targets().values_mut().filter(|t| t.task.is_none()) {
                    t.retry_at = None;
                }
                shared.kick.notify_one();
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, name) => {
                shared.adverts.lock().unwrap_or_else(|p| p.into_inner()).remove(&name);
            }
            _ => {}
        }
    }
}

/// Starts an attempt for every phone wanted that has none running and is due, then waits for the next one due or a
/// kick (a target or an advertisement changed, an attempt ended)
async fn manage(shared: Arc<Shared>) {
    loop {
        let now = Instant::now();
        let due: Vec<(String, bool)> = shared
            .lock_targets()
            .iter()
            .filter(|(_, t)| t.task.is_none() && t.retry_at.is_none_or(|at| at <= now))
            .map(|(udid, t)| (udid.clone(), t.pairing.is_some()))
            .collect();
        for (udid, has_pairing) in due {
            if !has_pairing {
                match read_pairing(&udid).await {
                    Ok(p) => {
                        if let Some(t) = shared.lock_targets().get_mut(&udid) {
                            t.pairing = Some(p);
                        }
                    }
                    Err(e) => {
                        shared.failed(&udid, None, format!("{e}"));
                        continue;
                    }
                }
            }
            try_attach(&shared, &udid);
        }
        let next = shared.lock_targets().values().filter(|t| t.task.is_none()).filter_map(|t| t.retry_at).min();
        let wait = next.map_or(RETRY_MAX, |at| at.saturating_duration_since(Instant::now()));
        tokio::select! {
            () = shared.kick.notified() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// From usbmuxd, or from its directory when it isn't running
async fn read_pairing(udid: &str) -> Result<PairingFile> {
    let from_mux = limit(ictl_l10n::text!("读配对记录", "read the pairing record"), crate::QUERY, async {
        Ok(crate::usbmuxd_addr().connect(0).await?.get_pair_record(udid).await?)
    })
    .await;
    match from_mux {
        Ok(p) => Ok(p),
        Err(e) => {
            let path = std::path::Path::new(LOCKDOWN_DIR).join(format!("{udid}.plist"));
            PairingFile::read_from_file(&path).map_err(|_| e)
        }
    }
}

/// Tries the address the phone advertises now, else the one it was reached at before
fn try_attach(shared: &Arc<Shared>, udid: &str) {
    let mut targets = shared.lock_targets();
    let Some(t) = targets.get_mut(udid) else { return };
    let Some(pairing) = t.pairing.clone() else { return };
    let advertised = shared
        .adverts
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .filter(|a| a.matches(&pairing))
        .flat_map(|a| a.addresses.first().copied())
        .next();
    let Some(address) = advertised.or(t.last_address) else { return };
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let ep = Endpoint { udid: udid.to_owned(), device_id: id, link: Link::Wifi, network_address: Some(address) };
    t.last_id = Some(id);
    t.last_address = Some(address);
    let task = tokio::spawn(keep_alive(shared.clone(), ep, pairing));
    t.task = Some(task.abort_handle());
}

/// Holds the phone's heartbeat for as long as it answers: it is listed from the moment the service starts
async fn keep_alive(shared: Arc<Shared>, ep: Endpoint, pairing: PairingFile) {
    let device = Device::build(&ep, Some(pairing));
    let started = limit(ictl_l10n::text!("开始保活", "start the heartbeat"), ATTACH, device.heartbeat()).await;
    let mut heartbeat = match started {
        Ok(h) => h,
        Err(e) => {
            if device.identity_failed() {
                // the pairing record may have been replaced (paired again): read it again next time
                if let Some(t) = shared.lock_targets().get_mut(&key(&ep.udid)) {
                    t.pairing = None;
                }
            }
            return shared.failed(&ep.udid, Some(ep.device_id), e.to_string());
        }
    };
    shared.attached(&ep);
    let mut interval = FIRST_INTERVAL;
    let lost = loop {
        match heartbeat.get_marco(interval + INTERVAL_SLACK).await {
            Ok(next) => interval = next.clamp(1, 60),
            Err(e) => break e,
        }
        if let Err(e) = heartbeat.send_polo().await {
            break e;
        }
    };
    shared.lost(&ep, lost.to_string());
}

impl Shared {
    fn attached(&self, ep: &Endpoint) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.attached = Some(ep.clone());
            t.failures = 0;
            t.last_error = None;
        }
        tracing::info!(
            "{}",
            ictl_l10n::log_trf!(
                "经 Wi-Fi 找到 {}（{}），已开始保活",
                "Found {} over Wi-Fi ({}), heartbeat started",
                ep.udid,
                ep.network_address.map(|a| a.ip().to_string()).unwrap_or_default()
            )
        );
        (self.on_change)();
    }

    /// An attempt failed (`id`: the attachment's, None before one was made): try again later
    fn failed(&self, udid: &str, id: Option<u32>, error: String) {
        let mut targets = self.lock_targets();
        let Some(t) = targets.get_mut(&key(udid)).filter(|t| id.is_none() || t.last_id == id) else { return };
        t.task = None;
        t.failures = t.failures.saturating_add(1);
        t.retry_at = Some(Instant::now() + backoff(t.failures));
        tracing::debug!(
            "{}",
            ictl_l10n::log_trf!(
                "经 Wi-Fi 连 {udid} 失败（第 {} 次）：{error}",
                "Reaching {udid} over Wi-Fi failed (attempt {}): {error}",
                t.failures
            )
        );
        t.last_error = Some(error);
        drop(targets);
        self.kick.notify_one();
    }

    /// The heartbeat of a phone that was listed stopped: it is gone (asleep, off the network)
    fn lost(&self, ep: &Endpoint, error: String) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.task = None;
            t.attached = None;
            t.failures = 1;
            t.retry_at = Some(Instant::now() + RETRY_MIN);
            t.last_error = Some(error.clone());
        }
        tracing::info!(
            "{}",
            ictl_l10n::log_trf!(
                "经 Wi-Fi 和 {} 的保活断了：{error}",
                "Lost the heartbeat to {} over Wi-Fi: {error}",
                ep.udid
            )
        );
        (self.on_change)();
        self.kick.notify_one();
    }
}

fn backoff(failures: u32) -> Duration {
    RETRY_MIN.saturating_mul(1 << failures.saturating_sub(1).min(5)).min(RETRY_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advert(identifier: &[u8], tags: Vec<Vec<u8>>, mac: Option<&str>) -> Advert {
        Advert {
            identifier: Some(identifier.to_vec()),
            auth_tags: tags,
            mac: mac.map(str::to_owned),
            addresses: vec!["192.168.10.31:0".parse().unwrap()],
        }
    }

    fn tag(host_id: &str, identifier: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .encode(idevice::mdns::derive_auth_tag(host_id.as_bytes(), identifier))
            .into_bytes()
    }

    #[test]
    fn a_phone_is_recognised_by_the_auth_tag_it_publishes_for_this_hosts_pairing() {
        const MAC: &str = "aa:bb:cc:dd:ee:ff";
        // private, rotating MAC in the name (iOS 26.4+): only the tag tells
        let a =
            advert(b"ident-1", vec![tag("HOST-C", b"ident-1"), tag("HOST-A", b"ident-1")], Some("02:11:22:33:44:55"));
        assert!(a.matches_pairing("HOST-A", MAC));
        assert!(!a.matches_pairing("HOST-B", MAC));
        // a tag for another identifier doesn't count
        let replayed = advert(b"ident-2", vec![tag("HOST-A", b"ident-1")], None);
        assert!(!replayed.matches_pairing("HOST-A", MAC));
    }

    #[test]
    fn before_ios_26_4_the_mac_address_in_the_instance_name_tells() {
        let a =
            Advert { identifier: None, auth_tags: Vec::new(), ..advert(b"", Vec::new(), Some("aa:bb:cc:dd:ee:ff")) };
        assert!(a.matches_pairing("HOST-A", "AA:BB:CC:DD:EE:FF"));
        let none = Advert { mac: None, ..a.clone() };
        assert!(!none.matches_pairing("HOST-A", "AA:BB:CC:DD:EE:FF"));
        // a record without a MAC matches no name
        assert!(!a.matches_pairing("HOST-A", ""));
    }

    #[test]
    fn ipv4_is_tried_before_ipv6_and_link_local_last() {
        let mut addresses: Vec<SocketAddr> = vec![
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 0, 0, 3)),
            "[2001:db8::1]:0".parse().unwrap(),
            "192.168.10.31:0".parse().unwrap(),
        ];
        addresses.sort_by_key(address_rank);
        assert_eq!(addresses[0], "192.168.10.31:0".parse().unwrap());
        assert_eq!(addresses[1], "[2001:db8::1]:0".parse().unwrap());
        // the interface stays with a link-local address: without it the connection has nowhere to go
        assert!(matches!(addresses[2], SocketAddr::V6(v6) if v6.scope_id() == 3));
    }

    #[test]
    fn retries_back_off_up_to_the_limit() {
        assert_eq!(backoff(1), RETRY_MIN);
        assert_eq!(backoff(2), RETRY_MIN * 2);
        assert_eq!(backoff(4), RETRY_MIN * 8);
        assert_eq!(backoff(10), RETRY_MAX);
        assert_eq!(backoff(u32::MAX), RETRY_MAX);
    }
}
