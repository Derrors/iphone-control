//! Finding Wi-Fi phones without usbmuxd's help, and keeping them reachable (docs/dev/wifi.md 8.4).
//!
//! Linux's usbmuxd lists USB devices only, and exits once the last phone is unplugged. For the phones Wi-Fi control
//! is on for ([`Discovery::set_targets`]) this browses Bonjour `_apple-mobdev2._tcp`, recognises a phone by the
//! `authTag` it publishes for this host's pairing record (iOS 26.4 and later; before, by the Wi-Fi MAC address in the
//! instance name), and holds lockdown's heartbeat to it: without one the phone closes, within seconds, every
//! service it starts for this host. While the heartbeat lives the phone is listed by [`crate::list_endpoints_with`]
//! as a Wi-Fi endpoint, and [`crate::Device::from_endpoint_with`] reaches it straight at its address over paired,
//! pinned TLS with the pairing record kept here, as it does the network devices macOS's usbmuxd lists.
//!
//! An advertisement is unauthenticated multicast: anyone on the network can replay one. It only says which addresses
//! to try; the phone is authenticated by the TLS check. Candidate addresses are raced with Happy Eyeballs (RFC 8305)
//! staggering across IPv4/IPv6 families so a blackholed address never stalls discovery for a full timeout; the first
//! candidate that completes paired TLS AND the initial Marco/Polo heartbeat exchange wins, and every losing probe is
//! cancelled immediately. A phone that drops before its first Marco/Polo never flaps the daemon's endpoint list.
//!
//! One heartbeat per phone and host: [`Discovery`] is an owned handle (no process-global `OnceLock`), cleanly stopping
//! its mDNS browser and background heartbeat tasks when dropped.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use idevice::heartbeat::HeartbeatClient;
use idevice::pairing_file::PairingFile;
use idevice::{HeartbeatError, IdeviceError};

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
/// Upper bound on sending a `Polo` reply so a half-open Wi-Fi socket cannot wedge the heartbeat task
const POLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Stagger delay between Happy Eyeballs candidates: each probe performs TCP + paired Lockdown TLS +
/// `StartService(heartbeat)` + Heartbeat TLS + the first Marco/Polo (~300-800 ms on healthy Wi-Fi), so waiting 1.2 s
/// avoids spawning a redundant concurrent heartbeat on healthy dual-stack phones while still beating a 10 s blackhole
/// by ~8x (and fast failures like ECONNREFUSED kick off the next candidate immediately).
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(1200);
/// Cap concurrent probes per target so a spoofed mDNS burst with many IPs cannot spawn unbounded handshakes
const MAX_CONCURRENT_ATTEMPTS: usize = 4;
/// The phone's first heartbeat interval before it says one (it says 10 s)
const FIRST_INTERVAL: u64 = 10;
/// A heartbeat this much later than the interval the phone gave means it is gone
const INTERVAL_SLACK: u64 = 5;
/// Advertisements kept: any host can send them, under any name. The oldest goes first
const MAX_ADVERTS: usize = 64;
/// The same advertisement seen again after this long is the phone back (woken): it is tried at once
const READVERTISED: Duration = RETRY_MAX;
/// Where Linux's usbmuxd keeps pairing records: read directly while usbmuxd isn't running
#[cfg(unix)]
const LOCKDOWN_DIR: &str = "/var/lib/lockdown";
/// Where Apple's service keeps them on Windows
#[cfg(windows)]
const LOCKDOWN_DIR: &str = r"C:\ProgramData\Apple\Lockdown";
/// A pairing record is a few KiB
const PAIRING_MAX: u64 = 64 * 1024;

/// Structured reason why a Wi-Fi discovery attempt failed or an active heartbeat session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostReason {
    /// Pairing record could not be read from usbmuxd or `/var/lib/lockdown`.
    PairingUnavailable(String),
    /// Paired TLS identity verification failed (device certificate mismatch or rotated pairing).
    IdentityFailed(String),
    /// TCP connect, TLS handshake, or heartbeat start failed/timed out before the first Marco/Polo exchange.
    AttachFailed(String),
    /// Waiting for the phone's `Marco` ping timed out (phone asleep or off the network).
    MarcoTimeout(String),
    /// Phone sent `SleepyTime` before disconnecting.
    SleepyTime,
    /// Sending our `Polo` reply failed or timed out (half-open/dead Wi-Fi socket).
    PoloFailed(String),
    /// Phone closed or errored the heartbeat stream.
    Disconnected(String),
}

impl LostReason {
    pub fn is_identity_failure(&self) -> bool {
        matches!(self, Self::IdentityFailed(_))
    }

    /// Priority when summarizing multiple failed candidates in a Happy Eyeballs round (higher = more actionable).
    fn priority(&self) -> u8 {
        match self {
            Self::IdentityFailed(_) => 6,
            Self::SleepyTime => 5,
            Self::PoloFailed(_) => 4,
            Self::MarcoTimeout(_) => 3,
            Self::Disconnected(_) => 2,
            Self::AttachFailed(_) => 1,
            Self::PairingUnavailable(_) => 0,
        }
    }
}

impl fmt::Display for LostReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PairingUnavailable(d) => write!(f, "pairing unavailable: {d}"),
            Self::IdentityFailed(d) => write!(f, "identity verification failed: {d}"),
            Self::AttachFailed(d) => write!(f, "attach failed: {d}"),
            Self::MarcoTimeout(d) => write!(f, "heartbeat Marco timeout: {d}"),
            Self::SleepyTime => f.write_str("device went to sleep (SleepyTime)"),
            Self::PoloFailed(d) => write!(f, "heartbeat Polo failed: {d}"),
            Self::Disconnected(d) => write!(f, "heartbeat disconnected: {d}"),
        }
    }
}

/// Owned handle to a running Wi-Fi Bonjour discovery and heartbeat supervisor.
///
/// Cloning shares the same underlying supervisor; dropping the last handle cleanly shuts down the mDNS browser
/// thread, the manager task, and all active heartbeat tasks.
#[derive(Clone)]
pub struct Discovery(Arc<DiscoveryInner>);

struct DiscoveryInner {
    shared: Arc<Shared>,
    manager: tokio::task::AbortHandle,
    mdns: Option<mdns_sd::ServiceDaemon>,
}

/// Bounded retry policy for `mdns_sd::ServiceDaemon::shutdown()` when its command queue is momentarily full
/// (`mdns_sd::Error::Again`), preventing a leaked `ictl-mdns` thread on drop while keeping drop latency bounded.
const MDNS_SHUTDOWN_ATTEMPTS: usize = 8;
const MDNS_SHUTDOWN_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Retries `shutdown` only on [`mdns_sd::Error::Again`] up to `max_attempts` total attempts, sleeping `retry_delay`
/// between retries. Any `Ok` or non-`Again` error returns immediately without sleeping.
fn shutdown_mdns_with_retry<T, F, S>(
    max_attempts: usize,
    retry_delay: Duration,
    mut shutdown: F,
    mut sleep: S,
) -> std::result::Result<T, mdns_sd::Error>
where
    F: FnMut() -> std::result::Result<T, mdns_sd::Error>,
    S: FnMut(Duration),
{
    let max_attempts = max_attempts.max(1);
    for attempt in 0..max_attempts {
        match shutdown() {
            Err(mdns_sd::Error::Again) if attempt + 1 < max_attempts => sleep(retry_delay),
            other => return other,
        }
    }
    unreachable!("loop always returns on the final attempt")
}

impl Drop for DiscoveryInner {
    fn drop(&mut self) {
        self.manager.abort();
        {
            let mut targets = self.shared.lock_targets();
            for t in targets.values_mut() {
                t.abort_all();
            }
            // Clear targets so an in-flight probe/heartbeat or pairing read that was waiting for the lock cannot
            // write back `t.attached` or invoke `on_change` after shutdown.
            targets.clear();
        }
        if let Some(mdns) = self.mdns.take()
            && let Err(e) = shutdown_mdns_with_retry(
                MDNS_SHUTDOWN_ATTEMPTS,
                MDNS_SHUTDOWN_RETRY_DELAY,
                || mdns.shutdown(),
                std::thread::sleep,
            )
            && !matches!(e, mdns_sd::Error::DaemonShutdown)
        {
            tracing::debug!("mDNS shutdown failed after retries: {e}");
        }
    }
}

/// What [`Discovery`] knows of one phone, for `doctor`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Its heartbeat is held: it is listed
    pub reachable: bool,
    /// It advertises itself on the network now
    pub advertised: bool,
    /// The address being tried, else the one it was last held at
    pub address: Option<SocketAddr>,
    /// Human-readable summary of why the last attempt failed or why it was lost
    pub last_error: Option<String>,
    /// Structured classification of the last failure or loss
    pub last_reason: Option<LostReason>,
}

impl Discovery {
    /// Starts browsing for, and keeping alive, the phones later named by [`Discovery::set_targets`].
    /// `on_change` is called (from any thread) whenever a phone is found or lost, so the caller lists the endpoints
    /// again. Must be called within a Tokio runtime.
    pub fn start(on_change: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let mdns = mdns_sd::ServiceDaemon::new().map_err(|e| DeviceError::Idevice(format!("mDNS: {e}")))?;
        let events = mdns.browse(SERVICE).map_err(|e| DeviceError::Idevice(format!("mDNS: {e}")))?;
        let shared = Arc::new(Shared::new(on_change));
        let browsing = Arc::downgrade(&shared);
        std::thread::Builder::new().name("ictl-mdns".into()).spawn(move || browse(browsing, &events))?;
        let manager = tokio::spawn(manage(shared.clone())).abort_handle();
        tracing::info!(
            "{}",
            ictl_l10n::log_tr!(
                "开始在局域网里找打开了 Wi-Fi 控制的手机",
                "Browsing the network for Wi-Fi-enabled phones"
            )
        );
        Ok(Self(Arc::new(DiscoveryInner { shared, manager, mdns: Some(mdns) })))
    }

