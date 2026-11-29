//! 接着多台设备时：列出来、选一台控制。
//!
//! 同一时间只控制一台（一个 WDA 会话、一把设备锁）。选哪台见 [`crate::machine::pick_device`]：
//! 选定了就只认那一台；没选定时正在控制的那台一直用到它断开。切换时拆掉上一台的会话，在新的一台上拉起 WDA

use std::time::{Duration, Instant};

use ictl_device::{Device, DeviceInfo, Endpoint, Link};
use std::collections::{BTreeSet, HashMap};

use crate::core::{Daemon, Inner, device_label};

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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Waiting,
    Offline,
    Online(Endpoint),
}

#[derive(Clone)]
pub(crate) struct Missing {
    pub udid: String,
    pub link: Link,
    pub since: Instant,
    pub was_ready: bool,
}

/// Keep usbmuxd's device ordering, with exactly one preferred endpoint per phone.
pub(crate) fn merge_endpoints(
    all: Vec<Endpoint>,
    allowed: &BTreeSet<String>,
    blocked: &BTreeSet<String>,
) -> (Vec<Endpoint>, HashMap<String, Vec<Link>>) {
    let contains = |set: &BTreeSet<String>, udid: &str| set.iter().any(|u| u.eq_ignore_ascii_case(udid));
    let mut preferred: Vec<Endpoint> = Vec::new();
    let mut links = HashMap::<String, Vec<Link>>::new();
    for ep in all {
        if ep.link == Link::Wifi && (!contains(allowed, &ep.udid) || contains(blocked, &ep.udid)) {
            continue;
        }
        let available = links.entry(ep.udid.clone()).or_default();
        if !available.contains(&ep.link) {
            available.push(ep.link);
        }
        if let Some(entry) = preferred.iter_mut().find(|p| p.udid.eq_ignore_ascii_case(&ep.udid)) {
            if ep.link == Link::Usb {
                *entry = ep;
            }
        } else {
            preferred.push(ep);
        }
    }
    (preferred, links)
}

pub fn link_label(link: Link, links: &[Link]) -> &'static str {
    match link {
        Link::Wifi => ictl_l10n::tr!("经 Wi-Fi", "via Wi-Fi"),
        Link::Usb if links.contains(&Link::Wifi) => ictl_l10n::tr!("USB（Wi-Fi 也可用）", "USB (Wi-Fi also available)"),
        Link::Usb => "USB",
    }
}

const METADATA_RETRY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct CachedInfo {
    pub value: Option<DeviceInfo>,
    retry_at: Option<Instant>,
}

