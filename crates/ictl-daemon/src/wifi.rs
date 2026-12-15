//! Per-device wireless enrollment and revocation. Only USB can grant access.
use ictl_device::{Device, Link};

use crate::core::{Daemon, Inner};

pub(crate) fn finder_hint() -> &'static str {
    ictl_l10n::tr!(
        "拔线后若找不到手机，请用 USB 接回，在 Finder 的「通用」中勾选「接入 Wi-Fi 时显示此 iPhone」，然后点「应用」。",
        "If the phone disappears after unplugging, reconnect USB. In Finder > General, select “Show this iPhone when on Wi-Fi” and click Apply."
    )
}

pub(crate) fn identity_message() -> &'static str {
    ictl_l10n::tr!(
        "手机身份校验失败，请插线确认配对后运行 wifi on",
        "Phone identity verification failed; confirm pairing over USB and run wifi on"
    )
}

impl Daemon {
    /// A named or explicitly pinned instance changes only its own phone. The default instance
    /// also honors registrations (including an instance being created before its daemon starts).
    pub(crate) fn wifi_scope(&self, udid: &str) -> crate::error::Result<()> {
        if let Some(pin) = &self.cfg.udid
            && !pin.eq_ignore_ascii_case(udid)
        {
            return Err(ictl_l10n::trf!(
                "本实例固定控制 {pin}，不能更改 {udid} 的 Wi-Fi 控制",
                "This instance is pinned to {pin} and cannot change Wi-Fi control for {udid}"
            )
            .into());
        }
        self.may_take(udid)
    }

