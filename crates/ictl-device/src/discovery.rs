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
//! An advertisement is unauthenticated multicast: anyone on the network can replay one. It only says which addresses
//! to try; the phone is authenticated by the TLS check. So every address of every matching advertisement is tried in
//! turn (the newest first), one that leads elsewhere costs a failed handshake, and the pairing record is never given
//! up because of one.
//!
//! One heartbeat per phone and host: a phone this process found is kept alive by this process only.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use idevice::pairing_file::PairingFile;

use crate::{Device, DeviceError, Endpoint, Link, Result, limit};

const SERVICE: &str = "_apple-mobdev2._tcp.local.";
/// The first id given to a phone found here: far above usbmuxd's, which count up from 1, so one listing never has
/// two the same. Each attachment gets a new one, which is how the daemon tells a reconnection from the same session
const FIRST_ID: u32 = 0x7000_0000;
/// Waiting after every address of a phone failed, or after it was lost: doubles from the first to the last
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Connecting, the paired TLS session and starting the heartbeat service
const ATTACH: Duration = Duration::from_secs(10);
/// The phone's first heartbeat interval before it says one (it says 10 s)
const FIRST_INTERVAL: u64 = 10;
/// A heartbeat this much later than the interval the phone gave means it is gone
const INTERVAL_SLACK: u64 = 5;
/// Advertisements kept: any host can send them, under any name. The oldest goes first
const MAX_ADVERTS: usize = 64;
/// The same advertisement seen again after this long is the phone back (woken): it is tried at once
const READVERTISED: Duration = RETRY_MAX;
/// Where Linux's usbmuxd keeps pairing records: read directly while usbmuxd isn't running
const LOCKDOWN_DIR: &str = "/var/lib/lockdown";
/// A pairing record is a few KiB
const PAIRING_MAX: u64 = 64 * 1024;

static DISCOVERY: OnceLock<Discovery> = OnceLock::new();
static NEXT_ID: AtomicU32 = AtomicU32::new(FIRST_ID);
/// Numbers each read of a pairing record: only the latest one for a phone may store what it read
static NEXT_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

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
    let targets = shared.lock_targets();
    let t = targets.get(&key(&ep.udid))?;
    (t.last_id == Some(ep.device_id)).then(|| t.pairing.clone()).flatten()
}

/// Whether `ep` is a phone this process found and keeps alive (not one usbmuxd lists)
pub fn owns(ep: &Endpoint) -> bool {
    get().is_some_and(|d| d.0.lock_targets().get(&key(&ep.udid)).is_some_and(|t| t.last_id == Some(ep.device_id)))
}

pub struct Discovery(Arc<Shared>);

/// What [`Discovery`] knows of one phone, for `doctor`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Its heartbeat is held: it is listed
    pub reachable: bool,
    /// It advertises itself on the network now
    pub advertised: bool,
    /// The address being tried, else the one it was last held at
    pub address: Option<SocketAddr>,
    /// Why the last attempt failed, or why it was lost
    pub last_error: Option<String>,
}

impl Discovery {
    /// The phones to look for and keep alive (the ones Wi-Fi control is on for). The others are let go of at once
    pub fn set_targets<'a>(&self, udids: impl IntoIterator<Item = &'a str>) {
        let mut wanted: Vec<(String, &str)> = udids.into_iter().map(|u| (key(u), u)).collect();
        let mut keys = std::collections::HashSet::new();
        wanted.retain(|(k, _)| keys.insert(k.clone()));
        let mut changed = false;
        {
            let mut targets = self.0.lock_targets();
            if targets.len() == wanted.len() && wanted.iter().all(|(k, _)| targets.contains_key(k)) {
                return;
            }
            targets.retain(|k, t| {
                let keep = wanted.iter().any(|(w, _)| w == k);
                if !keep {
                    if let Some(task) = t.task.take() {
                        task.abort();
                    }
                    changed |= t.attached.is_some();
                }
                keep
            });
            for (k, udid) in wanted {
                targets.entry(k).or_insert_with(|| Target::new(udid));
            }
        }
        if changed {
            (self.0.on_change)();
        }
        self.0.kick.notify_one();
    }

    /// Wi-Fi control was turned on again for `udid` (over USB, maybe after pairing again): its pairing record is read
    /// anew and it is tried at once
    pub fn refresh(&self, udid: &str) {
        if let Some(t) = self.0.lock_targets().get_mut(&key(udid)) {
            t.reread_pairing = true;
            t.retry_at = None;
            t.tried.clear();
            t.failures = 0;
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
        let advertised = t.pairing.as_ref().is_some_and(|p| self.0.lock_adverts().values().any(|a| a.matches(p)));
        Some(Report {
            reachable: t.attached.is_some(),
            advertised,
            address: t.trying.or(t.reached),
            last_error: t.last_error.clone(),
        })
    }
}

