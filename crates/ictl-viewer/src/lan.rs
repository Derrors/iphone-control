//! Who may reach the control page (docs/task-control.md 7.2, D3).
//!
//! By default the page is on `127.0.0.1` only, as before. With `viewer --lan` (`IPHONE_CONTROL_VIEWER_LAN=1`) the
//! same port listens on every IPv4 interface, so the page can be opened from another machine on the local network;
//! it speaks HTTPS there (`super::tls`) and needs the login like everywhere (`super::auth`). Besides the login:
//!
//! - connections only from loopback, private (10/8, 172.16/12, 192.168/16), link-local (169.254/16) and CGNAT
//!   (100.64/10, which Tailscale uses) addresses: a machine reachable from the internet isn't operated from there;
//! - the `Host` header must name this machine (loopback names, its host name and `<name>.local`, its interfaces'
//!   addresses, names given with `--lan-host`), against DNS rebinding;
//! - an action's `Origin` must be this page at one of those names, against other web pages posting to it.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];
/// Periodic TTL for refreshing live NIC IPv4 addresses in `--lan` mode (handles DHCP renewals and boot-before-DHCP).
const REFRESH_TTL: Duration = Duration::from_secs(15);
/// Minimum interval between forced refreshes triggered by an unrecognized `Host`/`Origin` header.
const MISS_REFRESH_MIN: Duration = Duration::from_secs(2);

struct DynamicAddrs {
    ips: Vec<Ipv4Addr>,
    strings: Vec<String>,
    refreshed: Instant,
    /// Last miss-triggered refresh timestamp; kept independent of [`Self::refreshed`] so startup initialization and
    /// periodic `REFRESH_TTL` probes never consume the first miss-refresh budget (a fresh DHCP IP arriving within
    /// `MISS_REFRESH_MIN` of startup or a periodic refresh still probes immediately on first contact).
    last_miss_refresh: Option<Instant>,
    probe: Arc<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>,
    refresh_ttl: Duration,
    miss_refresh_min: Duration,
}

impl std::fmt::Debug for DynamicAddrs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicAddrs").field("ips", &self.ips).finish()
    }
}

impl DynamicAddrs {
    fn new(
        probe: Arc<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>,
        refresh_ttl: Duration,
        miss_refresh_min: Duration,
    ) -> Self {
        let ips: Vec<Ipv4Addr> = probe().into_iter().filter(|a| !a.is_loopback()).collect();
        let strings = ips.iter().map(Ipv4Addr::to_string).collect();
        Self { ips, strings, refreshed: Instant::now(), last_miss_refresh: None, probe, refresh_ttl, miss_refresh_min }
    }

    fn refresh_now(&mut self) {
        self.ips = (self.probe)().into_iter().filter(|a| !a.is_loopback()).collect();
        self.strings = self.ips.iter().map(Ipv4Addr::to_string).collect();
        self.refreshed = Instant::now();
    }

    fn refresh_if_stale(&mut self) {
        if self.refreshed.elapsed() >= self.refresh_ttl {
            self.refresh_now();
        }
    }

    /// Probes interfaces immediately on an unrecognized local IP / `Host`, rate-limited only by `miss_refresh_min`
    /// since the previous miss-triggered probe (not by startup or periodic `REFRESH_TTL` refreshes).
    fn refresh_on_miss(&mut self) -> bool {
        if self.last_miss_refresh.is_some_and(|at| at.elapsed() < self.miss_refresh_min) {
            return false;
        }
        self.last_miss_refresh = Some(Instant::now());
        self.refresh_now();
        true
    }
}

/// The names the page answers to
#[derive(Debug, Clone)]
pub struct Access {
    lan: bool,
    /// Static allowed names besides loopback (hostname, `<host>.local`, `--lan-host`), lowercase; IPv6 in brackets
    hosts: Vec<String>,
    /// Live interface IPv4 addresses (refreshed periodically in `--lan` mode so DHCP IP changes never cause permanent 403s)
    dynamic: Option<Arc<Mutex<DynamicAddrs>>>,
}

impl Access {
    /// `127.0.0.1` only
    pub fn local() -> Self {
        Self { lan: false, hosts: Vec::new(), dynamic: None }
    }

    /// Every IPv4 interface: this machine's names and live interface addresses, plus `extra` (`--lan-host`)
    pub fn lan(extra: &[String]) -> Self {
        Self::lan_with_probe_and_ttls(extra, Arc::new(interface_ipv4s), REFRESH_TTL, MISS_REFRESH_MIN)
    }