    /// The phones this daemon finds and keeps alive over Wi-Fi itself (`ICTL_WIFI_DISCOVERY`): Wi-Fi control on,
    /// within this instance's scope, identity not refused, and not another instance's (whose daemon keeps it alive:
    /// one heartbeat per phone and host)
    pub(crate) fn discovery_targets<'a>(&self, g: &'a Inner) -> Vec<&'a str> {
        g.persisted
            .wifi_udids
            .iter()
            .filter(|u| {
                !g.persisted.wifi_is_blocked(u)
                    && self.wifi_scope(u).is_ok()
                    && self.controlled_elsewhere(g, u).is_none()
            })
            .map(String::as_str)
            .collect()
    }

    /// Hands [`Self::discovery_targets`] to this daemon's owned `ictl_device::discovery::Discovery`, starting it for
    /// the first target.
    pub(crate) fn sync_discovery(&self, g: &Inner) {
        self.sync_remote(g);
        if !self.cfg.own_wifi_discovery {
            return;
        }
        let targets = self.discovery_targets(g);
        let running = {
            let mut slot = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(d) = slot.as_ref() {
                d.clone()
            } else if targets.is_empty() {
                return;
            } else {
                let wake = self.wake.clone();
                match ictl_device::discovery::Discovery::start(move || wake.notify_one()) {
                    Ok(d) => {
                        *slot = Some(d.clone());
                        d
                    }
                    Err(e) => {
                        return tracing::warn!(
                            "{}",
                            ictl_l10n::log_trf!(
                                "没能开始在局域网里找手机：{e}",
                                "Could not start looking for phones on the network: {e}"
                            )
                        );
                    }
                }
            }
        };
        running.set_targets(targets);
    }

    /// Held across both the permission write and the phone-side change. A background probe
    /// or another daemon can win the lease after an enumeration.
    pub(crate) async fn wifi_lease(&self, g: &Inner, udid: &str) -> crate::error::Result<Option<crate::lease::Lease>> {
        self.wifi_scope(udid)?;
        if g.conn.lease().is_some_and(|l| l.is_for(udid)) {
            return Ok(None);
        }
        match crate::lease::try_claim_async(
            &self.cfg.devices_dir(),
            udid,
            crate::lease::Holder::instance(self.cfg.instance_name()),
        )
        .await?
        {
            crate::lease::Claim::Got(lease) => Ok(Some(lease)),
            crate::lease::Claim::Held(holder) => {
                let by = holder.map(|h| h.by).unwrap_or_default();
                Err(ictl_l10n::trf!(
                    "设备 {udid} 正被占用（{by}），稍后再试",
                    "Device {udid} is in use ({by}); try again later"
                )
                .into())
            }
        }
    }

    pub(crate) async fn check_wifi_identity(&self, device: &Device) {
        if device.link() != Link::Usb && device.identity_failed() {
            let mut g = self.inner.lock().await;
            self.maybe_block_identity(&mut g).await;
        }
    }

    pub(crate) fn connection_issue(&self, g: &Inner) -> Option<String> {
        if g.conn.device().is_none()
            && let Some(id) = g.persisted.remote_blocked.iter().find(|u| self.wifi_scope(u).is_ok())
        {
            return Some(ictl_l10n::trf!(
                "RemotePairing 身份校验失败，请检查 {id} 并重新配对",
                "RemotePairing identity mismatch for {id}. Verify the phone and pair again."
            ));
        }
        let blocked: Vec<_> = g.persisted.wifi_blocked.iter().filter(|u| self.wifi_scope(u).is_ok()).cloned().collect();
        if g.conn.device().is_none() && !blocked.is_empty() {
            return Some(format!("{}: {}", blocked.join(", "), identity_message()));
        }
        g.conn.offline_wifi.then(|| {
            ictl_l10n::tr!("手机经 Wi-Fi 连不上（可能锁屏休眠了）", "Phone unreachable over Wi-Fi (it may be asleep)")
                .to_owned()
        })
    }

    pub(crate) fn wifi_list(&self, g: &Inner) -> String {
        let allowed: Vec<_> = g
            .persisted
            .wifi_udids
            .iter()
            .filter(|u| self.wifi_scope(u).is_ok() && self.controlled_elsewhere(g, u).is_none())
            .collect();
        if allowed.is_empty() {
            return ictl_l10n::tr!("尚未为任何设备打开 Wi-Fi 控制", "Wi-Fi control is off for all devices").into();
        }
        allowed
            .into_iter()
            .map(|u| {
                let label =
                    if g.persisted.wifi_is_blocked(u) { identity_message() } else { self.link_description(g, u) };
                format!("{u} · {label}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) async fn block_wifi(&self, g: &mut Inner, udid: &str) {
        if !g.persisted.wifi_enabled(udid) {
            return;
        }
        if g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(udid) && d.link() == Link::Wifi) {
            self.offline(g).await;
            g.conn.missing = None;
        }
        Self::hide_link(g, udid, Link::Wifi);
        if g.persisted.block_wifi_udid(udid) {
            g.persisted.save_async(self.cfg.state_file()).await;
            // its heartbeat stops now, not at the next round (one may be minutes away while a request holds `g`)
            self.sync_discovery(g);
            self.notify(g, crate::notify::Event::WifiIdentity(udid.to_owned()));
            self.publish(g);
            self.wake.notify_one();
        }
    }

    pub(crate) fn hide_link(g: &mut Inner, udid: &str, hidden: Link) {
        g.conn.connected.retain(|ep| !ep.udid.eq_ignore_ascii_case(udid) || ep.link != hidden);
        g.conn.links.retain(|key, links| {
            if key.eq_ignore_ascii_case(udid) {
                links.retain(|link| *link != hidden);
            }
            !links.is_empty()
        });
    }

    fn wifi_target(&self, g: &Inner, query: Option<&str>, on: bool) -> crate::error::Result<String> {
        let devices = &g.conn.connected;
        let enabled = &g.persisted.wifi_udids;
        let current = g.conn.device().map(|d| &d.udid).or_else(|| g.conn.missing.as_ref().map(|m| &m.udid));
        let query = query.map(str::trim);
        let named_grant = query.and_then(|q| enabled.iter().find(|u| u.eq_ignore_ascii_case(q)));
        let udid = match (query, named_grant) {
            (_, Some(u)) if !on => u.clone(),
            (Some(q), _) => {
                devices.iter().find(|i| i.udid.eq_ignore_ascii_case(q)).map(|i| i.udid.clone()).ok_or_else(|| {
                    // turning it on is done over USB: a phone that isn't plugged in is the usual reason it isn't here
                    // (unplugged after `wifi off`), not a mistyped UDID
                    if on {
                        ictl_l10n::trf!(
                            "UDID 为 {q} 的设备没有经 USB 接着：打开 Wi-Fi 控制要先用数据线连接这台手机（iphone-control devices 查看接着的设备）",
                            "Device UDID {q} isn't connected by USB: plug this phone in to enable Wi-Fi control (iphone-control devices lists the connected ones)"
                        )
                    } else {
                        ictl_l10n::trf!(
                            "没有找到 UDID 为 {q} 的设备；用 iphone-control devices 查看 UDID",
                            "Device UDID {q} was not found. See iphone-control devices for its UDID"
                        )
                    }
                })?
            }
            (None, _) => self
                .pinned(g)
                .or_else(|| current.cloned())
                .or_else(|| {
                    if !on && enabled.len() == 1 {
                        enabled.first().cloned()
                    } else if devices.len() == 1 {
                        Some(devices[0].udid.clone())
                    } else {
                        None
                    }
                })
                .ok_or(ictl_l10n::tr!("请指定设备 UDID", "Specify the device UDID"))?,
        };
        Ok(devices
            .iter()
            .map(|i| &i.udid)
            .chain(enabled.iter())
            .find(|u| u.eq_ignore_ascii_case(&udid))
            .cloned()
            .unwrap_or(udid))
    }

    pub(crate) async fn configure_wifi(
        &self,
        g: &mut Inner,
        query: Option<&str>,
        on: bool,
    ) -> crate::error::Result<String> {
        // Revocation must not wait for a wireless phone that may have disappeared.
        if on {
            self.note_connected(g, self.list_endpoints().await?).await;
        }
        let udid = self.wifi_target(g, query, on)?;
        let _lease = self.wifi_lease(g, &udid).await?;
        let usb = g
            .conn
            .connected
            .iter()
            .find(|e| e.udid.eq_ignore_ascii_case(&udid) && e.link == Link::Usb)
            .map(Device::from_endpoint);
        let mut next = g.persisted.clone();
        if on {
            let d = usb.as_ref().ok_or(ictl_l10n::tr!(
                "请用 USB 连接要启用的手机",
                "Connect this phone by USB to enable Wi-Fi control"
            ))?;
            if !d.paired().await? {
                return Err(ictl_device::DeviceError::NotPaired.into());
            }
            // This can be a different phone from the one currently controlled by the daemon.
            let info = d.info().await?;
            require_wifi_capable(&info)?;
            if !d.developer_mode_enabled().await? {
                return Err(ictl_device::DeviceError::DeveloperModeOff.into());
            }
            if !d.wifi_connections().await.unwrap_or(false) {
                d.set_wifi_connections(true).await.map_err(|e| ictl_l10n::trf!(
                "打开失败：{e}。请在 Finder 中勾选「在 Wi-Fi 网络中显示此 iPhone」，应用后重试",
                "Could not enable Wi-Fi: {e}. In Finder select “Show this iPhone when on Wi-Fi”, apply and retry"))?;
            }
        }
        next.set_wifi(&udid, on);
        next.try_save_async(self.cfg.state_file()).await?;
        g.persisted = next;
        self.sync_discovery(g);
        if on && let Some(d) = self.discovery() {
            // turned on again over USB, maybe after pairing again: not with the pairing record kept from before
            d.refresh(&udid);
        }
        self.wake.notify_one();
        if !on {
            if g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&udid) && d.link() == Link::Wifi)
                || g.conn.missing.as_ref().is_some_and(|m| m.link != Link::Remote && m.udid.eq_ignore_ascii_case(&udid))
            {
                self.offline(g).await;
                g.conn.missing = None;
                g.conn.offline_wifi = false;
            }
            Self::hide_link(g, &udid, Link::Wifi);
            self.publish(g);
            let result = match ictl_device::list_devices().await {
                Ok(devices) => match devices.iter().find(|d| d.udid.eq_ignore_ascii_case(&udid)) {
                    Some(d) => Device::from_usb(d).set_wifi_connections(false).await,
                    None => Ok(()),
                },
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                return Ok(ictl_l10n::trf!(
                    "已撤销 {udid} 的 Wi-Fi 控制；手机开关关闭失败：{e}",
                    "Revoked Wi-Fi control for {udid}; disabling the switch on the phone failed: {e}"
                ));
            }
            return Ok(ictl_l10n::trf!("已关闭 {udid} 的 Wi-Fi 控制", "Disabled Wi-Fi control for {udid}"));
        }
        let mut message = ictl_l10n::trf!("已打开 {udid} 的 Wi-Fi 控制", "Enabled Wi-Fi control for {udid}");
        if self.cfg.own_wifi_discovery {
            message.push('\n');
            message.push_str(ictl_l10n::tr!(
                "拔线后守护进程会在局域网里找到它（手机和这台电脑要在同一网段）。",
                "After unplugging, the daemon finds it on the local network (the phone and this computer must be on the same subnet)."
            ));
        } else if cfg!(target_os = "macos") {
            message.push('\n');
            message.push_str(finder_hint());
        } else if cfg!(target_os = "linux") {
            message.push('\n');
            message.push_str(ictl_l10n::tr!(
                "标准 Linux usbmuxd 只发现 USB 设备。拔线使用需要能提供已配对网络设备的 usbmuxd。",
                "Standard Linux usbmuxd discovers USB devices only. Wireless use requires a usbmuxd that lists paired network devices."
            ));
        }
        Ok(message)
    }
}