struct Shared {
    /// By upper-case UDID. Lock order: `targets`, then `adverts`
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

    fn lock_adverts(&self) -> std::sync::MutexGuard<'_, HashMap<String, Advert>> {
        self.adverts.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct Target {
    /// As Wi-Fi control was turned on for it: usbmuxd and its files are case-sensitive
    udid: String,
    pairing: Option<PairingFile>,
    /// Read the pairing record again before the next attempt, keeping this one should that fail. Cleared when the read
    /// starts: set again meanwhile (`wifi on`), it is read once more after
    reread_pairing: bool,
    /// The read of the pairing record started last ([`NEXT_READ`])
    pairing_read: u64,
    /// The attachment kept alive now
    attached: Option<Endpoint>,
    /// The id of the last attachment tried (whose heartbeat may be running)
    last_id: Option<u32>,
    /// Reading the pairing record, an attempt, or a held heartbeat
    task: Option<tokio::task::AbortHandle>,
    trying: Option<SocketAddr>,
    /// Where it was last held: tried after the advertised addresses
    reached: Option<SocketAddr>,
    /// The addresses that failed since the last round began
    tried: Vec<SocketAddr>,
    retry_at: Option<Instant>,
    /// Rounds failed (or heartbeats lost before one exchange) in a row
    failures: u32,
    last_error: Option<String>,
}

impl Target {
    fn new(udid: &str) -> Self {
        Self {
            udid: udid.to_owned(),
            pairing: None,
            reread_pairing: false,
            pairing_read: 0,
            attached: None,
            last_id: None,
            task: None,
            trying: None,
            reached: None,
            tried: Vec::new(),
            retry_at: None,
            failures: 0,
            last_error: None,
        }
    }

    fn back_off(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(Instant::now() + backoff(self.failures));
    }
}

/// One phone's advertisement
#[derive(Debug, Clone, PartialEq, Eq)]
struct Advert {
    identifier: Option<Vec<u8>>,
    auth_tags: Vec<Vec<u8>>,
    /// From the instance name `<MAC>@<…>`: a private, rotating address from iOS 26.4
    mac: Option<String>,
    /// Usable ones only, IPv4 first; a link-local IPv6 one with its interface
    addresses: Vec<SocketAddr>,
    seen: Instant,
}

impl Advert {
    fn from_resolved(s: &mdns_sd::ResolvedService) -> Self {
        let props = s.get_properties();
        let auth_tags =
            props.iter().filter(|p| is_auth_tag_key(p.key())).filter_map(|p| p.val().map(<[u8]>::to_vec)).collect();
        let addresses: Vec<SocketAddr> = s
            .get_addresses()
            .iter()
            .filter_map(|a| match a {
                mdns_sd::ScopedIp::V6(v6) => usable(IpAddr::V6(*v6.addr()), v6.scope_id().index),
                other => usable(other.to_ip_addr(), 0),
            })
            .collect();
        Self {
            identifier: s.get_property_val("identifier").flatten().map(<[u8]>::to_vec),
            auth_tags,
            mac: s.get_fullname().split_once('@').map(|(mac, _)| mac.to_owned()),
            addresses: ordered(addresses),
            seen: Instant::now(),
        }
    }