    #[cfg(test)]
    pub(crate) fn lan_with_probe(extra: &[String], probe: Arc<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>) -> Self {
        Self::lan_with_probe_and_ttls(extra, probe, REFRESH_TTL, MISS_REFRESH_MIN)
    }

    fn lan_with_probe_and_ttls(
        extra: &[String],
        probe: Arc<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>,
        refresh_ttl: Duration,
        miss_refresh_min: Duration,
    ) -> Self {
        let mut names: Vec<String> = Vec::new();
        if let Some(h) = hostname() {
            if !h.contains('.') {
                names.push(format!("{h}.local"));
            }
            names.push(h);
        }
        names.extend(extra.iter().cloned());
        let mut a = Self::with_hosts(names);
        a.dynamic = Some(Arc::new(Mutex::new(DynamicAddrs::new(probe, refresh_ttl, miss_refresh_min))));
        a
    }

    /// Open to the network, answering to `names` (and the loopback names)
    pub fn with_hosts(names: impl IntoIterator<Item = String>) -> Self {
        let mut hosts: Vec<String> = Vec::new();
        for n in names {
            let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
            if !n.is_empty() && !LOOPBACK.contains(&n.as_str()) && !hosts.contains(&n) {
                hosts.push(n);
            }
        }
        Self { lan: true, hosts, dynamic: None }
    }

    pub fn is_lan(&self) -> bool {
        self.lan
    }

    /// Where to listen
    pub fn bind_ip(&self) -> Ipv4Addr {
        if self.lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST }
    }

    /// This machine's current non-loopback IPv4 addresses (for the startup message)
    pub fn addresses(&self) -> Vec<Ipv4Addr> {
        let Some(dyn_addrs) = &self.dynamic else { return Vec::new() };
        let mut d = dyn_addrs.lock().unwrap_or_else(|p| p.into_inner());
        d.refresh_if_stale();
        d.ips.clone()
    }

    fn knows(&self, name: &str) -> bool {
        if LOOPBACK.contains(&name) {
            return true;
        }
        if !self.lan {
            return false;
        }
        if self.hosts.iter().any(|h| h == name) {
            return true;
        }
        let Some(dyn_addrs) = &self.dynamic else { return false };
        let mut d = dyn_addrs.lock().unwrap_or_else(|p| p.into_inner());
        d.refresh_if_stale();
        if d.strings.iter().any(|h| h == name) {
            return true;
        }
        // On a miss, refresh immediately (rate-limited independently of startup/periodic TTL) so a fresh DHCP lease
        // works on the very first request even within `MISS_REFRESH_MIN` of startup or a periodic refresh.
        if d.refresh_on_miss() {
            return d.strings.iter().any(|h| h == name);
        }
        false
    }

    /// The names the page answers to, for its certificate: the loopback ones too, IPv6 without brackets
    pub fn names(&self) -> Vec<String> {
        self.names_for_tls(None)
    }

    /// Like [`Self::names`], also triggering a rate-limited immediate interface probe when an incoming TLS connection
    /// lands on a non-loopback local IPv4 address not yet in the cached interface list (so a fresh DHCP IP triggers a
    /// hot leaf SAN re-sign on the very first TLS handshake without waiting for `REFRESH_TTL`).
    pub(crate) fn names_for_tls(&self, local_ip: Option<IpAddr>) -> Vec<String> {
        let mut v: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
        for h in &self.hosts {
            let clean = h.trim_start_matches('[').trim_end_matches(']').to_owned();
            if !v.contains(&clean) {
                v.push(clean);
            }
        }
        if let Some(dyn_addrs) = &self.dynamic {
            let mut d = dyn_addrs.lock().unwrap_or_else(|p| p.into_inner());
            d.refresh_if_stale();
            if let Some(IpAddr::V4(v4)) = local_ip.map(|ip| ip.to_canonical())
                && !v4.is_loopback()
                && !d.ips.contains(&v4)
            {
                d.refresh_on_miss();
            }
            for s in &d.strings {
                if !v.contains(s) {
                    v.push(s.clone());
                }
            }
        }
        v
    }

    /// The request's `Host` names this machine
    pub fn host_allowed(&self, head: &[u8]) -> bool {
        host_header(head).is_some_and(|h| self.knows(&h))
    }

    /// An action's `Origin` is this page: `http://` or `https://<a known name>:<port>`, as this server serves it.
    /// `tls`: HTTPS is on, and plain HTTP is served to this machine only (the network is sent to HTTPS); off, this
    /// server speaks plain HTTP only, and no page of it is `https://`
    pub fn origin_allowed(&self, origin: &str, port: u16, tls: bool) -> bool {
        let (rest, https) = match (origin.strip_prefix("http://"), origin.strip_prefix("https://")) {
            (Some(r), _) => (r, false),
            (_, Some(r)) => (r, true),
            _ => return false,
        };
        let rest = rest.to_ascii_lowercase();
        // a browser leaves the scheme's default port out
        let default = if https { 443 } else { 80 };
        // `[::1]` has colons but no port: what follows the last one isn't a number there
        let (name, p) = match rest.rsplit_once(':').and_then(|(n, p)| Some((n, p.parse::<u16>().ok()?))) {
            Some(np) => np,
            None => (rest.as_str(), default),
        };
        let scheme_served = match (tls, https) {
            (true, true) | (false, false) => true,
            // plain HTTP with HTTPS on: from this machine only
            (true, false) => LOOPBACK.contains(&name),
            (false, true) => false,
        };
        p == port && scheme_served && self.knows(name)
    }
}