/// Wi-Fi control needs the CoreDevice tunnel (iOS 17 and later): native control runs in it, and WDA is reached
/// through it, listening on the phone's tunnel address only (docs/dev/wifi.md 5.5)
pub const WIFI_MIN_IOS: u32 = 17;

fn require_wifi_capable(info: &ictl_device::DeviceInfo) -> crate::error::Result<()> {
    match info.major_version() {
        0 => Err(ictl_l10n::tr!(
            "未能读取这台设备的 iOS 版本，请保持 USB 连接后重试",
            "Could not read this device's iOS version. Keep it connected by USB and retry."
        )
        .into()),
        v if v < WIFI_MIN_IOS => Err(ictl_l10n::trf!(
            "iOS {v} 不支持经 Wi-Fi 控制（需要 iOS {WIFI_MIN_IOS} 及以上），请用 USB",
            "iOS {v} can't be controlled over Wi-Fi (iOS {WIFI_MIN_IOS} or later is needed); use USB"
        )
        .into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Persisted;
    use crate::lease::{self, Claim, Holder};
    use ictl_device::{DeviceInfo, Endpoint};

    /// Native (iOS 27+) and WDA (iOS 17–26, or forced) phones alike: what decides is the CoreDevice tunnel
    #[test]
    fn every_phone_with_a_coredevice_tunnel_may_be_enrolled() {
        for (version, allowed) in [("27.1", true), ("26.7.3", true), ("17.0", true), ("16.7", false), ("", false)] {
            let info = DeviceInfo { product_version: version.into(), ..Default::default() };
            let result = require_wifi_capable(&info);
            assert_eq!(result.is_ok(), allowed, "iOS {version}");
            if let Err(e) = result {
                assert!(e.to_string().contains("USB"), "{e}");
            }
        }
    }

    #[tokio::test]
    async fn turning_wifi_on_for_a_phone_not_plugged_in_asks_for_usb() {
        let daemon = crate::core::tests::test_daemon("wifi-on-unplugged");
        let g = daemon.inner.lock().await;
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            let on = daemon.wifi_target(&g, Some("DEVICE-A"), true).unwrap_err().to_string();
            assert!(on.contains("USB") && on.contains("DEVICE-A"), "{on}");
            let off = daemon.wifi_target(&g, Some("DEVICE-A"), false).unwrap_err().to_string();
            assert!(off.contains("not found"), "{off}");
        });
    }

    #[tokio::test]
    async fn explicit_wifi_changes_require_a_udid_even_when_a_cached_name_matches() {
        let daemon = crate::core::tests::test_daemon("wifi-udid");
        let mut g = daemon.inner.lock().await;
        let ep = Endpoint { udid: "DEVICE-A".into(), device_id: 1, link: Link::Usb, network_address: None };
        g.conn.infos.entry(ep.udid.clone()).or_default().value =
            Some(DeviceInfo { udid: ep.udid.clone(), name: "Old phone".into(), ..Default::default() });
        g.persisted.set_wifi(&ep.udid, true);
        g.conn.connected.push(ep);
        for on in [true, false] {
            assert!(daemon.wifi_target(&g, Some("Old phone"), on).is_err());
            assert!(daemon.wifi_target(&g, Some("phone"), on).is_err());
            assert_eq!(daemon.wifi_target(&g, Some("device-a"), on).unwrap(), "DEVICE-A");
        }
    }

    #[tokio::test]
    async fn a_named_instances_sleep_handoff_block_and_revocation_are_device_scoped() {
        let default = crate::core::tests::test_daemon("wifi-instance-isolation");
        let named_dir = default.path().join("instances/tablet");
        std::fs::create_dir_all(&named_dir).unwrap();
        let mut cfg = default.cfg.clone();
        cfg.data_dir = named_dir;
        cfg.instance = Some("tablet".into());
        cfg.instance_id = "test-tablet".into();
        cfg.udid = Some("TABLET".into());
        let named = crate::core::tests::ShutdownGuard::new(Daemon::new(cfg));
        let tablet = Endpoint { udid: "TABLET".into(), device_id: 11, link: Link::Wifi, network_address: None };
        let phone = Endpoint { udid: "PHONE".into(), device_id: 12, link: Link::Wifi, network_address: None };

        let mut dg = default.inner.lock().await;
        let mut ng = named.inner.lock().await;
        // A stale grant in each instance must not expose a phone controlled by the other.
        for g in [&mut *ng, &mut *dg] {
            g.persisted.set_wifi("TABLET", true);
            g.persisted.set_wifi("PHONE", true);
        }
        dg.persisted.try_save(&default.cfg.state_file()).unwrap();
        ng.persisted.try_save(&named.cfg.state_file()).unwrap();
        let Claim::Got(held) =
            lease::try_claim(&default.cfg.devices_dir(), "PHONE", Holder::instance("default")).unwrap()
        else {
            panic!("fresh")
        };
        default.took(&mut dg, held);
        let Claim::Got(held) =
            lease::try_claim(&named.cfg.devices_dir(), "TABLET", Holder::instance("tablet")).unwrap()
        else {
            panic!("fresh")
        };
        named.took(&mut ng, held);
        for (daemon, g, own, other) in [(&*named, &mut *ng, &tablet, &phone), (&*default, &mut *dg, &phone, &tablet)] {
            daemon.note_connected(g, vec![other.clone(), own.clone()]).await;
            assert_eq!(g.conn.connected.as_slice(), std::slice::from_ref(own));
            assert!(daemon.wifi_list(g).contains(&own.udid));
            assert!(!daemon.wifi_list(g).contains(&other.udid));
            assert!(daemon.configure_wifi(g, Some(&other.udid), false).await.is_err());
            assert!(g.persisted.wifi_enabled(&other.udid));
        }
        // one heartbeat per phone and host: an instance finds and keeps alive its own phone only
        assert_eq!(named.discovery_targets(&ng), ["TABLET"]);
        assert_eq!(default.discovery_targets(&dg), ["PHONE"]);

        ng.conn.set_device_for_test(Some(Device::from_endpoint(&tablet)));
        ng.conn.info = Some(DeviceInfo { udid: tablet.udid.clone(), ..Default::default() });
        named.note_connected(&mut ng, vec![phone.clone()]).await;
        let now = std::time::Instant::now();
        assert!(matches!(named.round_target_at(&mut ng, now).await, crate::claim::Round::Waiting));
        assert!(matches!(
            named.round_target_at(&mut ng, now + crate::core::TICK * 4).await,
            crate::claim::Round::Offline
        ));
        named.offline(&mut ng).await;
        named.offline_lease(&mut ng);
        assert!(ng.conn.lease().unwrap().is_for("TABLET"));
        assert!(matches!(
            lease::try_claim(&default.cfg.devices_dir(), "tablet", Holder::probe("test")).unwrap(),
            Claim::Held(_)
        ));

        named.block_wifi(&mut ng, "tablet").await;
        named.note_connected(&mut ng, vec![tablet.clone(), phone.clone()]).await;
        assert!(ng.conn.connected.is_empty());
        // nor is a phone whose identity was refused
        assert!(named.discovery_targets(&ng).is_empty());
        let stored = Persisted::load(&named.cfg.state_file());
        assert!(stored.wifi_is_blocked("TABLET") && stored.wifi_enabled("tablet"));
        let peer = Persisted::load(&default.cfg.state_file());
        assert!(peer.wifi_enabled("TABLET") && !peer.wifi_is_blocked("tablet"));

        named.configure_wifi(&mut ng, Some("tablet"), false).await.unwrap();
        let stored = Persisted::load(&named.cfg.state_file());
        assert!(!stored.wifi_enabled("TABLET") && !stored.wifi_is_blocked("tablet"));
        assert!(Persisted::load(&default.cfg.state_file()).wifi_enabled("TABLET"));
        assert!(dg.conn.lease().unwrap().is_for("PHONE"));
    }

    #[tokio::test]
    async fn stopped_and_pending_registrations_cannot_be_reconfigured_by_default() {
        let initial = crate::core::tests::test_daemon("wifi-registration");
        let mut cfg = initial.cfg.clone();
        cfg.registry = initial.path().join("registry");
        std::fs::create_dir_all(&cfg.registry).unwrap();
        let reserved =
            crate::instance::Pending { name: "tablet".into(), udid: "TABLET".into(), port: 8203, started: 1 };
        std::fs::write(cfg.registry.join("tablet.pending"), serde_json::to_vec(&reserved).unwrap()).unwrap();
        let daemon = crate::core::tests::ShutdownGuard::new(Daemon::new(cfg));
        let mut g = daemon.inner.lock().await;
        g.persisted.set_wifi("TABLET", true);
        g.persisted.try_save(&daemon.cfg.state_file()).unwrap();
        assert!(daemon.wifi_lease(&g, "tablet").await.is_err());
        assert!(daemon.configure_wifi(&mut g, Some("tablet"), false).await.is_err());
        assert!(Persisted::load(&daemon.cfg.state_file()).wifi_enabled("tablet"));
        assert!(!daemon.wifi_list(&g).contains("TABLET"));
    }
}
