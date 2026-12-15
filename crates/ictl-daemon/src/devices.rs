//! 接着多台设备时：列出来、选一台控制。
//!
//! 同一时间只控制一台（一个 WDA 会话、一把设备锁）。选哪台见 [`crate::machine::pick_device`]：
//! 选定了就只认那一台；没选定时正在控制的那台一直用到它断开。切换时拆掉上一台的会话，在新的一台上拉起 WDA

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use ictl_device::{Device, DeviceInfo, Endpoint, Link};

use crate::core::{Daemon, Elsewhere, Inner, Persisted, device_label};

/// 按 UDID 或设备名找设备，返回下标：先比 UDID（不分大小写），再比设备名，最后是设备名包含这段文字且只有一台
pub fn resolve_device(devices: &[DeviceInfo], query: &str) -> Result<usize, String> {
    let q = query.trim();
    let listed = || devices.iter().map(device_label).collect::<Vec<_>>().join(ictl_l10n::tr!("、", ", "));
    if devices.is_empty() {
        return Err(ictl_l10n::tr!("没有接着设备", "No device connected").into());
    }
    if let Some(i) = devices.iter().position(|d| d.udid.eq_ignore_ascii_case(q)) {
        return Ok(i);
    }
    let by_name: Vec<usize> = (0..devices.len()).filter(|&i| devices[i].name == q).collect();
    let hits = if by_name.is_empty() {
        let lq = q.to_lowercase();
        (0..devices.len()).filter(|&i| !lq.is_empty() && devices[i].name.to_lowercase().contains(&lq)).collect()
    } else {
        by_name
    };
    match hits[..] {
        [i] => Ok(i),
        [] => Err(ictl_l10n::trf!("没有接着「{q}」,接着的有 {}", "“{q}” is not connected; connected are {}", listed())),
        _ => Err(ictl_l10n::trf!(
            "「{q}」对上了不止一台:{};用 UDID 指定",
            "“{q}” matches more than one device: {}; use the UDID",
            hits.iter().map(|&i| device_label(&devices[i])).collect::<Vec<_>>().join(ictl_l10n::tr!("、", ", "))
        )),
    }
}

#[derive(Clone)]
pub(crate) struct Missing {
    pub udid: String,
    pub link: Link,
    pub since: Instant,
    pub was_ready: bool,
}

/// Keep usbmuxd's device ordering, with exactly one preferred endpoint per phone.
pub(crate) fn merge_endpoints(all: Vec<Endpoint>, state: &Persisted) -> (Vec<Endpoint>, HashMap<String, Vec<Link>>) {
    let mut preferred: Vec<Endpoint> = Vec::new();
    let mut links = HashMap::<String, Vec<Link>>::new();
    for ep in all {
        if (ep.link == Link::Wifi && (!state.wifi_enabled(&ep.udid) || state.wifi_is_blocked(&ep.udid)))
            || (ep.link == Link::Remote && !state.remote_enabled(&ep.udid))
        {
            continue;
        }
        if let Some(entry) = preferred.iter_mut().find(|p| p.udid.eq_ignore_ascii_case(&ep.udid)) {
            let mut available = links.remove(&entry.udid).unwrap_or_default();
            if !available.contains(&ep.link) {
                available.push(ep.link);
            }
            let wireless =
                if state.remote_preferred.contains(&ep.udid.to_ascii_uppercase()) { Link::Remote } else { Link::Wifi };
            if ep.link == Link::Usb || (ep.link == wireless && entry.link != Link::Usb && entry.link != ep.link) {
                *entry = ep;
            }
            links.insert(entry.udid.clone(), available);
        } else {
            links.insert(ep.udid.clone(), vec![ep.link]);
            preferred.push(ep);
        }
    }
    (preferred, links)
}

pub fn link_label(link: Link, links: &[Link]) -> &'static str {
    match link {
        Link::Remote => "RemotePairing (Wi-Fi)",
        Link::Wifi => ictl_l10n::tr!("经 Wi-Fi", "via Wi-Fi"),
        Link::Usb if links.contains(&Link::Wifi) => ictl_l10n::tr!("USB（Wi-Fi 也可用）", "USB (Wi-Fi also available)"),
        Link::Usb => "USB",
    }
}