    /// The phones to look for and keep alive (the ones Wi-Fi control is on for). The others are let go of at once
    pub fn set_targets<'a>(&self, udids: impl IntoIterator<Item = &'a str>) {
        self.0.shared.set_targets(udids);
    }

    /// Wi-Fi control was turned on again for `udid` (over USB, maybe after pairing again): its pairing record is read
    /// anew and it is tried at once
    pub fn refresh(&self, udid: &str) {
        self.0.shared.refresh(udid);
    }

    /// The phones reachable now, as Wi-Fi endpoints
    pub fn endpoints(&self) -> Vec<Endpoint> {
        self.0.shared.endpoints()
    }

    pub fn report(&self, udid: &str) -> Option<Report> {
        self.0.shared.report(udid)
    }

    /// Whether `ep` is a phone this discovery instance found and keeps alive (not one usbmuxd lists)
    pub fn owns(&self, ep: &Endpoint) -> bool {
        self.0.shared.owns(ep)
    }

    /// The pairing record kept for the phone found as `ep`, for [`Device::from_endpoint_with`]
    pub(crate) fn pairing_for(&self, ep: &Endpoint) -> Option<PairingFile> {
        self.0.shared.pairing_for(ep)
    }
}

struct Shared {
    /// By upper-case UDID. Lock order: `targets`, then `adverts`
    targets: Mutex<HashMap<String, Target>>,
    /// Advertisements seen, by instance name
    adverts: Mutex<HashMap<String, Advert>>,
    kick: tokio::sync::Notify,
    on_change: Box<dyn Fn() + Send + Sync>,
    /// Per-instance attachment ID generator (no process-global static counter)
    next_id: AtomicU32,
    /// Numbers each read of a pairing record: only the latest one for a phone may store what it read
    next_read: AtomicU64,
}

impl Shared {
    fn new(on_change: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            targets: Mutex::new(HashMap::new()),
            adverts: Mutex::new(HashMap::new()),
            kick: tokio::sync::Notify::new(),
            on_change: Box::new(on_change),
            next_id: AtomicU32::new(FIRST_ID),
            next_read: AtomicU64::new(1),
        }
    }

    fn lock_targets(&self) -> std::sync::MutexGuard<'_, HashMap<String, Target>> {
        self.targets.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_adverts(&self) -> std::sync::MutexGuard<'_, HashMap<String, Advert>> {
        self.adverts.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set_targets<'a>(&self, udids: impl IntoIterator<Item = &'a str>) {
        let mut wanted: Vec<(String, &str)> = udids.into_iter().map(|u| (key(u), u)).collect();
        let mut keys = std::collections::HashSet::new();
        wanted.retain(|(k, _)| keys.insert(k.clone()));
        let mut changed = false;
        {
            let mut targets = self.lock_targets();
            if targets.len() == wanted.len() && wanted.iter().all(|(k, _)| targets.contains_key(k)) {
                return;
            }
            targets.retain(|k, t| {
                let keep = wanted.iter().any(|(w, _)| w == k);
                if !keep {
                    t.abort_all();
                    changed |= t.attached.is_some();
                }
                keep
            });
            for (k, udid) in wanted {
                targets.entry(k).or_insert_with(|| Target::new(udid));
            }
        }
        if changed {
            (self.on_change)();
        }
        self.kick.notify_one();
    }

    fn refresh(&self, udid: &str) {
        if let Some(t) = self.lock_targets().get_mut(&key(udid)) {
            t.reread_pairing = true;
            t.retry_at = None;
            t.failures = 0;
            t.fresh_advert_pending = false;
            // Cancel any in-flight pairing read and advance `pairing_read` so a stale read racing for the lock
            // cannot clobber a newer back-to-back refresh (e.g. a pairing file finishing its write).
            if let Some(task) = t.pairing_task.take() {
                task.abort();
                t.pairing_read = self.next_read.fetch_add(1, Ordering::Relaxed);
            }
            // If a probe round is currently in flight (not yet attached), abort it AND clear `last_id` so the
            // cancelled probe cannot race into `attached()` with its stale `round_id` and leave a permanent ghost.
            // When a healthy heartbeat is already attached, keep it alive until the fresh pairing read finishes and
            // proves whether the cryptographic identity actually changed.
            if t.attached.is_none()
                && let Some(task) = t.attach_task.take()
            {
                task.abort();
                t.last_id = None;
                t.trying = None;
            }
        }
        self.kick.notify_one();
    }

    fn endpoints(&self) -> Vec<Endpoint> {
        self.lock_targets().values().filter_map(|t| t.attached.clone()).collect()
    }

    fn report(&self, udid: &str) -> Option<Report> {
        let targets = self.lock_targets();
        let t = targets.get(&key(udid))?;
        let advertised = t.pairing.as_ref().is_some_and(|p| self.lock_adverts().values().any(|a| a.matches(p)));
        Some(Report {
            reachable: t.attached.is_some(),
            advertised,
            address: t.trying.or(t.reached),
            last_error: t.last_reason.as_ref().map(ToString::to_string),
            last_reason: t.last_reason.clone(),
        })
    }

    fn owns(&self, ep: &Endpoint) -> bool {
        self.lock_targets().get(&key(&ep.udid)).is_some_and(|t| t.last_id == Some(ep.device_id))
    }

    fn pairing_for(&self, ep: &Endpoint) -> Option<PairingFile> {
        let targets = self.lock_targets();
        let t = targets.get(&key(&ep.udid))?;
        (t.last_id == Some(ep.device_id)).then(|| t.pairing.clone()).flatten()
    }
}

struct Target {
    /// As Wi-Fi control was turned on for it: usbmuxd and its files are case-sensitive
    udid: String,
    pairing: Option<PairingFile>,
    /// Read the pairing record again before the next attempt, keeping this one should that fail. Cleared when the read
    /// starts: set again meanwhile (`wifi on`), it is read once more after
    reread_pairing: bool,
    /// The read of the pairing record started last (`Shared::next_read`)
    pairing_read: u64,
    /// The attachment kept alive now (populated only AFTER the first Marco/Polo exchange completes)
    attached: Option<Endpoint>,
    /// The id of the last attachment round tried (whose probe race or heartbeat may be running)
    last_id: Option<u32>,
    /// Background pairing record read (separate from `attach_task` so `refresh` can re-read while a heartbeat lives)
    pairing_task: Option<tokio::task::AbortHandle>,
    /// Happy Eyeballs probe race or held heartbeat
    attach_task: Option<tokio::task::AbortHandle>,
    /// Primary candidate address currently being probed
    trying: Option<SocketAddr>,
    /// Where it was last held: tried after the advertised addresses
    reached: Option<SocketAddr>,
    /// When the current/last probe round started (used to enforce a [`RETRY_MIN`] floor on advert-driven retries)
    last_round_start: Option<Instant>,
    retry_at: Option<Instant>,
    /// Rounds failed in a row (reset once a real Marco/Polo exchange succeeds)
    failures: u32,
    /// A fresh matching mDNS advertisement arrived while a probe round was in flight; when that round finishes
    /// failing, retry without adding another backoff step (subject to a [`RETRY_MIN`] floor from `last_round_start`).
    fresh_advert_pending: bool,
    last_reason: Option<LostReason>,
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
            pairing_task: None,
            attach_task: None,
            trying: None,
            reached: None,
            last_round_start: None,
            retry_at: None,
            failures: 0,
            fresh_advert_pending: false,
            last_reason: None,
        }
    }

    fn abort_all(&mut self) {
        if let Some(task) = self.pairing_task.take() {
            task.abort();
        }
        if let Some(task) = self.attach_task.take() {
            task.abort();
        }
    }

    fn back_off(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(Instant::now() + backoff(self.failures));
    }
}

/// The phone's Wi-Fi MAC address in `p`; empty when the record has none, which [`Advert::matches_pairing`] never
/// matches
fn wifi_mac(p: &PairingFile) -> &str {
    p.wifi_mac_address.as_deref().unwrap_or_default()
}

