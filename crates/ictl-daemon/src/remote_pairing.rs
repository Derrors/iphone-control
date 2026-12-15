//! RemotePairing credentials belong to the host. Each instance opts in independently.
use crate::{
    config::IosBackend,
    core::{Daemon, Inner},
    error::Result,
    protocol::RemoteAccess,
};
use ictl_device::{
    Endpoint, Link,
    remote::{Browser, Store},
};

impl Daemon {
    pub(crate) fn remote_store(&self) -> Store {
        Store::new(&self.cfg.root)
    }

    pub(crate) fn sync_remote(&self, g: &Inner) {
        let targets: Vec<_> = g
            .persisted
            .remote_udids
            .iter()
            .filter(|u| {
                self.cfg.ios_backend != IosBackend::Wda
                    && g.persisted.remote_enabled(u)
                    && self.wifi_scope(u).is_ok()
                    && self.controlled_elsewhere(g, u).is_none()
            })
            .map(String::as_str)
            .collect();
        let mut slot = self.remote_browser.lock().unwrap_or_else(|p| p.into_inner());
        if targets.is_empty() {
            *slot = None;
            return;
        }
        if slot.is_none() {
            let wake = self.wake.clone();
            match Browser::start(move || wake.notify_one()) {
                Ok(b) => *slot = Some(b),
                Err(e) => return tracing::warn!("RemotePairing mDNS: {e}"),
            }
        }
        if let Some(b) = slot.as_mut() {
            b.set_targets(&self.remote_store(), &targets);
        }
    }

    pub(crate) fn remote_endpoints(&self) -> Vec<Endpoint> {
        self.remote_browser
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(Browser::endpoints)
            .unwrap_or_default()
    }

    pub(crate) fn remote_list(&self, g: &Inner) -> Result<String> {
        let store = self.remote_store();
        let mut ids = g.persisted.remote_udids.clone();
        ids.extend(g.persisted.remote_blocked.iter().cloned());
        ids.extend(store.list()?);
        let endpoints = self.remote_endpoints();
        let mut lines = vec![];
        for id in ids.iter().filter(|u| self.wifi_scope(u).is_ok()) {
            let state = if g.persisted.remote_blocked.contains(id) {
                ictl_l10n::tr!("身份校验失败，请先 unpair 再重新配对", "identity mismatch, unpair and pair again")
            } else if store.verify_record(id).is_err() {
                ictl_l10n::tr!("配对记录缺失或无效", "missing or invalid record")
            } else if !g.persisted.remote_enabled(id) {
                ictl_l10n::tr!("已关闭", "off")
            } else if self.cfg.ios_backend == IosBackend::Wda {
                ictl_l10n::tr!("仅支持 iOS 27+ 原生后端", "requires iOS 27+ native backend")
            } else if let Some(diagnostic) =
                g.conn.device().filter(|d| d.udid.eq_ignore_ascii_case(id)).and_then(|d| d.remote_diagnostic())
            {
                diagnostic
            } else if endpoints.iter().any(|ep| ep.udid == *id) {
                ictl_l10n::tr!("已发现", "discovered")
            } else {
                ictl_l10n::tr!(
                    "已开启，未收到 mDNS 广播，请唤醒手机并确认同一局域网允许互访",
                    "on, no mDNS advertisement. Wake the phone and check LAN isolation"
                )
            };
            let pref = if g.persisted.remote_preferred.contains(id) {
                ictl_l10n::tr!("（无线首选）", " (preferred wireless link)")
            } else {
                ""
            };
            lines.push(format!("{id}  {state}{pref}"));
        }
        if lines.is_empty() {
            return Ok(ictl_l10n::tr!(
                "尚未配对，请运行 iphone-control remote pair",
                "No RemotePairing records. Run iphone-control remote pair"
            )
            .into());
        }
        Ok(lines.join("\n"))
    }

    async fn detach_remote(&self, g: &mut Inner, id: &str) {
        if g.conn.device().is_some_and(|d| d.link() == Link::Remote && d.udid.eq_ignore_ascii_case(id))
            || g.conn.missing.as_ref().is_some_and(|m| m.link == Link::Remote && m.udid.eq_ignore_ascii_case(id))
        {
            self.offline(g).await;
            g.conn.missing = None;
            g.conn.offline_wifi = false;
        }
        Self::hide_link(g, id, Link::Remote);
    }

    pub(crate) async fn block_remote(&self, g: &mut Inner, id: &str) {
        if g.persisted.remote_blocked.insert(id.to_ascii_uppercase()) {
            self.detach_remote(g, id).await;
            g.persisted.save_async(self.cfg.state_file()).await;
            self.sync_remote(g);
            self.publish(g);
            self.wake.notify_one();
        }
    }