/// The event log's line for a handoff. The link's bare name: [`link_label`] says 经 Wi-Fi, which read
/// 「改经 经 Wi-Fi 控制」
pub(crate) fn switched_log(link: Link) -> String {
    let label = match link {
        Link::Usb => "USB",
        Link::Remote => "RemotePairing",
        Link::Wifi => "Wi-Fi",
    };
    ictl_l10n::log_trf!("改经 {label} 控制", "Switched connection: {label}")
}

const METADATA_RETRY: Duration = Duration::from_secs(60);
/// Other devices' details are read in the background, this many at a time, each within [`PROBE_BUDGET`]
/// (docs/dev/multi-instance-plan.md 4.1)
pub(crate) const PROBES_AT_ONCE: usize = 2;
const PROBE_BUDGET: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct CachedInfo {
    pub value: Option<DeviceInfo>,
    retry_at: Option<Instant>,
}

impl CachedInfo {
    /// Whether the details are to be read now: incomplete, and not tried within [`METADATA_RETRY`]. A read due is
    /// counted as tried
    fn due(&mut self, now: Instant) -> bool {
        if self.retry_at.is_some_and(|retry| now < retry) {
            return false;
        }
        if self
            .value
            .as_ref()
            .is_some_and(|i| !i.name.is_empty() && !i.product_type.is_empty() && !i.product_version.is_empty())
        {
            return false;
        }
        self.retry_at = Some(now + METADATA_RETRY);
        true
    }

    /// Takes what a read gave, keeping the fields it left empty from before
    fn take(&mut self, mut info: DeviceInfo) {
        if let Some(cached) = &self.value {
            for (field, previous) in [
                (&mut info.product_type, &cached.product_type),
                (&mut info.name, &cached.name),
                (&mut info.product_version, &cached.product_version),
            ] {
                if field.is_empty() {
                    field.clone_from(previous);
                }
            }
        }
        self.value = Some(info);
    }
}

#[cfg(test)]
impl CachedInfo {
    /// [`Self::due`], then the read's details [`taken`](Self::take)
    async fn refresh(&mut self, now: Instant, probe: impl Future<Output = Option<DeviceInfo>>) {
        if self.due(now)
            && let Some(info) = probe.await
        {
            self.take(info);
        }
    }
}

/// Details read in the background, by UDID and the usbmuxd connection they were read over ([`Daemon::probed`])
pub(crate) type Probed = std::sync::Arc<std::sync::Mutex<HashMap<(String, u32), DeviceInfo>>>;

/// Reads a device other than the one controlled, for display (#243)
struct Aside {
    slot: Probed,
    probes: std::sync::Arc<tokio::sync::Semaphore>,
    dir: std::path::PathBuf,
    me: String,
}

impl Aside {
    /// Under a probe's lease, within [`PROBE_BUDGET`]; a device another instance controls is described by its
    /// lease's hint instead
    async fn read(self, d: Endpoint) {
        let Ok(_permit) = self.probes.acquire_owned().await else { return };
        use crate::lease::{Claim, Holder};
        let info = match crate::lease::try_claim_async(&self.dir, &d.udid, Holder::probe(&self.me)).await {
            Ok(Claim::Got(_probe)) => {
                tokio::time::timeout(PROBE_BUDGET, Device::from_endpoint(&d).info()).await.ok().and_then(Result::ok)
            }
            Ok(Claim::Held(Some(h))) if h.instance_name().is_some() => {
                Some(DeviceInfo { udid: d.udid.clone(), name: h.name, product_type: h.model, product_version: h.ios })
            }
            _ => None,
        };
        if let Some(info) = info {
            self.slot.lock().unwrap_or_else(|p| p.into_inner()).insert((d.udid, d.device_id), info);
        }
    }
}