/// Whether two pairing records carry the same host/device cryptographic identity and discovery identifiers
/// (everything that affects `authTag`/MAC matching, lockdown `StartSession`, escrow, and paired TLS).
fn pairing_identity_matches(a: &PairingFile, b: &PairingFile) -> bool {
    a.host_id == b.host_id
        && a.system_buid == b.system_buid
        && a.device_certificate.as_ref() == b.device_certificate.as_ref()
        && a.host_certificate.as_ref() == b.host_certificate.as_ref()
        && a.host_private_key == b.host_private_key
        && a.root_certificate.as_ref() == b.root_certificate.as_ref()
        && a.root_private_key == b.root_private_key
        && a.escrow_bag == b.escrow_bag
        && wifi_mac(a).eq_ignore_ascii_case(wifi_mac(b))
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
        self.matches_pairing(&p.host_id, wifi_mac(p))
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

/// Interleaves address families (RFC 8305 §4 Happy Eyeballs) while keeping relative order within each family and
/// starting with the first candidate's family. If only one family is present, returns `cands` unchanged.
fn happy_eyeballs_order(cands: &[SocketAddr]) -> Vec<SocketAddr> {
    let Some(first) = cands.first() else {
        return Vec::new();
    };
    let prefer_v4 = first.is_ipv4();
    let mut primary = VecDeque::new();
    let mut secondary = VecDeque::new();
    for &addr in cands {
        if addr.is_ipv4() == prefer_v4 {
            primary.push_back(addr);
        } else {
            secondary.push_back(addr);
        }
    }
    let mut out = Vec::with_capacity(cands.len());
    while !primary.is_empty() || !secondary.is_empty() {
        if let Some(a) = primary.pop_front() {
            out.push(a);
        }
        if let Some(b) = secondary.pop_front() {
            out.push(b);
        }
    }
    out
}

fn key(udid: &str) -> String {
    udid.to_ascii_uppercase()
}

/// What a UDID can be (the 40-digit hex of old phones, `00008130-…` of new ones): letters, digits and `-`, so one
/// read from settings can't name a path elsewhere
pub fn valid_udid(udid: &str) -> bool {
    !udid.is_empty() && udid.len() <= 64 && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether this host already has a lockdown pairing record for `udid` (via usbmuxd or `/var/lib/lockdown`)
pub async fn has_pairing_record(udid: &str) -> bool {
    valid_udid(udid) && read_pairing(udid).await.is_ok()
}

/// mDNS's events, on its own thread: keeps [`Shared::adverts`], and has a phone tried at once when an advertisement
/// for it is new or says something new
fn browse(weak: Weak<Shared>, events: &mdns_sd::Receiver<mdns_sd::ServiceEvent>) {
    while let Ok(event) = events.recv() {
        let Some(shared) = weak.upgrade() else {
            break;
        };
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
                shared.note_new_advert(&advert);
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, name) => {
                shared.lock_adverts().remove(&name);
            }
            _ => {}
        }
    }
}

type PairingReader =
    Arc<dyn Fn(String) -> std::pin::Pin<Box<dyn Future<Output = Result<PairingFile>> + Send>> + Send + Sync>;
type AttachStarter = Arc<dyn Fn(&Arc<Shared>, &str) + Send + Sync>;

/// Starts what is due for every phone wanted: reading its pairing record (in its own `pairing_task` slot, so a stuck
/// usbmuxd holds up no other phone and `refresh` can re-read while a healthy heartbeat lives), or a Happy Eyeballs
/// attach round across its candidate addresses (`attach_task`). Then waits for the next one due or a kick (a target
/// or an advertisement changed, something ended).
async fn manage(shared: Arc<Shared>) {
    let reader: PairingReader = Arc::new(|udid| Box::pin(async move { read_pairing(&udid).await }));
    let attacher: AttachStarter = Arc::new(try_attach);
    manage_with(shared, reader, attacher).await;
}