    pub(crate) async fn configure_remote(&self, g: &mut Inner, udid: &str, access: RemoteAccess) -> Result<String> {
        if !ictl_device::discovery::valid_udid(udid) {
            return Err(ictl_l10n::tr!("UDID 无效", "Invalid UDID").into());
        }
        let id = udid.to_ascii_uppercase();
        let _lease = self.wifi_lease(g, &id).await?;
        let store = self.remote_store();
        let mut next = g.persisted.clone();
        next.remote_preferred.remove(&id);
        let message = match access {
            RemoteAccess::Enable | RemoteAccess::Prefer => {
                if self.cfg.ios_backend == IosBackend::Wda {
                    return Err(ictl_l10n::tr!(
                        "RemotePairing 需要 iOS 27+ 原生后端",
                        "RemotePairing requires the iOS 27+ native backend"
                    )
                    .into());
                }
                if next.remote_blocked.contains(&id) {
                    return Err(ictl_l10n::tr!(
                        "身份校验失败，请先 unpair 再重新配对",
                        "Identity mismatch, unpair and pair again"
                    )
                    .into());
                }
                store.verify_record(&id)?;
                next.remote_udids.insert(id.clone());
                if access == RemoteAccess::Prefer {
                    next.remote_preferred.insert(id.clone());
                }
                ictl_l10n::tr!("已开启，等待发现设备", "enabled, waiting for discovery")
            }
            RemoteAccess::Disable => {
                next.remote_udids.remove(&id);
                ictl_l10n::tr!("已关闭，保留配对记录", "off, record retained")
            }
            RemoteAccess::Forget => {
                next.remote_udids.remove(&id);
                next.remote_blocked.remove(&id);
                ictl_l10n::tr!(
                    "已删除本机配对记录，请在手机上移除此电脑",
                    "local record deleted. Remove this computer on the phone too"
                )
            }
        };
        next.try_save_async(self.cfg.state_file()).await?;
        g.persisted = next;
        if matches!(access, RemoteAccess::Disable | RemoteAccess::Forget) {
            self.detach_remote(g, &id).await;
        }
        self.sync_remote(g);
        self.publish(g);
        self.wake.notify_one();
        if access == RemoteAccess::Forget {
            store.forget(&id)?;
        }
        Ok(format!("RemotePairing {id}  {message}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Persisted, tests::test_daemon};
    use ictl_device::Device;

    #[tokio::test]
    async fn remote_disable_does_not_revoke_other_transports_or_other_phones() {
        let d = test_daemon("remote-disable");
        let mut g = d.inner.lock().await;
        g.persisted.set_wifi("A", true);
        g.persisted.remote_udids.insert("A".into());
        let usb = Endpoint { udid: "A".into(), link: Link::Usb, device_id: 1, network_address: None };
        g.conn.connected.push(usb.clone());
        g.conn.links.insert("A".into(), vec![Link::Usb, Link::Wifi, Link::Remote]);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        d.configure_remote(&mut g, "a", RemoteAccess::Disable).await.unwrap();
        let stored = Persisted::load(&d.cfg.state_file());
        assert!(!stored.remote_enabled("A"));
        assert!(stored.wifi_enabled("A"));
        assert_eq!(g.conn.links["A"], [Link::Usb, Link::Wifi]);
        assert!(g.conn.device().unwrap().is_endpoint(&usb));
        assert!(d.remote_endpoints().is_empty());
        assert!(d.configure_remote(&mut g, "A", RemoteAccess::Enable).await.is_err());
        assert!(d.configure_remote(&mut g, "../A", RemoteAccess::Forget).await.is_err());
    }

    #[tokio::test]
    async fn remote_identity_failure_survives_restart_and_off_until_forgotten() {
        let d = test_daemon("remote-block");
        let mut g = d.inner.lock().await;
        g.persisted.remote_udids.insert("A".into());
        let ep = Endpoint { udid: "A".into(), link: Link::Remote, device_id: 0, network_address: None };
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.conn.connected.push(ep);
        d.block_remote(&mut g, "A").await;
        assert!(g.conn.device().is_none());
        assert!(g.conn.connected.is_empty());
        assert!(!Persisted::load(&d.cfg.state_file()).remote_enabled("A"));
        d.configure_remote(&mut g, "A", RemoteAccess::Disable).await.unwrap();
        assert!(Persisted::load(&d.cfg.state_file()).remote_blocked.contains("A"));
        assert!(d.configure_remote(&mut g, "A", RemoteAccess::Enable).await.is_err());
        d.configure_remote(&mut g, "A", RemoteAccess::Forget).await.unwrap();
        assert!(Persisted::load(&d.cfg.state_file()).remote_blocked.is_empty());
    }

    #[tokio::test]
    async fn remote_revoke_requires_the_lease_and_a_successful_save() {
        let d = test_daemon("remote-lease");
        let mut g = d.inner.lock().await;
        g.persisted.remote_udids.insert("A".into());
        let held = d.wifi_lease(&g, "A").await.unwrap().unwrap();
        assert!(d.configure_remote(&mut g, "a", RemoteAccess::Forget).await.is_err());
        drop(held);
        g.persisted.save_blocked = true;
        assert!(d.configure_remote(&mut g, "A", RemoteAccess::Disable).await.is_err());
        assert!(g.persisted.remote_enabled("a"));
    }
}