impl Daemon {
    /// Read identity on attachment; lockdown can return partial metadata until the device is trusted.
    /// The device whose lease this instance holds is read here, under the device lock: its details are used at once
    /// (`online`). The others are read in the background and taken at the next round, each under a short lease of
    /// its own (`Aside`), so a device another instance controls is never read
    pub(crate) async fn note_connected(&self, g: &mut Inner, endpoints: Vec<Endpoint>) {
        let endpoints = endpoints
            .into_iter()
            .filter(|e| {
                e.link == Link::Usb
                    || (self.wifi_scope(&e.udid).is_ok() && self.controlled_elsewhere(g, &e.udid).is_none())
            })
            .collect();
        let (devices, links) = merge_endpoints(endpoints, &g.persisted);
        let wireless = g.conn.device().filter(|d| d.link() != Link::Usb).cloned();
        g.conn.infos.retain(|udid, _| {
            wireless.as_ref().is_some_and(|d| d.udid == *udid) || devices.iter().any(|d| d.udid == *udid)
        });
        let probed = std::mem::take(&mut *self.probed.lock().unwrap_or_else(|p| p.into_inner()));
        let now = Instant::now();
        let mine = g.conn.lease().map(|l| l.udid().to_owned());
        let mut here = Vec::new();
        for d in &devices {
            // Unplugged while Wi-Fi was listed too: the same phone, still up, so its details stay. Reading them again
            // at once fails (the wireless connection takes a few seconds to carry lockdown) and the next read is only
            // due a minute later; without the iOS version the phone isn't prepared, so it was ready ~70 s after the
            // unplug instead of ~5 s (iPhone19,7, iOS 27.2.1)
            let usb_to_wifi = d.link == Link::Wifi
                && g.conn.connected.iter().any(|c| c.link == Link::Usb && c.udid.eq_ignore_ascii_case(&d.udid));
            if !g.conn.connected.contains(d)
                && !wireless.as_ref().is_some_and(|active| active.is_endpoint(d))
                && !usb_to_wifi
            {
                g.conn.infos.remove(&d.udid);
            }
            let cached = g.conn.infos.entry(d.udid.clone()).or_default();
            // read over this very connection: one from before a replug may be another device's state
            if let Some(info) = probed.get(&(d.udid.clone(), d.device_id)) {
                cached.take(info.clone());
            }
            if d.link != Link::Usb || !cached.due(now) {
                continue;
            }
            if mine.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(&d.udid)) {
                here.push(d.clone());
            } else {
                let aside = Aside {
                    slot: self.probed.clone(),
                    probes: self.probes.clone(),
                    dir: self.cfg.devices_dir(),
                    me: self.cfg.instance_name().to_owned(),
                };
                self.bg.spawn_local_abort(aside.read(d.clone()));
            }
        }
        // the ones read here, at once rather than one after another
        let mut reads = tokio::task::JoinSet::new();
        for d in here {
            reads.spawn_local(async move { (d.udid.clone(), Device::from_endpoint(&d).info().await.ok()) });
        }
        while let Some(done) = reads.join_next().await {
            match done {
                Ok((udid, Some(info))) => {
                    if let Some(cached) = g.conn.infos.get_mut(&udid) {
                        cached.take(info);
                    }
                }
                Ok((_, None)) => {}
                Err(e) if e.is_panic() => tracing::warn!("device metadata probe panicked: {e}"),
                Err(_) => {}
            }
        }
        g.conn.connected = devices;
        g.conn.links = links;
    }

    /// The details of the device whose lease was just taken, read now when there are none yet: `online` needs them
    /// at once (the iOS version decides how it is driven)
    /// The iOS version is read now, whatever the retry delay says: reading the device aside (before its lease was
    /// taken) may have spent it without getting there
    pub(crate) async fn read_leased(&self, g: &mut Inner, d: &Endpoint) {
        let cached = g.conn.infos.entry(d.udid.clone()).or_default();
        if cached.value.as_ref().is_some_and(|i| !i.product_version.is_empty()) {
            return;
        }
        // A Wi-Fi probe uses the selected session's retry/identity state. Before selection
        // there is only an advertised endpoint, so bound retries of that metadata probe too.
        if d.link != Link::Usb && !cached.due(Instant::now()) {
            return;
        }
        let device = g
            .conn
            .device()
            .filter(|active| active.is_endpoint(d))
            .cloned()
            .unwrap_or_else(|| self.device_from_endpoint(d));
        if let Ok(info) = device.info().await
            && let Some(cached) = g.conn.infos.get_mut(&d.udid)
        {
            cached.take(info);
        }
        if device.link() == Link::Remote && device.identity_failed() {
            self.block_remote(g, &d.udid).await;
        }
        if device.link() == Link::Wifi && device.identity_failed() {
            self.block_wifi(g, &d.udid).await;
        }
    }

    pub(crate) fn link_description(&self, g: &Inner, udid: &str) -> &'static str {
        g.conn
            .connected
            .iter()
            .find(|e| e.udid.eq_ignore_ascii_case(udid))
            .map(|e| link_label(e.link, g.conn.links.get(&e.udid).map(Vec::as_slice).unwrap_or_default()))
            .unwrap_or(ictl_l10n::tr!("离线", "offline"))
    }

    pub(crate) fn listed_devices(&self, g: &Inner) -> Vec<crate::protocol::ListedDevice> {
        self.connected_infos(g)
            .into_iter()
            .map(|i| crate::protocol::ListedDevice {
                links: g
                    .conn
                    .links
                    .get(&i.udid)
                    .into_iter()
                    .flatten()
                    .map(|l| {
                        match l {
                            Link::Usb => "usb",
                            Link::Wifi => "wifi",
                            Link::Remote => "remote",
                        }
                        .into()
                    })
                    .collect(),
                udid: i.udid,
                name: i.name,
            })
            .collect()
    }

    /// The instance controlling `udid`, when it isn't this one (its lease's hint)
    pub(crate) fn controlled_elsewhere(&self, g: &Inner, udid: &str) -> Option<String> {
        if g.conn.lease().is_some_and(|l| l.is_for(udid)) {
            return None;
        }
        crate::lease::holder(&self.cfg.devices_dir(), udid).and_then(|h| h.instance_name().map(str::to_owned))
    }

    /// What `select` refuses here, read now, every time (another instance may be under way): which of `udids`
    /// (beside the one controlled, `current`) another instance controls or, for the default instance, a named one is
    /// registered to (`may_take` in `switch.rs`); and whether `select auto` is ([`Self::restricted`]).
    /// The device hints go by it, so they offer no switch `select` refuses. A registry that can't be read: no device
    /// counted as registered (whose it is isn't known), but the default instance switches to none (`select` refuses
    /// every one, saying why), nor goes back to automatic
    pub(crate) fn switchable<'a>(&self, current: Option<&str>, udids: impl IntoIterator<Item = &'a str>) -> Switchable {
        let scan = self.cfg.instance.is_none().then(|| self.registry.cached_scan(&self.cfg.registry_dir()).ok());
        let no_auto = match &scan {
            Some(Some(s)) => s.any(),
            // a named instance is pinned; a registry that can't be read counts as having some
            _ => true,
        };
        let mut elsewhere = BTreeMap::new();
        for u in udids {
            if current.is_some_and(|c| c.eq_ignore_ascii_case(u)) {
                continue;
            }
            let controlled = crate::lease::holder(&self.cfg.devices_dir(), u)
                .and_then(|h| h.instance_name().map(str::to_owned))
                .filter(|n| n != self.cfg.instance_name())
                .map(Elsewhere::Controlled);
            let registered = || {
                let s = scan.as_ref()?.as_ref()?;
                s.reserved_by(u).map(|n| Elsewhere::Registered(n.to_owned()))
            };
            if let Some(e) = controlled.or_else(registered) {
                elsewhere.insert(u.to_owned(), e);
            }
        }
        // the default instance with a registry that can't be read
        let no_switch = matches!(scan, Some(None));
        Switchable { elsewhere, no_auto, no_switch }
    }

    pub(crate) fn list_devices_text(&self, g: &Inner, links: bool) -> String {
        let infos = self.connected_infos(g);
        if infos.is_empty() {
            let usb_only = !links && g.persisted.wifi_udids.is_empty() && g.persisted.remote_udids.is_empty();
            return match self.pinned(g) {
                Some(p) if usb_only => {
                    ictl_l10n::trf!("USB 上没有接着设备(选定的是 {p})", "No device connected over USB (selected: {p})")
                }
                None if usb_only => ictl_l10n::tr!("USB 上没有接着设备", "No device connected over USB").into(),
                Some(p) => ictl_l10n::trf!("没有接着设备(选定的是 {p})", "No device connected (selected: {p})"),
                None => ictl_l10n::tr!("没有接着设备", "No device connected").into(),
            };
        }
        let current = g.conn.device().map(|d| d.udid.as_str());
        let sw = self.switchable(current, infos.iter().map(|i| i.udid.as_str()));
        let mode = match (&self.cfg.udid, self.pinned(g)) {
            (Some(u), _) => ictl_l10n::trf!("IPHONE_UDID 固定为 {u}", "IPHONE_UDID pins {u}"),
            (None, Some(p)) => ictl_l10n::trf!("选定了 {p}", "{p} selected"),
            // beside named instances the default one doesn't choose by itself: one has to be selected
            (None, None) if sw.no_auto => ictl_l10n::tr!(
                "没选定(有命名实例时默认实例不自动选)",
                "none selected (beside named instances the default instance doesn't choose one by itself)"
            )
            .into(),
            (None, None) => ictl_l10n::tr!(
                "自动选(正在控制的那台断开才换)",
                "automatic (switches only when the controlled one disconnects)"
            )
            .into(),
        };
        let mut lines = vec![ictl_l10n::trf!("接着 {} 台,{mode}:", "{} connected, {mode}:", infos.len())];
        for i in &infos {
            let mark = if current.is_some_and(|c| c.eq_ignore_ascii_case(&i.udid)) {
                ictl_l10n::tr!("→ 正在控制 ", "→ controlled ")
            } else {
                "  "
            };
            let pin = if self.cfg.passcode_file_for(&i.udid).is_file() {
                ictl_l10n::tr!("已设", "set")
            } else {
                ictl_l10n::tr!("没设", "not set")
            };
            let by =
                sw.elsewhere.get(&i.udid).map(|e| ictl_l10n::trf!("（{}）", " ({})", e.describe())).unwrap_or_default();
            let mut label = device_label(i);
            if links {
                label.push_str(" · ");
                label.push_str(self.link_description(g, &i.udid));
            }
            lines.push(ictl_l10n::trf!(
                "{mark}{label} 自动解锁密码{pin}{by}",
                "{mark}{label} auto-unlock passcode {pin}{by}"
            ));
        }
        if sw.no_switch && infos.len() > 1 {
            lines.push(
                ictl_l10n::tr!(
                    "读不了实例登记:现在不能切换设备(iphone-control select 会说明原因)",
                    "The instance registry can't be read: no device can be switched to now (iphone-control select says why)"
                )
                .into(),
            );
        }
        // nothing to switch to when every other device is another instance's
        if self.cfg.udid.is_none() && infos.len() > 1 && sw.free(current, infos.iter().map(|i| i.udid.as_str())) {
            lines.push(if sw.no_auto {
                ictl_l10n::tr!(
                    "切换:iphone-control select 或 iphone_select_device 工具(UDID 或设备名)",
                    "Switch: iphone-control select or the iphone_select_device tool (UDID or device name)"
                )
            } else {
                ictl_l10n::tr!(
                    "切换:iphone-control select 或 iphone_select_device 工具(UDID 或设备名),auto 改回自动选",
                    "Switch: iphone-control select or the iphone_select_device tool (UDID or device name), auto to go back to automatic"
                )
            }
            .into());
        }
        lines.join("\n")
    }
}