/// A connection from this address may be served (on the local network only)
pub fn peer_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let [o0, o1, ..] = a.octets();
            a.is_loopback() || a.is_private() || a.is_link_local() || (o0 == 100 && (o1 & 0xc0) == 64)
        }
        IpAddr::V6(a) => {
            let s0 = a.segments()[0];
            a.is_loopback()
                || (s0 & 0xfe00) == 0xfc00
                || (s0 & 0xffc0) == 0xfe80
                || a.to_ipv4_mapped().is_some_and(|v4| peer_allowed(IpAddr::V4(v4)))
        }
    }
}

/// The `Host` header's name without the port, lowercase; an IPv6 address in brackets
/// The `Host` header's name, lowercase, without the port; IPv6 in brackets
pub fn host_header(head: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(head);
    let host = text.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("host").then(|| v.trim().to_ascii_lowercase())
    })?;
    Some(match host.strip_prefix('[') {
        Some(rest) => format!("[{}]", rest.split(']').next().unwrap_or_default()),
        None => host.split(':').next().unwrap_or_default().trim_end_matches('.').to_owned(),
    })
}

#[cfg(windows)]
fn hostname() -> Option<String> {
    let name = std::env::var("COMPUTERNAME").ok()?.trim().to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

/// The IPv4 addresses of this machine's interfaces (GetAdaptersAddresses, through if-addrs)
#[cfg(windows)]
fn interface_ipv4s() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let std::net::IpAddr::V4(ip) = i.ip()
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

#[cfg(unix)]
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at most that many bytes
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..end]).ok()?.trim().to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