async fn manage_with(shared: Arc<Shared>, read_fn: PairingReader, attach_fn: AttachStarter) {
    loop {
        let now = Instant::now();
        let mut attach = Vec::new();
        {
            let mut targets = shared.lock_targets();
            for (k, t) in targets.iter_mut() {
                let due = !t.retry_at.is_some_and(|at| at > now);
                if t.pairing_task.is_none()
                    && (t.pairing.is_none() || t.reread_pairing)
                    && (due || t.attached.is_some())
                {
                    t.reread_pairing = false;
                    t.pairing_read = shared.next_read.fetch_add(1, Ordering::Relaxed);
                    let task = tokio::spawn(load_pairing_with(
                        shared.clone(),
                        k.clone(),
                        t.udid.clone(),
                        t.pairing_read,
                        read_fn.clone(),
                    ));
                    t.pairing_task = Some(task.abort_handle());
                }
                if t.attach_task.is_none()
                    && t.pairing_task.is_none()
                    && t.pairing.is_some()
                    && !t.reread_pairing
                    && due
                {
                    attach.push(k.clone());
                }
            }
        }
        for k in attach {
            attach_fn(&shared, &k);
        }
        let next = shared
            .lock_targets()
            .values()
            .filter(|t| t.attach_task.is_none() && t.pairing_task.is_none())
            .filter_map(|t| t.retry_at)
            .min();
        let wait = next.map_or(RETRY_MAX, |at| at.saturating_duration_since(Instant::now()));
        tokio::select! {
            () = shared.kick.notified() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Reads the pairing record for the target `k`. A failure keeps the record it had: losing it, with usbmuxd gone and
/// its directory unreadable, would lose the phone until it is plugged in again
async fn load_pairing_with(shared: Arc<Shared>, k: String, udid: String, read_id: u64, read_fn: PairingReader) {
    let read = read_fn(udid.clone()).await;
    shared.apply_pairing_read(&k, &udid, read_id, read);
}

/// From usbmuxd; from its directory only when it is the system's usbmuxd and it isn't running
async fn read_pairing(udid: &str) -> Result<PairingFile> {
    let system_mux = std::env::var_os("USBMUXD_SOCKET_ADDRESS").is_none();
    let from_mux = limit(ictl_l10n::text!("读配对记录", "read the pairing record"), crate::QUERY, async {
        match crate::endpoint::connect_mux(&crate::usbmuxd_addr(), 0).await {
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
    let file = ictl_fs::open_read_no_follow(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(PAIRING_MAX + 1).read_to_end(&mut bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > PAIRING_MAX {
        return Err(format!("{}: > {PAIRING_MAX} bytes", path.display()));
    }
    PairingFile::from_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Starts a Happy Eyeballs attach round across all candidate addresses for target `k`.
/// With none known yet, waits for an advertisement.
fn try_attach(shared: &Arc<Shared>, k: &str) {
    let mut targets = shared.lock_targets();
    let Some(t) = targets.get_mut(k) else { return };
    if t.attach_task.is_some() || t.pairing_task.is_some() || t.reread_pairing {
        return;
    }
    let Some(pairing) = t.pairing.clone() else { return };
    let raw_cands = candidates(shared.lock_adverts().values(), (&pairing.host_id, wifi_mac(&pairing)), t.reached);
    let cands = happy_eyeballs_order(&raw_cands);
    let Some(&primary) = cands.first() else {
        t.retry_at = Some(Instant::now() + RETRY_MAX);
        return;
    };
    let round_id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let udid = t.udid.clone();
    t.last_id = Some(round_id);
    t.trying = Some(primary);
    t.last_round_start = Some(Instant::now());
    t.fresh_advert_pending = false;
    let task = tokio::spawn(keep_alive_race(shared.clone(), udid, round_id, cands, pairing));
    t.attach_task = Some(task.abort_handle());
}

/// Races `cands` with Happy Eyeballs staggering: launches the next candidate after `delay` OR immediately when an
/// in-flight candidate fails, capping concurrency at `max_concurrent`. The first `Ok` cancels all losing tasks.
async fn race_candidates<T, E, F, Fut>(
    cands: Vec<SocketAddr>,
    delay: Duration,
    max_concurrent: usize,
    attempt: F,
) -> std::result::Result<T, Vec<(SocketAddr, E)>>
where
    T: Send + 'static,
    E: Send + 'static,
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>> + Send + 'static,
{
    let max_concurrent = max_concurrent.max(1);
    let mut iter = cands.into_iter().peekable();
    let mut in_flight: tokio::task::JoinSet<(SocketAddr, std::result::Result<T, E>)> = tokio::task::JoinSet::new();
    let mut errors = Vec::new();

    let Some(first) = iter.next() else {
        return Err(errors);
    };
    let fut = attempt(first);
    in_flight.spawn(async move { (first, fut.await) });
    let mut next_launch = tokio::time::Instant::now() + delay;

    while !in_flight.is_empty() {
        let can_spawn = iter.peek().is_some() && in_flight.len() < max_concurrent;
        if can_spawn {
            tokio::select! {
                joined = in_flight.join_next() => {
                    match joined {
                        Some(Ok((_, Ok(winner)))) => {
                            in_flight.abort_all();
                            return Ok(winner);
                        }
                        Some(Ok((addr, Err(err)))) => {
                            errors.push((addr, err));
                            if let Some(next) = iter.next() {
                                let fut = attempt(next);
                                in_flight.spawn(async move { (next, fut.await) });
                                next_launch = tokio::time::Instant::now() + delay;
                            }
                        }
                        Some(Err(_)) | None => {}
                    }
                }
                () = tokio::time::sleep_until(next_launch) => {
                    if let Some(next) = iter.next() {
                        let fut = attempt(next);
                        in_flight.spawn(async move { (next, fut.await) });
                        next_launch = tokio::time::Instant::now() + delay;
                    }
                }
            }
        } else {
            match in_flight.join_next().await {
                Some(Ok((_, Ok(winner)))) => {
                    in_flight.abort_all();
                    return Ok(winner);
                }
                Some(Ok((addr, Err(err)))) => {
                    errors.push((addr, err));
                    if let Some(next) = iter.next() {
                        let fut = attempt(next);
                        in_flight.spawn(async move { (next, fut.await) });
                        next_launch = tokio::time::Instant::now() + delay;
                    }
                }
                Some(Err(_)) | None => {}
            }
        }
    }
    Err(errors)
}

fn classify_marco_error(e: IdeviceError, initial: bool) -> LostReason {
    match e {
        IdeviceError::Heartbeat(HeartbeatError::SleepyTime) => LostReason::SleepyTime,
        IdeviceError::Heartbeat(HeartbeatError::Timeout) => LostReason::MarcoTimeout(e.to_string()),
        IdeviceError::DeviceIdentityVerification => LostReason::IdentityFailed(e.to_string()),
        other if initial => LostReason::AttachFailed(other.to_string()),
        other => LostReason::Disconnected(other.to_string()),
    }
}

/// Sends `Polo` bounded by `timeout` so a half-open Wi-Fi socket cannot stall the heartbeat loop indefinitely.
async fn send_polo_timed(heartbeat: &mut HeartbeatClient, timeout: Duration) -> std::result::Result<(), LostReason> {
    match tokio::time::timeout(timeout, heartbeat.send_polo()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(LostReason::PoloFailed(e.to_string())),
        Err(_) => Err(LostReason::PoloFailed(format!("send_polo timed out after {} s", timeout.as_secs()))),
    }
}

/// Completes the initial `Marco` -> `Polo` exchange before emitting `attached`, preventing asleep phones that accept
/// TCP + `StartService(heartbeat)` and immediately close from flapping the daemon's endpoint list.
async fn exchange_first_heartbeat(
    heartbeat: &mut HeartbeatClient,
    first_interval: u64,
    polo_timeout: Duration,
) -> std::result::Result<u64, LostReason> {
    let next = heartbeat.get_marco(first_interval + INTERVAL_SLACK).await.map_err(|e| classify_marco_error(e, true))?;
    send_polo_timed(heartbeat, polo_timeout).await?;
    Ok(next.clamp(1, 60))
}

/// Connects paired heartbeat on one candidate address and completes the first Marco/Polo exchange.
async fn probe_candidate(
    udid: String,
    round_id: u32,
    address: SocketAddr,
    pairing: PairingFile,
) -> std::result::Result<(Endpoint, HeartbeatClient, u64), LostReason> {
    let ep = Endpoint { udid, device_id: round_id, link: Link::Wifi, network_address: Some(address) };
    let device = Device::build(&ep, Some(pairing));
    let mut heartbeat =
        match limit(ictl_l10n::text!("开始保活", "start the heartbeat"), ATTACH, device.heartbeat()).await {
            Ok(h) => h,
            Err(e) => {
                return Err(if device.identity_failed() || matches!(e, DeviceError::IdentityVerification) {
                    LostReason::IdentityFailed(e.to_string())
                } else {
                    LostReason::AttachFailed(e.to_string())
                });
            }
        };
    let interval = exchange_first_heartbeat(&mut heartbeat, FIRST_INTERVAL, POLO_TIMEOUT).await?;
    Ok((ep, heartbeat, interval))
}

/// Races all candidate addresses for a phone, emits `attached` ONLY after the winner completes its first Marco/Polo
/// exchange, and then holds the heartbeat steady-state loop until lost.
async fn keep_alive_race(
    shared: Arc<Shared>,
    udid: String,
    round_id: u32,
    cands: Vec<SocketAddr>,
    pairing: PairingFile,
) {
    let winner = race_candidates(cands, HAPPY_EYEBALLS_DELAY, MAX_CONCURRENT_ATTEMPTS, |addr| {
        probe_candidate(udid.clone(), round_id, addr, pairing.clone())
    })
    .await;

    let (ep, mut heartbeat, mut interval) = match winner {
        Ok(w) => w,
        Err(failures) => {
            shared.failed_round(&udid, round_id, failures);
            return;
        }
    };

    shared.attached(&ep);
    let lost = loop {
        match heartbeat.get_marco(interval + INTERVAL_SLACK).await {
            Ok(next) => interval = next.clamp(1, 60),
            Err(e) => break classify_marco_error(e, false),
        }
        if let Err(reason) = send_polo_timed(&mut heartbeat, POLO_TIMEOUT).await {
            break reason;
        }
    };
    shared.lost(&ep, lost);
}

impl Shared {
    /// Applies the result of a background pairing read (`read_id`) for target `k`.
    ///
    /// - Stale reads whose `read_id` no longer matches `t.pairing_read` (e.g., superseded by a newer `refresh`) are
    ///   ignored.
    /// - When a pairing is already held and the new record keeps the same cryptographic/discovery identity, `t.pairing`
    ///   updates seamlessly without interrupting a live heartbeat.
    /// - When the pairing identity changed, any live `attach_task` is aborted, `attached`/`last_id`/`trying`/backoff
    ///   are cleared, `on_change` fires if an endpoint was listed, and `kick` triggers an immediate reconnect.
    /// - On read failure, the existing pairing record and any live heartbeat stay intact.
    fn apply_pairing_read(&self, k: &str, udid: &str, read_id: u64, read: Result<PairingFile>) {
        let mut notify_lost = false;
        {
            let mut targets = self.lock_targets();
            // a read for a phone let go of (and wanted again) or superseded by a newer refresh is not this one's
            let Some(t) = targets.get_mut(k).filter(|t| t.pairing_read == read_id) else { return };
            t.pairing_task = None;
            match read {
                Ok(p) => {
                    let identity_changed = t.pairing.as_ref().is_some_and(|old| !pairing_identity_matches(old, &p));
                    t.pairing = Some(p);
                    if matches!(t.last_reason, Some(LostReason::PairingUnavailable(_))) {
                        t.last_reason = None;
                    }
                    if identity_changed {
                        if let Some(task) = t.attach_task.take() {
                            task.abort();
                        }
                        notify_lost = t.attached.take().is_some();
                        t.last_id = None;
                        t.trying = None;
                        t.retry_at = None;
                        t.failures = 0;
                        t.fresh_advert_pending = false;
                    }
                }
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
                    t.last_reason = Some(LostReason::PairingUnavailable(e.to_string()));
                }
            }
        }
        if notify_lost {
            tracing::info!(
                "{}",
                ictl_l10n::log_trf!(
                    "{udid} 的配对记录已变更，重新建立 Wi-Fi 保活",
                    "Pairing record for {udid} changed; reconnecting Wi-Fi heartbeat"
                )
            );
            (self.on_change)();
        }
        self.kick.notify_one();
    }

    /// Reacts to a new or changed mDNS advertisement: idle matching targets wake immediately without waiting out
    /// backoff; targets currently running a probe round are NOT aborted, but record `fresh_advert_pending` so
    /// [`Self::failed_round`] retries without adding a backoff step (keeping `failures` unchanged until a real
    /// Marco/Polo exchange succeeds in [`Self::attached`], and clamping to a [`RETRY_MIN`] floor from round start).
    fn note_new_advert(&self, advert: &Advert) {
        let mut woken = false;
        for t in self.lock_targets().values_mut() {
            if t.pairing.as_ref().is_some_and(|p| advert.matches(p)) {
                if t.attach_task.is_none() {
                    // normal backoff is dropped, but a recent round's RETRY_MIN floor still holds, so repeated
                    // changes cannot shorten the minimum delay between rounds
                    let now = Instant::now();
                    t.retry_at = t.last_round_start.map(|s| s + RETRY_MIN).filter(|&at| at > now);
                    t.fresh_advert_pending = false;
                    if t.pairing_task.is_none() {
                        woken = true;
                    }
                } else if t.attached.is_none() {
                    t.fresh_advert_pending = true;
                }
            }
        }
        if woken {
            self.kick.notify_one();
        }
    }

    /// Emits `attached` after the first Marco/Polo exchange succeeded: the phone is genuinely awake and authenticated,
    /// so backoff counters reset cleanly here.
    fn attached(&self, ep: &Endpoint) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.attached = Some(ep.clone());
            t.reached = ep.network_address;
            t.trying = None;
            t.failures = 0;
            t.fresh_advert_pending = false;
            t.last_reason = None;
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

    /// Every candidate address in this round failed before completing a Marco/Polo exchange.
    /// Any candidate that answered with another identity triggers a pairing re-read (without dropping the pairing
    /// record already held) and clears `reached` if that address was previously held.
    fn failed_round(&self, udid: &str, round_id: u32, failures: Vec<(SocketAddr, LostReason)>) {
        let best = failures.iter().max_by_key(|(_, r)| r.priority()).map(|(_, r)| r.clone());
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(udid)).filter(|t| t.last_id == Some(round_id)) else { return };
            t.attach_task = None;
            t.trying = None;
            for (addr, reason) in &failures {
                if reason.is_identity_failure() {
                    t.reread_pairing = true;
                    if t.reached == Some(*addr) {
                        t.reached = None;
                    }
                }
                tracing::debug!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "经 Wi-Fi 连 {}（{}）失败：{reason}",
                        "Reaching {} over Wi-Fi ({}) failed: {reason}",
                        udid,
                        addr
                    )
                );
            }
            t.last_reason = best;
            if std::mem::take(&mut t.fresh_advert_pending) {
                // Keep `failures` unchanged (do not add a backoff step), while enforcing a `RETRY_MIN` floor from
                // the previous round's start so forged or rapidly flapping broadcasts cannot spin tight retries.
                let now = Instant::now();
                t.retry_at = t.last_round_start.map(|s| s + RETRY_MIN).filter(|&at| at > now);
            } else {
                t.back_off();
            }
        }
        self.kick.notify_one();
    }

    /// The heartbeat of a phone that was listed stopped: it is gone (asleep, off the network)
    fn lost(&self, ep: &Endpoint, reason: LostReason) {
        {
            let mut targets = self.lock_targets();
            let Some(t) = targets.get_mut(&key(&ep.udid)).filter(|t| t.last_id == Some(ep.device_id)) else { return };
            t.attach_task = None;
            t.attached = None;
            if reason.is_identity_failure() {
                t.reread_pairing = true;
                if t.reached == ep.network_address {
                    t.reached = None;
                }
            }
            t.back_off();
            t.last_reason = Some(reason.clone());
        }
        tracing::info!(
            "{}",
            ictl_l10n::log_trf!(
                "经 Wi-Fi 和 {} 的保活断了：{reason}",
                "Lost the heartbeat to {} over Wi-Fi: {reason}",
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
    fn happy_eyeballs_interleaves_address_families() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let cands = vec![a("192.168.10.31:0"), a("192.168.10.32:0"), a("[2001:db8::1]:0"), a("[2001:db8::2]:0")];
        assert_eq!(
            happy_eyeballs_order(&cands),
            [a("192.168.10.31:0"), a("[2001:db8::1]:0"), a("192.168.10.32:0"), a("[2001:db8::2]:0")]
        );
        // Single-family list stays unchanged
        let v4_only = vec![a("192.168.10.31:0"), a("192.168.10.32:0")];
        assert_eq!(happy_eyeballs_order(&v4_only), v4_only);
        assert!(happy_eyeballs_order(&[]).is_empty());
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
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let long = "A".repeat(65);
        for bad in ["", "../etc/passwd", "a/b", "x.plist", long.as_str()] {
            assert!(read_lockdown_file(dir, bad).unwrap_err().contains("UDID"), "{bad}");
        }
        // a link isn't followed
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hostname", dir.join("00008130-AAAA.plist")).unwrap();
            assert!(!read_lockdown_file(dir, "00008130-AAAA").unwrap_err().contains("UDID"));
        }
        // too big to be one
        std::fs::write(dir.join("00008130-BBBB.plist"), vec![b' '; PAIRING_MAX as usize + 1]).unwrap();
        assert!(read_lockdown_file(dir, "00008130-bbbb").unwrap_err().contains("bytes"));
        drop(tmp);
        assert!(valid_udid("00008130-00AA00AA00AA00AA") && valid_udid("0123456789abcdef0123456789abcdef01234567"));
    }

    #[test]
    fn retries_back_off_up_to_the_limit() {
        assert_eq!(backoff(1), RETRY_MIN);
        assert_eq!(backoff(2), RETRY_MIN * 2);
        assert_eq!(backoff(4), RETRY_MIN * 8);
        assert_eq!(backoff(10), RETRY_MAX);
        assert_eq!(backoff(u32::MAX), RETRY_MAX);
    }

    #[tokio::test]
    async fn happy_eyeballs_races_second_candidate_when_first_stalls_and_cancels_loser() {
        let blackhole: SocketAddr = "192.168.10.31:0".parse().unwrap();
        let healthy: SocketAddr = "[2001:db8::1]:0".parse().unwrap();
        let loser_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));

        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let flag = loser_dropped.clone();
        let started = Instant::now();
        let winner = race_candidates(vec![blackhole, healthy], Duration::from_millis(30), 4, move |addr| {
            let flag = flag.clone();
            async move {
                if addr == blackhole {
                    let _guard = DropFlag(flag);
                    std::future::pending::<std::result::Result<SocketAddr, &'static str>>().await
                } else {
                    Ok(addr)
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(winner, healthy);
        assert!(started.elapsed() < Duration::from_secs(1), "should win right after stagger delay, not full timeout");
        tokio::task::yield_now().await;
        assert!(loser_dropped.load(Ordering::SeqCst), "losing blackhole probe must be cancelled on win");
    }

    #[tokio::test]
    async fn happy_eyeballs_starts_next_candidate_immediately_on_fast_failure() {
        let refused: SocketAddr = "192.168.10.31:0".parse().unwrap();
        let healthy: SocketAddr = "[2001:db8::1]:0".parse().unwrap();
        let started = Instant::now();
        let winner = race_candidates(vec![refused, healthy], Duration::from_secs(10), 4, move |addr| async move {
            if addr == refused { Err("connection refused") } else { Ok(addr) }
        })
        .await
        .unwrap();

        assert_eq!(winner, healthy);
        assert!(started.elapsed() < Duration::from_millis(500), "fast failure must not wait for stagger delay");
    }

    #[test]
    fn classify_heartbeat_errors_into_structured_lost_reasons() {
        assert_eq!(
            classify_marco_error(IdeviceError::Heartbeat(HeartbeatError::SleepyTime), false),
            LostReason::SleepyTime
        );
        assert!(matches!(
            classify_marco_error(IdeviceError::Heartbeat(HeartbeatError::Timeout), false),
            LostReason::MarcoTimeout(_)
        ));
        assert!(classify_marco_error(IdeviceError::DeviceIdentityVerification, true).is_identity_failure());
        assert!(matches!(
            classify_marco_error(
                IdeviceError::Socket(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")),
                true
            ),
            LostReason::AttachFailed(_)
        ));
        assert!(matches!(
            classify_marco_error(
                IdeviceError::Socket(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")),
                false
            ),
            LostReason::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn send_polo_timeout_triggers_polo_failed_reason() {
        // Tiny duplex buffer that is never drained: write_all blocks until timeout fires.
        let (client_io, _peer_io) = tokio::io::duplex(4);
        let mut hb = HeartbeatClient::new(idevice::Idevice::new(Box::new(client_io), "test"));
        let err = send_polo_timed(&mut hb, Duration::from_millis(30)).await.unwrap_err();
        assert!(matches!(err, LostReason::PoloFailed(ref msg) if msg.contains("timed out")), "{err:?}");
    }

    #[tokio::test]
    async fn post_marco_polo_attach_requires_first_exchange_before_succeeding() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // 1) Peer closes immediately before sending Marco -> attach fails (no ghost endpoint emitted)
        let (client_io, peer_io) = tokio::io::duplex(4096);
        drop(peer_io);
        let mut hb = HeartbeatClient::new(idevice::Idevice::new(Box::new(client_io), "test"));
        let err = exchange_first_heartbeat(&mut hb, 2, Duration::from_secs(1)).await.unwrap_err();
        assert!(matches!(err, LostReason::AttachFailed(_)), "{err:?}");

        // 2) Peer sends Marco { Interval: 10 }, receives Polo -> exchange succeeds and returns interval
        let (client_io, mut peer_io) = tokio::io::duplex(4096);
        let peer_task = tokio::spawn(async move {
            let mut marco = plist::Dictionary::new();
            marco.insert("Command".into(), "Marco".into());
            marco.insert("Interval".into(), 10u64.into());
            let mut xml = Vec::new();
            plist::to_writer_xml(&mut xml, &plist::Value::Dictionary(marco)).unwrap();
            peer_io.write_all(&(xml.len() as u32).to_be_bytes()).await.unwrap();
            peer_io.write_all(&xml).await.unwrap();

            let mut len_buf = [0u8; 4];
            peer_io.read_exact(&mut len_buf).await.unwrap();
            let mut polo_buf = vec![0u8; u32::from_be_bytes(len_buf) as usize];
            peer_io.read_exact(&mut polo_buf).await.unwrap();
            let polo: plist::Dictionary = plist::from_bytes(&polo_buf).unwrap();
            assert_eq!(polo.get("Command").and_then(plist::Value::as_string), Some("Polo"));
        });

        let mut hb = HeartbeatClient::new(idevice::Idevice::new(Box::new(client_io), "test"));
        let interval = exchange_first_heartbeat(&mut hb, 2, Duration::from_secs(2)).await.unwrap();
        assert_eq!(interval, 10);
        peer_task.await.unwrap();
    }

    #[test]
    fn discovery_instances_are_isolated_without_global_state() {
        let a = Shared::new(|| {});
        let b = Shared::new(|| {});
        a.set_targets(["00008130-AAAA"]);
        assert!(a.report("00008130-AAAA").is_some());
        assert!(b.report("00008130-AAAA").is_none());

        let ep = Endpoint {
            udid: "00008130-AAAA".into(),
            device_id: FIRST_ID,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        a.lock_targets().get_mut("00008130-AAAA").unwrap().last_id = Some(FIRST_ID);
        a.attached(&ep);
        assert!(a.owns(&ep));
        assert!(!b.owns(&ep));
        assert_eq!(a.endpoints(), vec![ep]);
        assert!(b.endpoints().is_empty());
    }

    #[tokio::test]
    async fn refresh_clears_last_id_so_cancelled_probe_cannot_leave_ghost_endpoint() {
        let changes = Arc::new(AtomicU32::new(0));
        let counter = changes.clone();
        let shared = Shared::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        shared.set_targets(["00008130-AAAA"]);
        let ep = Endpoint {
            udid: "00008130-AAAA".into(),
            device_id: FIRST_ID,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut("00008130-AAAA").unwrap();
            t.last_id = Some(FIRST_ID);
            t.attach_task = Some(tokio::spawn(std::future::pending::<()>()).abort_handle());
        }
        shared.refresh("00008130-AAAA");
        // Stale cancelled probe racing into attached() must be ignored
        shared.attached(&ep);
        assert!(shared.endpoints().is_empty());
        assert_eq!(changes.load(Ordering::SeqCst), 0);
    }

    fn test_pairing(host_id: &str, mac: &str) -> PairingFile {
        PairingFile {
            device_certificate: rustls::pki_types::CertificateDer::from(Vec::new()),
            host_private_key: Vec::new(),
            host_certificate: rustls::pki_types::CertificateDer::from(Vec::new()),
            root_private_key: Vec::new(),
            root_certificate: rustls::pki_types::CertificateDer::from(Vec::new()),
            system_buid: "BUID".into(),
            host_id: host_id.into(),
            escrow_bag: None,
            wifi_mac_address: Some(mac.into()),
            udid: None,
        }
    }

    /// B1-17: a matching mDNS broadcast arriving while a probe round is in flight does not abort the running probe,
    /// and causes `failed_round` to preserve `failures` without adding a backoff step — retrying immediately when the
    /// round has already run for at least `RETRY_MIN`, or clamping to `last_round_start + RETRY_MIN` for fast failures.
    #[tokio::test]
    async fn failed_round_retries_immediately_without_backoff_when_new_advert_arrived_mid_probe() {
        const UDID: &str = "00008130-BBBB";
        let shared = Shared::new(|| {});
        shared.set_targets([UDID]);
        let probe = tokio::spawn(std::future::pending::<()>());
        let probe_handle = probe.abort_handle();
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-A", "aa:bb:cc:dd:ee:ff"));
            t.last_id = Some(FIRST_ID);
            t.last_round_start = Instant::now().checked_sub(RETRY_MIN + Duration::from_millis(100));
            t.failures = 3;
            t.attach_task = Some(probe_handle);
        }

        // Fresh matching broadcast arrives while the probe is still running.
        let matching = advert(b"ident-new", vec![tag("HOST-A", b"ident-new")], None);
        shared.note_new_advert(&matching);
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert!(t.attach_task.is_some(), "in-flight probe must NOT be aborted");
            assert!(t.fresh_advert_pending, "fresh_advert_pending must be recorded");
        }
        assert!(!probe.is_finished(), "running probe task stays alive until it completes");

        // When the in-flight probe fails after >= RETRY_MIN, retry_at is None (immediate retry) and failures stays 3.
        shared.failed_round(
            UDID,
            FIRST_ID,
            vec![("192.168.10.31:0".parse().unwrap(), LostReason::AttachFailed("old ip".into()))],
        );
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert_eq!(t.failures, 3, "fresh advert preserves failures without adding a backoff step");
            assert!(t.retry_at.is_none(), "round past RETRY_MIN must retry immediately (retry_at = None)");
            assert!(!t.fresh_advert_pending, "pending flag must be consumed");
        }

        // Fast-failing round (< RETRY_MIN since last_round_start) with a fresh advert still respects the RETRY_MIN floor
        // (never spins tight, and still avoids incrementing failures or jumping to full exponential backoff).
        let probe_fast = tokio::spawn(std::future::pending::<()>());
        let fast_start = Instant::now();
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.last_id = Some(FIRST_ID + 1);
            t.last_round_start = Some(fast_start);
            t.attach_task = Some(probe_fast.abort_handle());
        }
        shared.note_new_advert(&matching);
        shared.failed_round(
            UDID,
            FIRST_ID + 1,
            vec![("192.168.10.31:0".parse().unwrap(), LostReason::AttachFailed("fast fail".into()))],
        );
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert_eq!(t.failures, 3, "advert-driven retry preserves failures without incrementing");
            assert_eq!(
                t.retry_at,
                Some(fast_start + RETRY_MIN),
                "fast failure with fresh advert must clamp to last_round_start + RETRY_MIN"
            );
            assert!(!t.fresh_advert_pending);
        }

        // Subsequent failure WITHOUT a new broadcast falls back to normal exponential backoff.
        let probe2 = tokio::spawn(std::future::pending::<()>());
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.last_id = Some(FIRST_ID + 2);
            t.attach_task = Some(probe2.abort_handle());
        }
        shared.failed_round(
            UDID,
            FIRST_ID + 2,
            vec![("192.168.10.32:0".parse().unwrap(), LostReason::AttachFailed("offline".into()))],
        );
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert_eq!(t.failures, 4);
            assert!(t.retry_at.is_some(), "normal failure without fresh advert must back off");
        }
        probe.abort();
        probe_fast.abort();
        probe2.abort();
    }

    /// A second changed advertisement arriving between a fast failure and the expiry of its `RETRY_MIN` floor must
    /// not wake the target early: only once that floor has passed does new information retry without further backoff.
    #[tokio::test]
    async fn another_advert_during_the_minimum_delay_keeps_the_retry_floor() {
        const UDID: &str = "00008130-CCCC";
        let shared = Shared::new(|| {});
        shared.set_targets([UDID]);
        let probe = tokio::spawn(std::future::pending::<()>());
        let fast_start = Instant::now();
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-C", "aa:bb:cc:dd:ee:01"));
            t.last_id = Some(FIRST_ID);
            t.last_round_start = Some(fast_start);
            t.failures = 2;
            t.attach_task = Some(probe.abort_handle());
        }

        shared.note_new_advert(&advert(b"ident-one", vec![tag("HOST-C", b"ident-one")], None));
        shared.failed_round(
            UDID,
            FIRST_ID,
            vec![("192.168.10.40:0".parse().unwrap(), LostReason::AttachFailed("fast fail".into()))],
        );
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert_eq!(t.retry_at, Some(fast_start + RETRY_MIN), "a fast failure with new information keeps the floor");
        }

        // 100 ms later the advertisement changes again: the floor set by that round still holds
        shared.note_new_advert(&advert(b"ident-two", vec![tag("HOST-C", b"ident-two")], None));
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert_eq!(
                t.retry_at,
                Some(fast_start + RETRY_MIN),
                "a second change must not cancel the minimum delay of the last round"
            );
            assert_eq!(t.failures, 2, "retrying sooner must not add a backoff step");
        }

        // once that floor has passed, new information wakes the target at once
        {
            let mut targets = shared.lock_targets();
            targets.get_mut(UDID).unwrap().last_round_start =
                Instant::now().checked_sub(RETRY_MIN + Duration::from_millis(100));
        }
        shared.note_new_advert(&advert(b"ident-three", vec![tag("HOST-C", b"ident-three")], None));
        {
            let targets = shared.lock_targets();
            let t = targets.get(UDID).unwrap();
            assert!(
                t.retry_at.is_none(),
                "a round past RETRY_MIN no longer holds a floor, so the change retries at once"
            );
        }
        probe.abort();
    }

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn spawn_flagged() -> (tokio::task::JoinHandle<()>, Arc<std::sync::atomic::AtomicBool>) {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = dropped.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _guard = DropFlag(flag);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        let _ = started_rx.await;
        (handle, dropped)
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for condition");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// B2: `pairing_identity_matches` compares every cryptographic and discovery field affecting `authTag`/MAC
    /// matching, lockdown `StartSession`, escrow, and TLS, while ignoring MAC letter case and metadata `udid`.
    #[test]
    fn pairing_identity_matches_detects_every_cryptographic_and_discovery_field_change() {
        let mut base = test_pairing("HOST-A", "aa:bb:cc:dd:ee:ff");
        base.device_certificate = rustls::pki_types::CertificateDer::from(vec![1, 2, 3]);
        base.host_certificate = rustls::pki_types::CertificateDer::from(vec![4, 5, 6]);
        base.host_private_key = vec![7, 8, 9];
        base.root_certificate = rustls::pki_types::CertificateDer::from(vec![10, 11]);
        base.root_private_key = vec![12, 13];
        base.escrow_bag = Some(vec![14, 15]);
        base.udid = Some("00008130-AAAA".into());

        assert!(pairing_identity_matches(&base, &base));

        // MAC case-only and metadata `udid` differences keep the same identity.
        let mut same = base.clone();
        same.wifi_mac_address = Some("AA:BB:CC:DD:EE:FF".into());
        same.udid = None;
        assert!(pairing_identity_matches(&base, &same));

        // Every security/discovery field change must report mismatch.
        let mut diff_host = base.clone();
        diff_host.host_id = "HOST-B".into();
        assert!(!pairing_identity_matches(&base, &diff_host));

        let mut diff_buid = base.clone();
        diff_buid.system_buid = "BUID-2".into();
        assert!(!pairing_identity_matches(&base, &diff_buid));

        let mut diff_dev_cert = base.clone();
        diff_dev_cert.device_certificate = rustls::pki_types::CertificateDer::from(vec![9, 9, 9]);
        assert!(!pairing_identity_matches(&base, &diff_dev_cert));

        let mut diff_host_cert = base.clone();
        diff_host_cert.host_certificate = rustls::pki_types::CertificateDer::from(vec![9, 9, 9]);
        assert!(!pairing_identity_matches(&base, &diff_host_cert));

        let mut diff_host_key = base.clone();
        diff_host_key.host_private_key = vec![9, 9, 9];
        assert!(!pairing_identity_matches(&base, &diff_host_key));

        let mut diff_root_cert = base.clone();
        diff_root_cert.root_certificate = rustls::pki_types::CertificateDer::from(vec![9, 9]);
        assert!(!pairing_identity_matches(&base, &diff_root_cert));

        let mut diff_root_key = base.clone();
        diff_root_key.root_private_key = vec![9, 9];
        assert!(!pairing_identity_matches(&base, &diff_root_key));

        let mut diff_escrow = base.clone();
        diff_escrow.escrow_bag = Some(vec![99]);
        assert!(!pairing_identity_matches(&base, &diff_escrow));

        let mut diff_mac = base.clone();
        diff_mac.wifi_mac_address = Some("11:22:33:44:55:66".into());
        assert!(!pairing_identity_matches(&base, &diff_mac));
        diff_mac.wifi_mac_address = None;
        assert!(!pairing_identity_matches(&base, &diff_mac));
    }

    /// B2: while a healthy heartbeat is attached, `refresh(udid)` re-reads the pairing record immediately in the
    /// dedicated `pairing_task` slot; if the pairing identity is unchanged, the live heartbeat is NOT interrupted and
    /// `on_change` is NOT fired.
    #[tokio::test]
    async fn refresh_while_attached_rereads_pairing_without_interrupting_unchanged_heartbeat() {
        const UDID: &str = "00008130-CCCC";
        let changes = Arc::new(AtomicU32::new(0));
        let counter = changes.clone();
        let shared = Arc::new(Shared::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        shared.set_targets([UDID]);

        let (hb_task, hb_dropped) = spawn_flagged().await;
        let ep = Endpoint {
            udid: UDID.into(),
            device_id: FIRST_ID,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-A", "aa:bb:cc:dd:ee:ff"));
            t.last_id = Some(FIRST_ID);
            t.attached = Some(ep.clone());
            t.attach_task = Some(hb_task.abort_handle());
        }

        let reads = Arc::new(AtomicU32::new(0));
        let reads_c = reads.clone();
        let attaches = Arc::new(AtomicU32::new(0));
        let attaches_c = attaches.clone();
        let reader: PairingReader = Arc::new(move |_| {
            reads_c.fetch_add(1, Ordering::SeqCst);
            let mut fresh = test_pairing("HOST-A", "AA:BB:CC:DD:EE:FF");
            fresh.udid = Some(UDID.into());
            Box::pin(async move { Ok(fresh) })
        });
        let attacher: AttachStarter = Arc::new(move |_, _| {
            attaches_c.fetch_add(1, Ordering::SeqCst);
        });
        let mgr = tokio::spawn(manage_with(shared.clone(), reader, attacher));

        shared.refresh(UDID);
        wait_until(|| {
            reads.load(Ordering::SeqCst) == 1 && shared.lock_targets().get(UDID).unwrap().pairing_task.is_none()
        })
        .await;
        tokio::task::yield_now().await;

        assert!(!hb_dropped.load(Ordering::SeqCst), "healthy heartbeat must NOT be aborted when pairing is unchanged");
        assert_eq!(attaches.load(Ordering::SeqCst), 0, "must not start a duplicate attach round");
        assert_eq!(changes.load(Ordering::SeqCst), 0, "unchanged pairing must not flap on_change");
        assert_eq!(shared.endpoints(), vec![ep.clone()]);
        assert_eq!(shared.pairing_for(&ep).unwrap().udid.as_deref(), Some(UDID));

        mgr.abort();
        hb_task.abort();
    }

    /// B2: while a healthy heartbeat is attached, if `refresh(udid)` reads a pairing record with a changed identity,
    /// the old `attach_task` is aborted, `attached`/`last_id`/`trying` are cleared, `on_change` fires, and the manager
    /// immediately reconnects using the new pairing record.
    #[tokio::test]
    async fn refresh_while_attached_rotates_heartbeat_and_reconnects_when_pairing_identity_changes() {
        const UDID: &str = "00008130-DDDD";
        let changes = Arc::new(AtomicU32::new(0));
        let counter = changes.clone();
        let shared = Arc::new(Shared::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        shared.set_targets([UDID]);

        let (hb1, hb1_dropped) = spawn_flagged().await;
        let id1 = shared.next_id.fetch_add(1, Ordering::Relaxed);
        let ep1 = Endpoint {
            udid: UDID.into(),
            device_id: id1,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-OLD", "aa:bb:cc:dd:ee:ff"));
            t.last_id = Some(id1);
            t.attached = Some(ep1.clone());
            t.trying = Some("192.168.10.31:0".parse().unwrap());
            t.attach_task = Some(hb1.abort_handle());
        }

        let reader: PairingReader = Arc::new(move |_| {
            let mut rotated = test_pairing("HOST-NEW", "aa:bb:cc:dd:ee:ff");
            rotated.device_certificate = rustls::pki_types::CertificateDer::from(vec![42]);
            Box::pin(async move { Ok(rotated) })
        });
        let seen_hosts = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_hosts_c = seen_hosts.clone();
        let hb2_holder: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
        let hb2_holder_c = hb2_holder.clone();
        let attacher: AttachStarter = Arc::new(move |shared, k| {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(k).unwrap();
            assert_eq!(t.last_id, None, "pairing rotation must clear last_id before reconnect");
            assert_eq!(t.trying, None, "pairing rotation must clear trying before reconnect");
            assert!(t.attached.is_none(), "pairing rotation must clear attached before reconnect");
            let host = t.pairing.as_ref().unwrap().host_id.clone();
            seen_hosts_c.lock().unwrap().push(host);
            let new_id = shared.next_id.fetch_add(1, Ordering::Relaxed);
            let hb2 = tokio::spawn(std::future::pending::<()>());
            t.last_id = Some(new_id);
            t.attach_task = Some(hb2.abort_handle());
            *hb2_holder_c.lock().unwrap() = Some(hb2);
            let ep2 = Endpoint {
                udid: t.udid.clone(),
                device_id: new_id,
                link: Link::Wifi,
                network_address: Some("192.168.10.31:0".parse().unwrap()),
            };
            drop(targets);
            shared.attached(&ep2);
        });
        let mgr = tokio::spawn(manage_with(shared.clone(), reader, attacher));

        shared.refresh(UDID);
        wait_until(|| !seen_hosts.lock().unwrap().is_empty()).await;
        tokio::task::yield_now().await;

        assert!(hb1_dropped.load(Ordering::SeqCst), "old heartbeat must be aborted when pairing identity changes");
        assert_eq!(*seen_hosts.lock().unwrap(), ["HOST-NEW"]);
        // Once when the old attached endpoint was cleared on rotation, once when the replacement heartbeat attached.
        assert_eq!(changes.load(Ordering::SeqCst), 2);
        let eps = shared.endpoints();
        assert_eq!(eps.len(), 1);
        assert_ne!(eps[0].device_id, ep1.device_id);
        assert_eq!(shared.pairing_for(&eps[0]).unwrap().host_id, "HOST-NEW");
        assert!(!shared.owns(&ep1), "old endpoint id must no longer be owned");

        // A racing lost() callback from the aborted old heartbeat must be ignored.
        shared.lost(&ep1, LostReason::Disconnected("stale".into()));
        assert_eq!(shared.endpoints(), eps);

        mgr.abort();
        hb1.abort();
        if let Some(h) = hb2_holder.lock().unwrap().take() {
            h.abort();
        }
    }

    /// B2: back-to-back `refresh(udid)` while the first `load_pairing` is still in flight aborts the stale read (and
    /// invalidates its `read_id`), then runs a fresh read so the newly persisted pairing file is never swallowed.
    #[tokio::test]
    async fn back_to_back_refresh_aborts_stale_pairing_read_and_applies_second_refresh() {
        const UDID: &str = "00008130-EEEE";
        let shared = Arc::new(Shared::new(|| {}));
        shared.set_targets([UDID]);

        let (hb, hb_dropped) = spawn_flagged().await;
        let ep = Endpoint {
            udid: UDID.into(),
            device_id: FIRST_ID,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-0", "aa:bb:cc:dd:ee:ff"));
            t.last_id = Some(FIRST_ID);
            t.attached = Some(ep.clone());
            t.attach_task = Some(hb.abort_handle());
        }

        let call_num = Arc::new(AtomicU32::new(0));
        let first_started = Arc::new(tokio::sync::Notify::new());
        let first_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call_num_c = call_num.clone();
        let first_started_c = first_started.clone();
        let first_dropped_c = first_dropped.clone();

        let reader: PairingReader = Arc::new(move |_| {
            let n = call_num_c.fetch_add(1, Ordering::SeqCst);
            let started = first_started_c.clone();
            let dropped = first_dropped_c.clone();
            Box::pin(async move {
                if n == 0 {
                    let _guard = DropFlag(dropped);
                    started.notify_one();
                    std::future::pending::<Result<PairingFile>>().await
                } else {
                    Ok(test_pairing("HOST-2", "aa:bb:cc:dd:ee:ff"))
                }
            })
        });
        let attacher: AttachStarter = Arc::new(|_, _| {});
        let mgr = tokio::spawn(manage_with(shared.clone(), reader, attacher));

        // First refresh starts call #0 and blocks mid-read.
        shared.refresh(UDID);
        first_started.notified().await;
        let stale_read_id = shared.lock_targets().get(UDID).unwrap().pairing_read;

        // Second refresh arrives while call #0 is still in flight: must abort call #0 and run call #1.
        shared.refresh(UDID);
        wait_until(|| {
            call_num.load(Ordering::SeqCst) >= 2 && shared.lock_targets().get(UDID).unwrap().pairing_task.is_none()
        })
        .await;
        tokio::task::yield_now().await;

        assert!(first_dropped.load(Ordering::SeqCst), "first in-flight pairing read must be aborted");
        assert!(hb_dropped.load(Ordering::SeqCst), "identity changed to HOST-2 so old heartbeat must be aborted");
        assert_eq!(shared.lock_targets().get(UDID).unwrap().pairing.as_ref().unwrap().host_id, "HOST-2");
        assert!(!shared.owns(&ep), "rotated target must clear last_id even before a replacement attach runs");
        shared.attached(&ep);
        assert!(shared.endpoints().is_empty(), "aborted old heartbeat must not resurrect ghost endpoint");

        // Even if the stale read raced into apply_pairing_read after unlock, its old read_id is rejected.
        shared.apply_pairing_read(UDID, UDID, stale_read_id, Ok(test_pairing("HOST-STALE", "aa:bb:cc:dd:ee:ff")));
        assert_eq!(shared.lock_targets().get(UDID).unwrap().pairing.as_ref().unwrap().host_id, "HOST-2");

        mgr.abort();
        hb.abort();
    }

    /// B2: removing a target via `set_targets` AND dropping `DiscoveryInner` must abort BOTH `pairing_task` and
    /// `attach_task` (plus the manager task on drop) without leaking either slot.
    #[tokio::test]
    async fn set_targets_removal_and_discovery_drop_abort_both_pairing_and_attach_tasks() {
        const UDID: &str = "00008130-FFFF";
        // 1. set_targets removal aborts both pairing_task and attach_task.
        let changes = Arc::new(AtomicU32::new(0));
        let counter = changes.clone();
        let shared = Arc::new(Shared::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        shared.set_targets([UDID]);
        let (pt, pt_dropped) = spawn_flagged().await;
        let (at, at_dropped) = spawn_flagged().await;
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.attached = Some(Endpoint {
                udid: UDID.into(),
                device_id: FIRST_ID,
                link: Link::Wifi,
                network_address: Some("192.168.10.31:0".parse().unwrap()),
            });
            t.pairing_task = Some(pt.abort_handle());
            t.attach_task = Some(at.abort_handle());
        }
        shared.set_targets(std::iter::empty::<&str>());
        wait_until(|| pt_dropped.load(Ordering::SeqCst) && at_dropped.load(Ordering::SeqCst)).await;
        assert_eq!(changes.load(Ordering::SeqCst), 1);

        // 2. DiscoveryInner::drop aborts manager, pairing_task, and attach_task, and clears targets.
        let shared2 = Arc::new(Shared::new(|| {}));
        shared2.set_targets([UDID]);
        let (mgr, mgr_dropped) = spawn_flagged().await;
        let (pt2, pt2_dropped) = spawn_flagged().await;
        let (at2, at2_dropped) = spawn_flagged().await;
        {
            let mut targets = shared2.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing_task = Some(pt2.abort_handle());
            t.attach_task = Some(at2.abort_handle());
        }
        let inner = DiscoveryInner { shared: shared2.clone(), manager: mgr.abort_handle(), mdns: None };
        drop(inner);
        wait_until(|| {
            mgr_dropped.load(Ordering::SeqCst)
                && pt2_dropped.load(Ordering::SeqCst)
                && at2_dropped.load(Ordering::SeqCst)
        })
        .await;
        assert!(shared2.lock_targets().is_empty());
    }

    /// B2: if a background pairing re-read fails while a heartbeat is attached, the existing pairing record and live
    /// heartbeat stay intact, `last_reason` records `PairingUnavailable`, and a later successful re-read clears it.
    #[tokio::test]
    async fn refresh_while_attached_keeps_pairing_and_heartbeat_when_reread_fails() {
        const UDID: &str = "00008130-1111";
        let changes = Arc::new(AtomicU32::new(0));
        let counter = changes.clone();
        let shared = Arc::new(Shared::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        shared.set_targets([UDID]);

        let (hb, hb_dropped) = spawn_flagged().await;
        let ep = Endpoint {
            udid: UDID.into(),
            device_id: FIRST_ID,
            link: Link::Wifi,
            network_address: Some("192.168.10.31:0".parse().unwrap()),
        };
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-KEEP", "aa:bb:cc:dd:ee:ff"));
            t.last_id = Some(FIRST_ID);
            t.attached = Some(ep.clone());
            t.attach_task = Some(hb.abort_handle());
        }

        let attempt = Arc::new(AtomicU32::new(0));
        let attempt_c = attempt.clone();
        let reader: PairingReader = Arc::new(move |_| {
            let n = attempt_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    Err(DeviceError::Idevice("usbmuxd unavailable".into()))
                } else {
                    Ok(test_pairing("HOST-KEEP", "aa:bb:cc:dd:ee:ff"))
                }
            })
        });
        let attacher: AttachStarter = Arc::new(|_, _| {});
        let mgr = tokio::spawn(manage_with(shared.clone(), reader, attacher));

        shared.refresh(UDID);
        wait_until(|| {
            attempt.load(Ordering::SeqCst) == 1 && shared.lock_targets().get(UDID).unwrap().pairing_task.is_none()
        })
        .await;
        tokio::task::yield_now().await;

        assert!(!hb_dropped.load(Ordering::SeqCst), "failed pairing re-read must keep live heartbeat");
        assert_eq!(changes.load(Ordering::SeqCst), 0);
        assert_eq!(shared.pairing_for(&ep).unwrap().host_id, "HOST-KEEP");
        assert!(matches!(shared.report(UDID).unwrap().last_reason, Some(LostReason::PairingUnavailable(_))));

        // Subsequent successful refresh clears PairingUnavailable while keeping the heartbeat alive.
        shared.refresh(UDID);
        wait_until(|| {
            attempt.load(Ordering::SeqCst) == 2 && shared.lock_targets().get(UDID).unwrap().pairing_task.is_none()
        })
        .await;
        assert!(!hb_dropped.load(Ordering::SeqCst));
        assert_eq!(shared.report(UDID).unwrap().last_reason, None);

        mgr.abort();
        hb.abort();
    }

    /// B2: `try_attach` refuses to start an attach round while `reread_pairing`, `pairing_task`, or `attach_task` is
    /// active, closing the race window between `manage` collecting targets and `try_attach` locking `targets`.
    #[tokio::test]
    async fn try_attach_guards_against_concurrent_pairing_reread_and_active_attach() {
        const UDID: &str = "00008130-2222";
        let shared = Arc::new(Shared::new(|| {}));
        shared.set_targets([UDID]);
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.pairing = Some(test_pairing("HOST-A", "aa:bb:cc:dd:ee:ff"));
            t.reached = Some("192.168.10.31:0".parse().unwrap());
            t.reread_pairing = true;
        }
        try_attach(&shared, UDID);
        assert!(shared.lock_targets().get(UDID).unwrap().attach_task.is_none());
        assert!(shared.lock_targets().get(UDID).unwrap().last_id.is_none());

        let (pt, _) = spawn_flagged().await;
        {
            let mut targets = shared.lock_targets();
            let t = targets.get_mut(UDID).unwrap();
            t.reread_pairing = false;
            t.pairing_task = Some(pt.abort_handle());
        }
        try_attach(&shared, UDID);
        assert!(shared.lock_targets().get(UDID).unwrap().attach_task.is_none());
        assert!(shared.lock_targets().get(UDID).unwrap().last_id.is_none());
        pt.abort();
    }

    /// S6-mdns: `shutdown_mdns_with_retry` retries only `mdns_sd::Error::Again` with bounded backoff and returns
    /// immediately on `Ok` or any non-`Again` error.
    #[test]
    fn shutdown_mdns_retries_only_again_with_bounded_backoff() {
        let delay = Duration::from_millis(5);

        // 1. Immediate Ok: 1 call, 0 sleeps.
        let mut calls = 0usize;
        let mut sleeps = Vec::new();
        let res = shutdown_mdns_with_retry(
            MDNS_SHUTDOWN_ATTEMPTS,
            delay,
            || {
                calls += 1;
                Ok(())
            },
            |d| sleeps.push(d),
        );
        assert!(res.is_ok());
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());

        // 2. Transient Again x3 then Ok: 4 calls, 3 sleeps of `delay`.
        let mut calls = 0usize;
        let mut sleeps = Vec::new();
        let res = shutdown_mdns_with_retry(
            MDNS_SHUTDOWN_ATTEMPTS,
            delay,
            || {
                calls += 1;
                if calls <= 3 { Err(mdns_sd::Error::Again) } else { Ok(()) }
            },
            |d| sleeps.push(d),
        );
        assert!(res.is_ok());
        assert_eq!(calls, 4);
        assert_eq!(sleeps, [delay, delay, delay]);

        // 3. Persistent Again: stops at `max_attempts` with `max_attempts - 1` sleeps (no trailing sleep).
        let mut calls = 0usize;
        let mut sleeps = Vec::new();
        let res: std::result::Result<(), mdns_sd::Error> = shutdown_mdns_with_retry(
            MDNS_SHUTDOWN_ATTEMPTS,
            delay,
            || {
                calls += 1;
                Err(mdns_sd::Error::Again)
            },
            |d| sleeps.push(d),
        );
        assert!(matches!(res, Err(mdns_sd::Error::Again)));
        assert_eq!(calls, MDNS_SHUTDOWN_ATTEMPTS);
        assert_eq!(sleeps.len(), MDNS_SHUTDOWN_ATTEMPTS - 1);

        // 4. Non-Again errors (DaemonShutdown / Msg) stop immediately without sleeping.
        for err in [mdns_sd::Error::DaemonShutdown, mdns_sd::Error::Msg("broken".into())] {
            let mut calls = 0usize;
            let mut sleeps = Vec::new();
            let mut err = Some(err);
            let res: std::result::Result<(), mdns_sd::Error> = shutdown_mdns_with_retry(
                MDNS_SHUTDOWN_ATTEMPTS,
                delay,
                || {
                    calls += 1;
                    Err(err.take().unwrap())
                },
                |d| sleeps.push(d),
            );
            assert!(res.is_err());
            assert_eq!(calls, 1);
            assert!(sleeps.is_empty());
        }
    }
}