/// What [`Daemon::switchable`] found
pub(crate) struct Switchable {
    /// The devices this instance can't switch to, by UDID
    pub elsewhere: BTreeMap<String, Elsewhere>,
    /// `select auto` is refused
    pub no_auto: bool,
    /// `select` refuses every device: the default instance can't read the registry. Not `no_auto`: beside named
    /// instances a device registered to none can still be switched to
    pub no_switch: bool,
}

impl Switchable {
    /// Whether any of `udids` other than `current` can be switched to
    pub fn free<'a>(&self, current: Option<&str>, udids: impl IntoIterator<Item = &'a str>) -> bool {
        !self.no_switch
            && udids
                .into_iter()
                .any(|u| current.is_none_or(|c| !c.eq_ignore_ascii_case(u)) && !self.elsewhere.contains_key(u))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(udid: &str, device_id: u32, link: Link) -> Endpoint {
        Endpoint { udid: udid.into(), device_id, link, network_address: None }
    }

    #[tokio::test]
    async fn default_device_listing_preserves_the_usb_line() {
        let d = crate::core::tests::test_daemon("usb-list-format");
        let mut g = d.inner.lock().await;
        let usb = endpoint("A", 1, Link::Usb);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected = vec![usb];
        g.conn.infos.entry("A".into()).or_default().take(dev("A", "Test Phone"));
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            let old = "→ controlled Test Phone (iPhone16,2 iOS 27.0, A) auto-unlock passcode not set";
            assert!(d.list_devices_text(&g, false).lines().any(|line| line == old));
            let extended = old.replace(" auto-unlock", " · USB auto-unlock");
            assert!(d.list_devices_text(&g, true).lines().any(|line| line == extended));
        });
    }

    #[test]
    fn remote_pairing_is_below_authorized_wifi_and_usb_regardless_of_order() {
        let usb = endpoint("A", 1, Link::Usb);
        let wifi = endpoint("A", 2, Link::Wifi);
        let rp = endpoint("A", 0, Link::Remote);
        let mut state = Persisted::default();
        assert!(merge_endpoints(vec![rp.clone()], &state).0.is_empty());
        state.remote_udids.insert("A".into());
        for all in [vec![rp.clone(), wifi.clone()], vec![wifi.clone(), rp.clone()]] {
            state.remote_preferred.clear();
            state.set_wifi("A", false);
            assert_eq!(merge_endpoints(all.clone(), &state).0, vec![rp.clone()]);
            state.set_wifi("A", true);
            assert_eq!(merge_endpoints(all.clone(), &state).0, vec![wifi.clone()]);
            state.remote_preferred.insert("A".into());
            assert_eq!(merge_endpoints(all.clone(), &state).0, vec![rp.clone()]);
            for index in 0..=2 {
                let mut v = all.clone();
                v.insert(index, usb.clone());
                assert_eq!(merge_endpoints(v, &state).0, vec![usb.clone()]);
            }
        }
    }
    #[test]
    fn only_enabled_network_endpoints_are_merged_with_usb() {
        let usb = endpoint("A", 3, Link::Usb);
        let wifi = endpoint("A", 8, Link::Wifi);
        let other = endpoint("B", 2, Link::Wifi);
        let mut state = Persisted::default();
        state.set_wifi("A", true);
        for all in [vec![wifi.clone(), other.clone(), usb.clone()], vec![usb.clone(), wifi.clone(), other]] {
            let (visible, links) = merge_endpoints(all, &state);
            assert_eq!(visible.as_slice(), std::slice::from_ref(&usb));
            assert_eq!(links.len(), 1);
            assert_eq!(links["A"].len(), 2);
        }
        state.block_wifi_udid("A");
        let (blocked, _) = merge_endpoints(vec![wifi.clone()], &state);
        assert!(blocked.is_empty());
        let mut state = Persisted::default();
        state.set_wifi("a", true);
        let (mixed_case, _) = merge_endpoints(vec![wifi], &state);
        assert_eq!(mixed_case.len(), 1);
        let (visible, links) = merge_endpoints(vec![endpoint("a", 8, Link::Wifi), usb.clone()], &state);
        assert_eq!(visible, [usb]);
        assert_eq!(links.len(), 1);
        assert_eq!(links["A"], [Link::Wifi, Link::Usb]);
    }

    #[tokio::test]
    async fn handoff_waits_for_the_same_phone_and_prefers_usb_on_return() {
        let d = crate::core::tests::test_daemon("wifi-handoff");
        let mut g = d.inner.lock().await;
        let now = Instant::now();
        let usb = endpoint("A", 1, Link::Usb);
        let wifi = endpoint("A", 9, Link::Wifi);
        let other = endpoint("B", 2, Link::Usb);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.persisted.wifi_udids.insert("A".into());
        g.conn.connected = vec![other.clone()];
        assert!(matches!(d.round_target_at(&mut g, now).await, crate::claim::Round::Waiting));
        // Another phone is on USB throughout.
        g.conn.infos.entry("A".into()).or_default().take(dev("A", "phone"));
        g.conn.infos.entry("B".into()).or_default().take(dev("B", "tablet"));
        assert!(
            matches!(d.round_target_at(&mut g, now + d.cfg.wifi_handoff).await, crate::claim::Round::Device(ep) if ep == other)
        );
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected.push(wifi.clone());
        assert!(matches!(d.round_target_at(&mut g, now).await, crate::claim::Round::Device(ep) if ep == wifi));
        g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
        g.conn.missing = None;
        g.conn.connected = vec![other.clone(), usb.clone()];
        assert!(matches!(d.round_target_at(&mut g, now).await, crate::claim::Round::Device(ep) if ep == usb));
        g.conn.connected = vec![other];
        assert!(matches!(d.round_target_at(&mut g, now).await, crate::claim::Round::Waiting));
        assert!(matches!(d.round_target_at(&mut g, now + crate::core::TICK * 3).await, crate::claim::Round::Offline));
        d.offline(&mut g).await;
        assert!(matches!(d.round_target_at(&mut g, now + crate::core::TICK * 4).await, crate::claim::Round::Offline));
    }

    #[tokio::test]
    async fn a_brief_wireless_dropout_preserves_metadata_for_the_same_endpoint() {
        let d = crate::core::tests::test_daemon("wifi-sleep-cache");
        let mut g = d.inner.lock().await;
        let ep = Endpoint { network_address: Some("[::1]:0".parse().unwrap()), ..endpoint("A", 9, Link::Wifi) };
        g.persisted.wifi_udids.insert(ep.udid.clone());
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.conn.connected = vec![ep.clone()];
        let info = DeviceInfo {
            udid: ep.udid.clone(),
            name: "Work phone".into(),
            product_type: "iPhone".into(),
            product_version: "27".into(),
        };
        g.conn.infos.insert(ep.udid.clone(), CachedInfo { value: Some(info), retry_at: None });
        d.note_connected(&mut g, vec![]).await;
        assert!(g.conn.connected.is_empty());
        d.note_connected(&mut g, vec![ep]).await;
        assert_eq!(g.conn.infos["A"].value.as_ref().unwrap().name, "Work phone");
        assert!(g.conn.infos["A"].retry_at.is_none(), "the cached identity required no lockdown probe");
    }

    #[test]
    fn the_handoff_log_names_each_link_once() {
        // in the log's own language, whichever it is
        let (wifi, usb) = (switched_log(Link::Wifi), switched_log(Link::Usb));
        assert!(wifi == "改经 Wi-Fi 控制" || wifi == "Switched connection: Wi-Fi", "{wifi}");
        assert!(usb == "改经 USB 控制" || usb == "Switched connection: USB", "{usb}");
    }

    #[tokio::test]
    async fn unplugging_keeps_the_details_for_the_same_phone_on_wifi() {
        let d = crate::core::tests::test_daemon("wifi-unplug-cache");
        let mut g = d.inner.lock().await;
        let usb = endpoint("A", 5, Link::Usb);
        let wifi = Endpoint { network_address: Some("[::1]:0".parse().unwrap()), ..endpoint("A", 6, Link::Wifi) };
        g.persisted.wifi_udids.insert("A".into());
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected = vec![usb.clone()];
        let complete = |udid: &str| DeviceInfo {
            udid: udid.into(),
            name: "Work phone".into(),
            product_type: "iPhone19,7".into(),
            product_version: "27.2.1".into(),
        };
        g.conn.infos.insert("A".into(), CachedInfo { value: Some(complete("A")), retry_at: None });
        d.note_connected(&mut g, vec![wifi.clone()]).await;
        assert_eq!(g.conn.connected.as_slice(), std::slice::from_ref(&wifi));
        assert_eq!(g.conn.infos["A"].value.as_ref().unwrap().product_version, "27.2.1");
        assert!(g.conn.infos["A"].retry_at.is_none(), "no lockdown read over the new wireless connection");

        // Not a handoff: back on Wi-Fi over another connection (the phone may have restarted) is read afresh
        g.conn.set_device_for_test(None);
        g.conn.connected = vec![wifi.clone()];
        g.conn.infos.insert("A".into(), CachedInfo { value: Some(complete("A")), retry_at: None });
        d.note_connected(&mut g, vec![Endpoint { device_id: 8, ..wifi }]).await;
        assert!(g.conn.infos["A"].value.as_ref().is_none_or(|i| i.product_version.is_empty()));
    }

    #[tokio::test]
    async fn old_state_grants_no_network_access_and_an_offline_grant_can_be_revoked() {
        let d = crate::core::tests::test_daemon("wifi-revoke");
        let old: crate::core::Persisted = serde_json::from_str("{}").unwrap();
        assert!(old.wifi_udids.is_empty() && old.wifi_blocked.is_empty());
        let mut g = d.inner.lock().await;
        g.persisted.wifi_udids.insert("offline".into());
        d.configure_wifi(&mut g, Some("OFFLINE"), false).await.unwrap();
        assert!(!crate::core::Persisted::load(&d.cfg.state_file()).wifi_udids.contains("offline"));
    }

    fn dev(udid: &str, name: &str) -> DeviceInfo {
        DeviceInfo {
            udid: udid.into(),
            name: name.into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.0".into(),
        }
    }

    #[tokio::test]
    async fn incomplete_metadata_retries_without_polling_lockdown_each_tick() {
        let start = Instant::now();
        let mut cached = CachedInfo::default();
        cached.refresh(start, async { None }).await;
        cached
            .refresh(start + Duration::from_secs(10), async { panic!("retried a failed query on the next tick") })
            .await;
        let mut partial = dev("A", "Tablet");
        partial.product_version.clear();
        cached.refresh(start + METADATA_RETRY, async { Some(partial) }).await;
        cached
            .refresh(start + METADATA_RETRY + Duration::from_secs(10), async {
                panic!("retried partial metadata on the next tick")
            })
            .await;
        cached.refresh(start + 2 * METADATA_RETRY, async { Some(dev("A", "")) }).await;
        let info = cached.value.as_ref().unwrap();
        assert_eq!((&*info.name, &*info.product_version), ("Tablet", "27.0"));
        cached.refresh(start + 3 * METADATA_RETRY, async { panic!("retried complete metadata") }).await;
    }

    #[test]
    fn passcode_file_is_per_device_and_stays_in_its_dir() {
        let cfg = crate::Config::for_test(std::path::Path::new("/data"));
        assert_eq!(
            cfg.passcode_file_for("00008020-00BB00BB00BB00BB"),
            cfg.passcodes_dir().join("00008020-00BB00BB00BB00BB")
        );
        let odd = cfg.passcode_file_for("../../etc/x");
        assert_eq!(odd.parent(), Some(cfg.passcodes_dir().as_path()));
        assert_ne!(cfg.passcode_file_for("A"), cfg.legacy_passcode_file());
    }

    #[test]
    fn device_is_found_by_udid_then_name() {
        let ds =
            [dev("00008130-AAAA", "Derrors 的 iPhone"), dev("00008020-BBBB", "Derrors 的 iPad"), dev("C", "iPad 2")];
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(resolve_device(&ds, "00008020-bbbb"), Ok(1));
            assert_eq!(resolve_device(&ds, "Derrors 的 iPhone"), Ok(0));
            assert_eq!(resolve_device(&ds, " iphone "), Ok(0));
            // 「iPad」两台都包含：要用 UDID 指定
            assert!(resolve_device(&ds, "ipad").unwrap_err().contains("不止一台"));
            assert!(resolve_device(&ds, "Mac").unwrap_err().contains("没有接着"));
            assert!(resolve_device(&[], "x").is_err());
            // 名字完全相同的优先于包含
            assert_eq!(resolve_device(&ds, "iPad 2"), Ok(2));
        });
    }
}