/// The IPv4 addresses of this machine's interfaces
#[cfg(unix)]
fn interface_ipv4s() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, which is walked read-only and freed once
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut p = list;
        while !p.is_null() {
            let a = (*p).ifa_addr;
            if !a.is_null() && i32::from((*a).sa_family) == libc::AF_INET {
                let sin = &*(a as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(host: &str) -> Vec<u8> {
        format!("GET /api/status HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes()
    }

    #[test]
    fn only_the_local_network_may_connect() {
        for ok in [
            "127.0.0.1",
            "10.1.2.3",
            "172.20.0.5",
            "192.168.10.15",
            "169.254.1.1",
            "100.100.1.1",
            "::1",
            "fd7a:115c::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(peer_allowed(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "1.1.1.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!peer_allowed(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn without_lan_only_loopback_names() {
        let a = Access::local();
        assert!(!a.is_lan());
        assert_eq!(a.bind_ip(), Ipv4Addr::LOCALHOST);
        for h in ["127.0.0.1:8202", "localhost:8202", "[::1]:8202", "LOCALHOST"] {
            assert!(a.host_allowed(&head(h)), "{h}");
        }
        assert!(!a.host_allowed(&head("192.168.10.100:8202")), "the network's name for it doesn't count");
        assert!(!a.host_allowed(b"GET / HTTP/1.1\r\n\r\n"), "no Host");
        assert!(a.origin_allowed("http://127.0.0.1:8202", 8202, false));
        assert!(!a.origin_allowed("http://192.168.10.100:8202", 8202, false));
    }

    #[test]
    fn on_the_lan_its_own_names_but_no_others() {
        let a = Access::with_hosts(["192.168.10.100".into(), "NAS.local.".into(), "nas".into(), "localhost".into()]);
        assert!(a.is_lan());
        assert_eq!(a.bind_ip(), Ipv4Addr::UNSPECIFIED);
        for h in ["192.168.10.100:8202", "nas.local", "NAS:8202", "127.0.0.1:8202"] {
            assert!(a.host_allowed(&head(h)), "{h}");
        }
        // DNS rebinding: a name that resolves to this machine but isn't one of its own
        for h in ["evil.example:8202", "192.168.10.101:8202", "nas.evil.example"] {
            assert!(!a.host_allowed(&head(h)), "{h}");
        }
        assert!(a.origin_allowed("http://192.168.10.100:8202", 8202, false));
        assert!(a.origin_allowed("http://NAS.local:8202", 8202, false));
        assert!(a.origin_allowed("https://192.168.10.100:8202", 8202, true), "the page over HTTPS");
        assert!(!a.origin_allowed("https://evil.example:8202", 8202, true));
        assert!(!a.origin_allowed("ftp://192.168.10.100:8202", 8202, false));
        assert!(!a.origin_allowed("http://192.168.10.100:3000", 8202, false), "another port");
        assert!(!a.origin_allowed("http://evil.example:8202", 8202, false));
        assert!(!a.origin_allowed("null", 8202, false));
        // the scheme's default port, which a browser leaves out
        assert!(a.origin_allowed("https://nas.local", 443, true) && a.origin_allowed("http://nas.local", 80, false));
        assert!(
            !a.origin_allowed("https://nas.local", 8202, true) && !a.origin_allowed("http://nas.local", 443, false)
        );
        // the scheme this server serves: with HTTPS on, plain HTTP only for this machine; off, no HTTPS page at all
        assert!(!a.origin_allowed("http://nas.local:8202", 8202, true), "the network gets HTTPS");
        assert!(
            a.origin_allowed("http://127.0.0.1:8202", 8202, true)
                && a.origin_allowed("http://localhost:8202", 8202, true)
        );
        assert!(!a.origin_allowed("https://192.168.10.100:8202", 8202, false), "no HTTPS here");
        // what its certificate covers
        assert_eq!(a.names(), ["localhost", "127.0.0.1", "::1", "192.168.10.100", "nas.local", "nas"]);
        assert_eq!(Access::with_hosts(["[fd00::5]".into()]).names()[3], "fd00::5");
    }

    #[test]
    fn this_machine_has_addresses() {
        assert!(interface_ipv4s().contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn lan_access_refreshes_interface_ips_after_dhcp_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let current = Arc::new(Mutex::new(vec![Ipv4Addr::new(192, 168, 1, 10)]));
        let probes = Arc::new(AtomicUsize::new(0));
        let probe_ref = current.clone();
        let probe_cnt = probes.clone();
        let a = Access::lan_with_probe(
            &[],
            Arc::new(move || {
                probe_cnt.fetch_add(1, Ordering::AcqRel);
                probe_ref.lock().unwrap().clone()
            }),
        );
        assert_eq!(probes.load(Ordering::Acquire), 1, "startup probes interfaces once");
        assert!(a.host_allowed(&head("192.168.1.10:8202")));

        // Boot-before-DHCP: a new IP arriving < 2 s after startup MUST be discovered immediately on first miss
        // because startup does not consume `last_miss_refresh`.
        *current.lock().unwrap() = vec![Ipv4Addr::new(192, 168, 1, 99)];
        assert!(
            a.host_allowed(&head("192.168.1.99:8202")),
            "new DHCP IP arriving right after startup must be accepted on first request"
        );
        assert_eq!(probes.load(Ordering::Acquire), 2);
        assert!(!a.host_allowed(&head("192.168.1.10:8202")), "old released IP must be dropped after refresh");
        assert_eq!(a.addresses(), vec![Ipv4Addr::new(192, 168, 1, 99)]);

        // Repeated unknown-host misses within `MISS_REFRESH_MIN` (2 s) are strictly throttled (zero extra probes).
        for _ in 0..5 {
            assert!(!a.host_allowed(&head("192.168.1.250:8202")));
        }
        assert_eq!(probes.load(Ordering::Acquire), 2, "misses within MISS_REFRESH_MIN must not re-probe");

        // Even right after a fresh periodic refresh (`refreshed = Instant::now()`), once `last_miss_refresh` is past
        // `MISS_REFRESH_MIN`, `names_for_tls` probes immediately for a new local IPv4 (including IPv4-mapped IPv6).
        current.lock().unwrap().push(Ipv4Addr::new(192, 168, 50, 88));
        {
            let mut d = a.dynamic.as_ref().unwrap().lock().unwrap();
            d.refreshed = Instant::now();
            d.last_miss_refresh = Some(Instant::now() - MISS_REFRESH_MIN - Duration::from_millis(10));
        }
        let mapped: IpAddr = "::ffff:192.168.50.88".parse().unwrap();
        let tls_names = a.names_for_tls(Some(mapped));
        assert_eq!(probes.load(Ordering::Acquire), 3);
        assert!(tls_names.contains(&"192.168.50.88".to_owned()), "names_for_tls must discover new IP: {tls_names:?}");
    }
}