impl CachedInfo {
    async fn refresh(&mut self, now: Instant, probe: impl Future<Output = Option<DeviceInfo>>) {
        if self.retry_at.is_some_and(|retry| now < retry) {
            return;
        }
        if self
            .value
            .as_ref()
            .is_some_and(|i| !i.name.is_empty() && !i.product_type.is_empty() && !i.product_version.is_empty())
        {
            return;
        }
        self.retry_at = Some(now + METADATA_RETRY);
        if let Some(mut info) = probe.await {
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
}

impl Daemon {
    /// In automatic mode, keep the logical phone while usbmuxd is enumerating its other endpoint.
    pub(crate) fn next_connection(&self, g: &mut Inner, now: Instant) -> Next {
        let pinned = self.pinned(g);
        if let Some(d) = &g.device
            && g.persisted.wifi_enabled(&d.udid)
            && !g.persisted.wifi_is_blocked(&d.udid)
            && pinned.as_ref().is_none_or(|u| u.eq_ignore_ascii_case(&d.udid))
            && !g.connected.iter().any(|e| e.udid.eq_ignore_ascii_case(&d.udid))
        {
            let missing = g.missing.get_or_insert_with(|| Missing {
                udid: d.udid.clone(),
                link: d.link(),
                since: now,
                was_ready: g.state == crate::machine::DeviceState::Ready,
            });
            let grace = match missing.link {
                Link::Usb => self.cfg.wifi_handoff,
                Link::Wifi => crate::core::TICK * 3,
            };
            if now.duration_since(missing.since) < grace {
                return Next::Waiting;
            }
        }
        let udids: Vec<_> = g.connected.iter().map(|e| e.udid.as_str()).collect();
        let current = g.device.as_ref().map(|d| d.udid.as_str()).or(g.persisted.screen_udid.as_deref());
        let sleeping = g.missing.as_ref().filter(|m| m.link == Link::Wifi).map(|m| m.udid.as_str());
        match crate::machine::pick_device(&udids, pinned.as_deref().or(sleeping), current) {
            Some(i) => Next::Online(g.connected[i].clone()),
            None => Next::Offline,
        }
    }

    /// Read identity on attachment; lockdown can return partial metadata until the device is trusted.
    pub(crate) async fn note_connected(&self, g: &mut Inner, endpoints: Vec<Endpoint>) {
        let (mut devices, mut links) = merge_endpoints(endpoints, &g.persisted.wifi_udids, &g.persisted.wifi_blocked);
        let mut failed = Vec::new();
        // An advertisement can disappear briefly while its authenticated session stays usable.
        let wireless = g.device.as_ref().filter(|d| d.link() == Link::Wifi);
        g.infos.retain(|udid, _| wireless.is_some_and(|d| d.udid == *udid) || devices.iter().any(|d| d.udid == *udid));
        for d in &devices {
            if !g.connected.contains(d) && !wireless.is_some_and(|active| active.is_endpoint(d)) {
                g.infos.remove(&d.udid);
            }
            let cached = g.infos.entry(d.udid.clone()).or_default();
            let device = Device::from_endpoint(d);
            cached.refresh(Instant::now(), async { device.info().await.ok() }).await;
            if device.link() == Link::Wifi && device.identity_failed() {
                failed.push(d.udid.clone());
            }
        }
        for udid in failed {
            self.block_wifi(g, &udid).await;
            devices.retain(|e| e.udid != udid);
            links.remove(&udid);
        }
        g.links = links;
        g.connected = devices;
    }

    pub(crate) fn link_description(&self, g: &Inner, udid: &str) -> &'static str {
        g.connected
            .iter()
            .find(|e| e.udid == udid)
            .map(|e| link_label(e.link, g.links.get(udid).map(Vec::as_slice).unwrap_or_default()))
            .unwrap_or(ictl_l10n::tr!("离线", "offline"))
    }

    pub(crate) fn listed_devices(&self, g: &Inner) -> Vec<crate::protocol::ListedDevice> {
        self.connected_infos(g)
            .into_iter()
            .map(|i| crate::protocol::ListedDevice {
                links: g
                    .links
                    .get(&i.udid)
                    .into_iter()
                    .flatten()
                    .map(|l| {
                        match l {
                            Link::Usb => "usb",
                            Link::Wifi => "wifi",
                        }
                        .into()
                    })
                    .collect(),
                udid: i.udid,
                name: i.name,
            })
            .collect()
    }

    pub(crate) fn list_devices_text(&self, g: &Inner) -> String {
        let infos = self.connected_infos(g);
        if infos.is_empty() {
            return match self.pinned(g) {
                Some(p) => {
                    ictl_l10n::trf!("没有连接设备(选定的是 {p})", "No device connected (selected: {p})")
                }
                None => ictl_l10n::tr!("没有接着设备", "No device connected").into(),
            };
        }
        let current = g.device.as_ref().map(|d| d.udid.as_str());
        let mode = match (&self.cfg.udid, self.pinned(g)) {
            (Some(u), _) => ictl_l10n::trf!("IPHONE_UDID 固定为 {u}", "IPHONE_UDID pins {u}"),
            (None, Some(p)) => ictl_l10n::trf!("选定了 {p}", "{p} selected"),
            (None, None) => ictl_l10n::tr!(
                "自动选(正在控制的那台断开才换)",
                "automatic (switches only when the controlled one disconnects)"
            )
            .into(),
        };
        let mut lines = vec![ictl_l10n::trf!("接着 {} 台,{mode}:", "{} connected, {mode}:", infos.len())];
        for i in &infos {
            let mark = if Some(i.udid.as_str()) == current {
                ictl_l10n::tr!("→ 正在控制 ", "→ controlled ")
            } else {
                "  "
            };
            let pin = if self.cfg.passcode_file_for(&i.udid).is_file() {
                ictl_l10n::tr!("已设", "set")
            } else {
                ictl_l10n::tr!("没设", "not set")
            };
            lines.push(ictl_l10n::trf!(
                "{mark}{} · {} 自动解锁密码{pin}",
                "{mark}{} · {} auto-unlock passcode {pin}",
                device_label(i),
                self.link_description(g, &i.udid)
            ));
        }
        if self.cfg.udid.is_none() && infos.len() > 1 {
            lines.push(
                ictl_l10n::tr!(
                    "切换:iphone-control select 或 iphone_select_device 工具(UDID 或设备名),auto 改回自动选",
                    "Switch: iphone-control select or the iphone_select_device tool (UDID or device name), auto to go back to automatic"
                )
                .into(),
            );
        }
        lines.join("\n")
    }

    /// 改为控制 `query` 指的那台（UDID、设备名或 `auto`），选定的写进 state.json，重启后还记得
    pub(crate) async fn select_device(&self, g: &mut Inner, query: &str) -> crate::error::Result<String> {
        if let Ok(d) = ictl_device::list_endpoints().await {
            self.note_connected(g, d).await;
        }
        let q = query.trim();
        if q.eq_ignore_ascii_case("auto") || q == ictl_l10n::tr!("自动", "automatic") {
            if let Some(u) = &self.cfg.udid {
                return Err(ictl_l10n::trf!(
                    "IPHONE_UDID 固定为 {u};要改回自动选,先从 ~/.config/iphone-control/env 里删掉它,再重启守护进程",
                    "IPHONE_UDID pins {u}; to go back to automatic, remove it from ~/.config/iphone-control/env and restart the daemon"
                ).into());
            }
            g.missing = None;
            g.persisted.selected_udid = None;
            g.persisted.save(&self.cfg.state_file());
            return Ok(match g.info.as_ref().filter(|_| g.device.is_some()) {
                Some(i) => ictl_l10n::trf!("已改回自动选;正在控制 {},它断开时换成别的接着的设备", "Back to automatic; controlling {}, switches to another connected device when it disconnects", device_label(i)),
                None if g.connected.is_empty() => ictl_l10n::tr!("已改回自动选;现在没接设备,接上后自动控制它", "Back to automatic; no device connected now, it takes over the next one plugged in").into(),
                None => ictl_l10n::tr!("已改回自动选;10 秒内接管接着的设备,先用 iphone-control status 或 iphone_status 确认就绪", "Back to automatic; it takes over a connected device within 10 seconds, check readiness with iphone-control status or iphone_status first").into(),
            });
        }
        let infos = self.connected_infos(g);
        let target = infos[resolve_device(&infos, q)?].clone();
        if let Some(u) = &self.cfg.udid
            && !u.eq_ignore_ascii_case(&target.udid)
        {
            return Err(ictl_l10n::trf!(
                "IPHONE_UDID 固定为 {u};要换设备,先改 ~/.config/iphone-control/env 里的 IPHONE_UDID,再重启守护进程",
                "IPHONE_UDID pins {u}; to switch devices, change IPHONE_UDID in ~/.config/iphone-control/env and restart the daemon"
            ).into());
        }
        if self.cfg.udid.is_none() {
            g.persisted.selected_udid = Some(target.udid.clone());
            g.persisted.save(&self.cfg.state_file());
        }
        let label = device_label(&target);
        if g.device.as_ref().is_some_and(|d| d.udid == target.udid) {
            return Ok(ictl_l10n::trf!(
                "已经在控制 {label},之后固定控制这台",
                "Already controlling {label}; it stays selected from now on"
            ));
        }
        let endpoint = g
            .connected
            .iter()
            .find(|d| d.udid == target.udid)
            .cloned()
            .ok_or(ictl_l10n::tr!("设备刚刚断开了", "the device just disconnected"))?;
        self.online(g, &endpoint).await;
        let pin = if self.cfg.passcode_file_for(&target.udid).is_file() {
            ""
        } else {
            ictl_l10n::tr!(
                ";这台没设自动解锁密码,锁屏时要人工解锁(在这台连着时运行 iphone-control passcode set)",
                "; this device has no auto-unlock passcode, so unlock it by hand when locked (run iphone-control passcode set while it is connected)"
            )
        };
        let wait = if self.cfg.ios_backend.drives_natively(Some(&target)) {
            ictl_l10n::tr!("原生控制几秒就绪", "native control is ready in seconds")
        } else {
            ictl_l10n::tr!("WDA 起来要 10~60 秒", "WDA takes 10-60 seconds to start")
        };
        Ok(ictl_l10n::trf!(
            "已切换到 {label},之后固定控制这台。状态:{};{wait},先用 iphone-control status 或 iphone_status 确认就绪{pin}",
            "Switched to {label}; it stays selected from now on. State: {}; {wait}, check readiness with iphone-control status or iphone_status first{pin}",
            g.state.describe()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(udid: &str, device_id: u32, link: Link) -> Endpoint {
        Endpoint { udid: udid.into(), device_id, link, network_address: None }
    }

    #[test]
    fn only_enabled_network_endpoints_are_merged_with_usb() {
        let usb = endpoint("A", 3, Link::Usb);
        let wifi = endpoint("A", 8, Link::Wifi);
        let other = endpoint("B", 2, Link::Wifi);
        let enabled = BTreeSet::from(["A".into()]);
        for all in [vec![wifi.clone(), other.clone(), usb.clone()], vec![usb.clone(), wifi.clone(), other]] {
            let (visible, links) = merge_endpoints(all, &enabled, &BTreeSet::new());
            assert_eq!(visible.as_slice(), std::slice::from_ref(&usb));
            assert_eq!(links.len(), 1);
            assert_eq!(links["A"].len(), 2);
        }
        let (blocked, _) = merge_endpoints(vec![wifi.clone()], &enabled, &enabled);
        assert!(blocked.is_empty());
        let (mixed_case, _) = merge_endpoints(vec![wifi], &BTreeSet::from(["a".into()]), &BTreeSet::new());
        assert_eq!(mixed_case.len(), 1);
    }

    #[tokio::test]
    async fn handoff_waits_for_the_same_phone_and_prefers_usb_on_return() {
        let (d, dir) = crate::core::tests::test_daemon("wifi-handoff");
        let mut g = d.inner.lock().await;
        let now = Instant::now();
        let usb = endpoint("A", 1, Link::Usb);
        let wifi = endpoint("A", 9, Link::Wifi);
        let other = endpoint("B", 2, Link::Usb);
        g.device = Some(Device::from_endpoint(&usb));
        g.persisted.wifi_udids.insert("A".into());
        g.connected = vec![other.clone()];
        assert_eq!(d.next_connection(&mut g, now), Next::Waiting);
        // Another phone is on USB throughout.
        assert_eq!(d.next_connection(&mut g, now + d.cfg.wifi_handoff), Next::Online(other.clone()));
        g.connected.push(wifi.clone());
        assert_eq!(d.next_connection(&mut g, now), Next::Online(wifi.clone()));
        g.device = Some(Device::from_endpoint(&wifi));
        g.missing = None;
        g.connected = vec![other.clone(), usb.clone()];
        assert_eq!(d.next_connection(&mut g, now), Next::Online(usb));
        g.connected = vec![other];
        assert_eq!(d.next_connection(&mut g, now), Next::Waiting);
        assert_eq!(d.next_connection(&mut g, now + crate::core::TICK * 3), Next::Offline);
        d.offline(&mut g).await;
        assert_eq!(d.next_connection(&mut g, now + crate::core::TICK * 4), Next::Offline);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_brief_wireless_dropout_preserves_metadata_for_the_same_endpoint() {
        let (d, dir) = crate::core::tests::test_daemon("wifi-sleep-cache");
        let mut g = d.inner.lock().await;
        let ep = Endpoint { network_address: Some("[::1]:0".parse().unwrap()), ..endpoint("A", 9, Link::Wifi) };
        g.persisted.wifi_udids.insert(ep.udid.clone());
        g.device = Some(Device::from_endpoint(&ep));
        g.connected = vec![ep.clone()];
        let info = DeviceInfo {
            udid: ep.udid.clone(),
            name: "Work phone".into(),
            product_type: "iPhone".into(),
            product_version: "27".into(),
        };
        g.infos.insert(ep.udid.clone(), CachedInfo { value: Some(info), retry_at: None });
        d.note_connected(&mut g, vec![]).await;
        assert!(g.connected.is_empty());
        d.note_connected(&mut g, vec![ep]).await;
        assert_eq!(g.infos["A"].value.as_ref().unwrap().name, "Work phone");
        assert!(g.infos["A"].retry_at.is_none(), "the cached identity required no lockdown probe");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn old_state_grants_no_network_access_and_an_offline_grant_can_be_revoked() {
        let (d, dir) = crate::core::tests::test_daemon("wifi-revoke");
        let old: crate::core::Persisted = serde_json::from_str("{}").unwrap();
        assert!(old.wifi_udids.is_empty() && old.wifi_blocked.is_empty());
        let mut g = d.inner.lock().await;
        g.persisted.wifi_udids.insert("offline".into());
        d.configure_wifi(&mut g, Some("OFFLINE"), false).await.unwrap();
        assert!(!crate::core::Persisted::load(&d.cfg.state_file()).wifi_udids.contains("offline"));
        std::fs::remove_dir_all(dir).unwrap();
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
        let cfg = crate::Config::from_env(std::path::Path::new("/data"));
        assert_eq!(
            cfg.passcode_file_for("00008020-000925043499002E"),
            cfg.passcodes_dir().join("00008020-000925043499002E")
        );
        let odd = cfg.passcode_file_for("../../etc/x");
        assert_eq!(odd.parent(), Some(cfg.passcodes_dir().as_path()));
        assert_ne!(cfg.passcode_file_for("A"), cfg.legacy_passcode_file());
    }

    #[test]
    fn device_is_found_by_udid_then_name() {
        let ds =
            [dev("00008130-AAAA", "Derrors 的 iPhone"), dev("00008020-BBBB", "Derrors 的 iPad"), dev("C", "iPad 2")];
        assert_eq!(resolve_device(&ds, "00008020-bbbb"), Ok(1));
        assert_eq!(resolve_device(&ds, "Derrors 的 iPhone"), Ok(0));
        assert_eq!(resolve_device(&ds, " iphone "), Ok(0));
        // 「iPad」两台都包含：要用 UDID 指定
        assert!(resolve_device(&ds, "ipad").unwrap_err().contains("不止一台"));
        assert!(resolve_device(&ds, "Mac").unwrap_err().contains("没有接着"));
        assert!(resolve_device(&[], "x").is_err());
        // 名字完全相同的优先于包含
        assert_eq!(resolve_device(&ds, "iPad 2"), Ok(2));
    }
}
