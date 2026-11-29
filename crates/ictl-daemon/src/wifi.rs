//! Per-device wireless enrollment and revocation. Only USB can grant access.
use ictl_device::{Device, Link};

use crate::core::{Daemon, Inner};
use crate::devices::resolve_device;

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
    pub(crate) fn connection_issue(&self, g: &Inner) -> Option<String> {
        if g.device.is_none() && !g.persisted.wifi_blocked.is_empty() {
            return Some(format!(
                "{}: {}",
                g.persisted.wifi_blocked.iter().cloned().collect::<Vec<_>>().join(", "),
                identity_message()
            ));
        }
        g.offline_wifi.then(|| {
            ictl_l10n::tr!("手机经 Wi-Fi 连不上（可能锁屏休眠了）", "Phone unreachable over Wi-Fi (it may be asleep)")
                .to_owned()
        })
    }

    pub(crate) fn wifi_list(&self, g: &Inner) -> String {
        if g.persisted.wifi_udids.is_empty() {
            return ictl_l10n::tr!("尚未为任何设备打开 Wi-Fi 控制", "Wi-Fi control is off for all devices").into();
        }
        g.persisted
            .wifi_udids
            .iter()
            .map(|u| {
                let label =
                    if g.persisted.wifi_is_blocked(u) { identity_message() } else { self.link_description(g, u) };
                format!("{u} · {label}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) async fn block_wifi(&self, g: &mut Inner, udid: &str) {
        if g.device.as_ref().is_some_and(|d| d.udid.eq_ignore_ascii_case(udid) && d.link() == Link::Wifi) {
            self.offline(g).await;
        }
        if g.persisted.block_wifi_udid(udid) {
            g.persisted.save(&self.cfg.state_file());
            self.notify(g, crate::notify::Event::WifiIdentity(udid.to_owned()));
            self.publish(g);
            self.wake.notify_one();
        }
    }

    fn wifi_target(&self, g: &Inner, query: Option<&str>, on: bool) -> crate::error::Result<String> {
        let infos = self.connected_infos(g);
        let enabled = &g.persisted.wifi_udids;
        let current = g.device.as_ref().map(|d| &d.udid).or_else(|| g.missing.as_ref().map(|m| &m.udid));
        let named_grant = query.and_then(|q| enabled.iter().find(|u| u.eq_ignore_ascii_case(q)));
        let udid = match (query, named_grant) {
            (_, Some(u)) if !on => u.clone(),
            (Some(q), _) => infos[resolve_device(&infos, q)?].udid.clone(),
            (None, _) => self
                .pinned(g)
                .or_else(|| current.cloned())
                .or_else(|| {
                    if !on && enabled.len() == 1 {
                        enabled.first().cloned()
                    } else if infos.len() == 1 {
                        Some(infos[0].udid.clone())
                    } else {
                        None
                    }
                })
                .ok_or(ictl_l10n::tr!("请指定设备 UDID", "Specify the device UDID"))?,
        };
        Ok(infos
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
            self.note_connected(g, ictl_device::list_endpoints().await?).await;
        }
        let udid = self.wifi_target(g, query, on)?;
        let usb = g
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
        next.try_save(&self.cfg.state_file())?;
        g.persisted = next;
        self.wake.notify_one();
        if !on {
            if g.device.as_ref().is_some_and(|d| d.udid.eq_ignore_ascii_case(&udid) && d.link() == Link::Wifi)
                || g.missing.as_ref().is_some_and(|m| m.udid.eq_ignore_ascii_case(&udid))
            {
                self.offline(g).await;
                g.missing = None;
                g.offline_wifi = false;
            }
            g.connected.retain(|ep| !ep.udid.eq_ignore_ascii_case(&udid) || ep.link == Link::Usb);
            for (k, links) in &mut g.links {
                if k.eq_ignore_ascii_case(&udid) {
                    links.retain(|l| *l == Link::Usb);
                }
            }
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
        if cfg!(target_os = "macos") {
            message.push('\n');
            message.push_str(finder_hint());
        }
        Ok(message)
    }
}