    /// Says something new compared with `old` (the same name seen before)
    fn differs_from(&self, old: &Self) -> bool {
        self.addresses != old.addresses
            || self.auth_tags != old.auth_tags
            || self.identifier != old.identifier
            || self.seen.duration_since(old.seen) >= READVERTISED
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

/// TXT keys are case-insensitive (RFC 6763 6.4): `authTag`, or `authTag#<n>` when there are several
fn is_auth_tag_key(k: &str) -> bool {
    k.eq_ignore_ascii_case("authTag") || k.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("authTag#"))
}

/// An address a phone can be reached at, as advertised: not loopback, unspecified, multicast or broadcast; the
/// interface kept for a link-local IPv6 address only (which is useless without it), dropped for others (BSD rejects a
/// scope on them)
fn usable(ip: IpAddr, scope: u32) -> Option<SocketAddr> {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    match ip {
        IpAddr::V4(v4) if v4.is_broadcast() => None,
        IpAddr::V4(_) => Some(SocketAddr::new(ip, 0)),
        IpAddr::V6(v6) if v6.is_unicast_link_local() => {
            (scope != 0).then(|| SocketAddr::V6(SocketAddrV6::new(v6, 0, 0, scope)))
        }
        IpAddr::V6(v6) => Some(SocketAddr::V6(SocketAddrV6::new(v6, 0, 0, 0))),
    }
}

/// By [`address_rank`], then by address: the same order every time, and each address once
fn ordered(mut addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addresses.sort_by_key(|a| (address_rank(a), *a));
    addresses.dedup();
    addresses
}

/// IPv4 before IPv6, routable IPv6 before link-local
fn address_rank(a: &SocketAddr) -> u8 {
    match a.ip() {
        IpAddr::V4(_) => 0,
        IpAddr::V6(v6) if !v6.is_unicast_link_local() => 1,
        IpAddr::V6(_) => 2,
    }
}

/// Where to look for the phone `pairing` is the record of: every address of every advertisement that matches it, the
/// newest advertisement first (a replayed or stale one can't hide the phone's own), then where it was last held
fn candidates<'a>(
    adverts: impl IntoIterator<Item = &'a Advert>,
    pairing: (&str, &str),
    reached: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    let mut matching: Vec<&Advert> = adverts.into_iter().filter(|a| a.matches_pairing(pairing.0, pairing.1)).collect();
    matching.sort_by_key(|a| std::cmp::Reverse(a.seen));
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in matching.into_iter().flat_map(|a| a.addresses.iter().copied()).chain(reached) {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

fn key(udid: &str) -> String {
    udid.to_ascii_uppercase()
}

/// What a UDID can be (the 40-digit hex of old phones, `00008130-…` of new ones): letters, digits and `-`, so one
/// read from settings can't name a path elsewhere
pub fn is_valid_udid(udid: &str) -> bool {
    valid_udid(udid)
}

/// Whether this host already has a lockdown pairing record for `udid` (via usbmuxd or `/var/lib/lockdown`)
pub async fn has_pairing_record(udid: &str) -> bool {
    valid_udid(udid) && read_pairing(udid).await.is_ok()
}

fn valid_udid(udid: &str) -> bool {
    !udid.is_empty() && udid.len() <= 64 && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// mDNS's events, on its own thread: keeps [`Shared::adverts`], and has a phone tried at once when an advertisement
/// for it is new or says something new
fn browse(shared: &Shared, events: &mdns_sd::Receiver<mdns_sd::ServiceEvent>) {
    while let Ok(event) = events.recv() {
        match event {
            mdns_sd::ServiceEvent::ServiceResolved(s) => {
                let name = s.get_fullname().to_owned();
                let advert = Advert::from_resolved(&s);
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!("mDNS：{} 在 {:?}", "mDNS: {} at {:?}", name, advert.addresses)
                );
                let news = {
                    let mut adverts = shared.lock_adverts();
                    let news = adverts.get(&name).is_none_or(|old| advert.differs_from(old));
                    if !adverts.contains_key(&name) && adverts.len() >= MAX_ADVERTS {
                        let oldest = adverts.iter().min_by_key(|(_, a)| a.seen).map(|(n, _)| n.clone());
                        if let Some(oldest) = oldest {
                            adverts.remove(&oldest);
                        }
                    }
                    // a repeat keeps the time it was first seen: not newer than one that says something new
                    let seen = adverts.get(&name).filter(|_| !news).map_or(advert.seen, |old| old.seen);
                    adverts.insert(name, Advert { seen, ..advert.clone() });
                    news
                };
                if !news {
                    continue;
                }
                let mut woken = false;
                for t in shared.lock_targets().values_mut().filter(|t| t.task.is_none()) {
                    if t.pairing.as_ref().is_some_and(|p| advert.matches(p)) {
                        t.retry_at = None;
                        t.tried.clear();
                        woken = true;
                    }
                }
                if woken {
                    shared.kick.notify_one();
                }
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, name) => {
                shared.lock_adverts().remove(&name);
            }
            _ => {}
        }
    }
}

/// Starts what is due for every phone wanted that has nothing running: reading its pairing record (each on its own,
/// so a stuck usbmuxd holds up no other phone), or an attempt at its next address. Then waits for the next one due or
/// a kick (a target or an advertisement changed, something ended)
async fn manage(shared: Arc<Shared>) {
    loop {
        let now = Instant::now();
        let mut attach = Vec::new();
        {
            let mut targets = shared.lock_targets();
            for (k, t) in targets.iter_mut() {
                if t.task.is_some() || t.retry_at.is_some_and(|at| at > now) {
                    continue;
                }
                if t.pairing.is_none() || t.reread_pairing {
                    t.reread_pairing = false;
                    t.pairing_read = NEXT_READ.fetch_add(1, Ordering::Relaxed);
                    let task = tokio::spawn(load_pairing(shared.clone(), k.clone(), t.udid.clone(), t.pairing_read));
                    t.task = Some(task.abort_handle());
                } else {
                    attach.push(k.clone());
                }
            }
        }
        for k in attach {
            try_attach(&shared, &k);
        }
        let next = shared.lock_targets().values().filter(|t| t.task.is_none()).filter_map(|t| t.retry_at).min();
        let wait = next.map_or(RETRY_MAX, |at| at.saturating_duration_since(Instant::now()));
        tokio::select! {
            () = shared.kick.notified() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Reads the pairing record for the target `k`. A failure keeps the record it had: losing it, with usbmuxd gone and
/// its directory unreadable, would lose the phone until it is plugged in again
async fn load_pairing(shared: Arc<Shared>, k: String, udid: String, read_id: u64) {
    let read = read_pairing(&udid).await;
    {
        let mut targets = shared.lock_targets();
        // a read for a phone let go of (and wanted again) meanwhile is not this one's
        let Some(t) = targets.get_mut(&k).filter(|t| t.pairing_read == read_id) else { return };
        t.task = None;
        match read {
            Ok(p) => t.pairing = Some(p),
            Err(e) => {
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "读 {udid} 的配对记录失败：{e}",
                        "Reading the pairing record of {udid} failed: {e}"
                    )
                );
                if t.pairing.is_none() {
                    t.back_off();
                }
                t.last_error = Some(e.to_string());
            }
        }
    }
    shared.kick.notify_one();
}

/// From usbmuxd; from its directory only when it is the system's usbmuxd and it isn't running
async fn read_pairing(udid: &str) -> Result<PairingFile> {
    let system_mux = std::env::var_os("USBMUXD_SOCKET_ADDRESS").is_none();
    let from_mux = limit(ictl_l10n::text!("读配对记录", "read the pairing record"), crate::QUERY, async {
        match crate::usbmuxd_addr().connect(0).await {
            Ok(mut mux) => Ok(Some(mux.get_pair_record(udid).await?)),
            Err(e) if system_mux && crate::endpoint::mux_absent(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    })
    .await?;
    match from_mux {
        Some(p) => Ok(p),
        None => read_lockdown_file(Path::new(LOCKDOWN_DIR), udid).map_err(|e| {
            DeviceError::Idevice(ictl_l10n::trf!(
                "usbmuxd 没在运行，直接读 {LOCKDOWN_DIR} 里的配对记录失败：{e}",
                "usbmuxd isn't running and reading the pairing record from {LOCKDOWN_DIR} failed: {e}"
            ))
        }),
    }
}

/// `<dir>/<udid>.plist`, the name matched regardless of case; not through a link, and only a small file
fn read_lockdown_file(dir: &Path, udid: &str) -> std::result::Result<PairingFile, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if !valid_udid(udid) {
        return Err(ictl_l10n::trf!("不是 UDID：{udid}", "not a UDID: {udid}"));
    }
    let wanted = format!("{udid}.plist");
    let mut path = dir.join(&wanted);
    if !path.exists()
        && let Ok(entries) = std::fs::read_dir(dir)
        && let Some(found) =
            entries.flatten().find(|e| e.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(&wanted)))
    {
        path = found.path();
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(PAIRING_MAX + 1).read_to_end(&mut bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > PAIRING_MAX {
        return Err(format!("{}: > {PAIRING_MAX} bytes", path.display()));
    }
    PairingFile::from_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Tries the phone's next address not tried this round. When every one has failed, the round is over: it waits
/// longer each time. With none known yet, it waits for an advertisement
fn try_attach(shared: &Arc<Shared>, k: &str) {
    let mut targets = shared.lock_targets();
    let Some(t) = targets.get_mut(k) else { return };
    let Some(pairing) = t.pairing.clone() else { return };
    let cands = candidates(shared.lock_adverts().values(), (&pairing.host_id, &pairing.wifi_mac_address), t.reached);
    let Some(address) = cands.iter().copied().find(|a| !t.tried.contains(a)) else {
        if t.tried.is_empty() {
            t.retry_at = Some(Instant::now() + RETRY_MAX);
        } else {
            t.tried.clear();
            t.back_off();
        }
        return;
    };
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let ep = Endpoint { udid: t.udid.clone(), device_id: id, link: Link::Wifi, network_address: Some(address) };
    t.last_id = Some(id);
    t.trying = Some(address);
    let task = tokio::spawn(keep_alive(shared.clone(), ep, pairing));
    t.task = Some(task.abort_handle());
}

/// Holds the phone's heartbeat for as long as it answers: it is listed from the moment the service starts
async fn keep_alive(shared: Arc<Shared>, ep: Endpoint, pairing: PairingFile) {
    let device = Device::build(&ep, Some(pairing));
    let started = limit(ictl_l10n::text!("开始保活", "start the heartbeat"), ATTACH, device.heartbeat()).await;
    let mut heartbeat = match started {
        Ok(h) => h,
        Err(e) => return shared.failed(&ep, e.to_string(), device.identity_failed()),
    };
    shared.attached(&ep);
    let mut interval = FIRST_INTERVAL;
    let mut steady = false;
    let lost = loop {
        match heartbeat.get_marco(interval + INTERVAL_SLACK).await {
            Ok(next) => interval = next.clamp(1, 60),
            Err(e) => break e,
        }
        if let Err(e) = heartbeat.send_polo().await {
            break e;
        }
        if !steady {
            steady = true;
            shared.steady(&ep);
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
            t.reached = ep.network_address;
            t.trying = None;
            t.tried.clear();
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

    /// One heartbeat exchanged: the phone is really there, so losing it later starts the waits over. Not before: a
    /// phone that takes the connection and drops it at once (asleep) must not be retried every 2 s
    fn steady(&self, ep: &Endpoint) {
        if let Some(t) = self.lock_targets().get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) {
            t.failures = 0;
        }
    }

    /// An attempt at one address failed: the next one is tried at once. One that answered with another identity
    /// (the address reused, or an advertisement replayed) is no longer where the phone was held, and has its pairing
    /// record read again (it may have been paired again) without dropping the one it has
    fn failed(&self, ep: &Endpoint, error: String, identity: bool) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.task = None;
            t.trying = None;
            t.tried.extend(ep.network_address);
            if identity {
                t.reread_pairing = true;
                if t.reached == ep.network_address {
                    t.reached = None;
                }
            }
            t.retry_at = None;
            tracing::debug!(
                "{}",
                ictl_l10n::log_trf!(
                    "经 Wi-Fi 连 {}（{:?}）失败：{error}",
                    "Reaching {} over Wi-Fi ({:?}) failed: {error}",
                    ep.udid,
                    ep.network_address
                )
            );
            t.last_error = Some(error);
        }
        self.kick.notify_one();
    }

    /// The heartbeat of a phone that was listed stopped: it is gone (asleep, off the network)
    fn lost(&self, ep: &Endpoint, error: String) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.task = None;
            t.attached = None;
            t.back_off();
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
            seen: Instant::now(),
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
        // TXT keys are case-insensitive
        assert!(is_auth_tag_key("authTag") && is_auth_tag_key("AUTHTAG") && is_auth_tag_key("authtag#2"));
        assert!(!is_auth_tag_key("auth") && !is_auth_tag_key("authTags"));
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
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let link_local = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 0, 0, 3));
        // in whatever order mDNS gives them, repeated (one per interface it was heard on) apart from each other
        let addresses = ordered(vec![
            link_local,
            a("192.168.10.32:0"),
            a("[2001:db8::1]:0"),
            a("192.168.10.31:0"),
            link_local,
            a("192.168.10.32:0"),
        ]);
        assert_eq!(addresses, [a("192.168.10.31:0"), a("192.168.10.32:0"), a("[2001:db8::1]:0"), link_local]);
        // the interface stays with a link-local address: without it the connection has nowhere to go
        assert!(matches!(addresses[3], SocketAddr::V6(v6) if v6.scope_id() == 3));
    }

    #[test]
    fn only_addresses_a_phone_can_have_are_kept_and_only_link_local_ones_keep_their_interface() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for bad in ["127.0.0.1", "0.0.0.0", "224.0.0.251", "255.255.255.255", "::1", "::", "ff02::fb"] {
            assert_eq!(usable(ip(bad), 2), None, "{bad}");
        }
        assert_eq!(usable(ip("192.168.10.31"), 2), Some("192.168.10.31:0".parse().unwrap()));
        assert!(matches!(usable(ip("2001:db8::1"), 2), Some(SocketAddr::V6(v6)) if v6.scope_id() == 0));
        assert!(matches!(usable(ip("fe80::1"), 2), Some(SocketAddr::V6(v6)) if v6.scope_id() == 2));
        // link-local with no interface: nowhere to send it
        assert_eq!(usable(ip("fe80::1"), 0), None);
    }

    #[test]
    fn every_address_of_every_matching_advertisement_is_a_candidate_the_newest_first() {
        let mine = |addresses: &[&str], age: u64| Advert {
            identifier: None,
            auth_tags: Vec::new(),
            mac: Some("aa:bb:cc:dd:ee:ff".into()),
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            seen: Instant::now() - Duration::from_secs(age),
        };
        let other = Advert { mac: Some("11:22:33:44:55:66".into()), ..mine(&["10.0.0.9:0"], 0) };
        // a stale (or replayed) advertisement, older, can't hide the phone's own
        let stale = mine(&["192.168.10.99:0"], 120);
        let fresh = mine(&["192.168.10.31:0", "[2001:db8::1]:0"], 1);
        let held: SocketAddr = "192.168.10.31:0".parse().unwrap();
        let reached = Some(held);
        let got = candidates([&stale, &other, &fresh], ("HOST", "AA:BB:CC:DD:EE:FF"), reached);
        let want: Vec<SocketAddr> =
            ["192.168.10.31:0", "[2001:db8::1]:0", "192.168.10.99:0"].iter().map(|a| a.parse().unwrap()).collect();
        assert_eq!(got, want);
        // with nothing advertised, where it was last held
        assert_eq!(candidates([&other], ("HOST", "AA:BB:CC:DD:EE:FF"), reached), vec![held]);
    }

    #[test]
    fn an_advertisement_counts_as_news_when_it_changed_or_comes_back_after_a_while() {
        let old = advert(b"id", Vec::new(), None);
        let same = Advert { seen: old.seen + Duration::from_secs(1), ..old.clone() };
        assert!(!same.differs_from(&old));
        let moved = Advert { addresses: vec!["192.168.10.32:0".parse().unwrap()], ..same.clone() };
        assert!(moved.differs_from(&old));
        let back = Advert { seen: old.seen + READVERTISED, ..old.clone() };
        assert!(back.differs_from(&old));
    }

    #[test]
    fn a_pairing_record_is_read_from_the_directory_only_for_a_udid_and_not_through_a_link() {
        let dir = std::env::temp_dir().join(format!("ictl-lockdown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let long = "A".repeat(65);
        for bad in ["", "../etc/passwd", "a/b", "x.plist", long.as_str()] {
            assert!(read_lockdown_file(&dir, bad).unwrap_err().contains("UDID"), "{bad}");
        }
        // a link isn't followed
        std::os::unix::fs::symlink("/etc/hostname", dir.join("00008130-AAAA.plist")).unwrap();
        assert!(!read_lockdown_file(&dir, "00008130-AAAA").unwrap_err().contains("UDID"));
        // too big to be one
        std::fs::write(dir.join("00008130-BBBB.plist"), vec![b' '; PAIRING_MAX as usize + 1]).unwrap();
        assert!(read_lockdown_file(&dir, "00008130-bbbb").unwrap_err().contains("bytes"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(valid_udid("00008130-0019295E012B803A") && valid_udid("0123456789abcdef0123456789abcdef01234567"));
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
