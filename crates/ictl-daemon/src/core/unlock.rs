//! Auto-unlock as the daemon keeps it: each device's passcode and its record of being disabled after a failure
//! (`ictl_unlock::DisableStore`), the passcode an older version saved for no device, and `unlock-reset`

use super::*;

/// Stands for the UDID while no device is controlled: it has no passcode, and only an older version's flag disables it
pub(super) const NO_DEVICE: &str = "_none";

/// At start-up, before any device is unlocked: brings an older version's single flag, or a change a crash cut short,
/// into line with the per-device records ([`ictl_unlock::DisableStore::migrate`])
pub(super) fn migrate_unlock_disabled(cfg: &Config, log: &EventLog) {
    match cfg.unlock_disabled().migrate() {
        Ok(ictl_unlock::Migration::None) => {}
        Ok(ictl_unlock::Migration::Legacy) => log.log(ictl_l10n::log_tr!(
            "旧版本停用了自动解锁（不知道是哪台设备），现在每台设备都停用，用 unlock-reset 逐台恢复",
            "An older version disabled auto-unlock without saying for which device: it is now disabled for every device; re-enable each with unlock-reset"
        )),
        Ok(ictl_unlock::Migration::Orphan(udid)) => log.log(&ictl_l10n::log_trf!(
            "上次改停用标记时中断了，保守起见 {} 的自动解锁保持停用",
            "Changing the disabled record was cut short last time: auto-unlock stays disabled for {} to be safe",
            udid.as_deref().unwrap_or(ictl_l10n::tr!("所有设备", "every device"))
        )),
        Ok(ictl_unlock::Migration::Shadow) => {
            tracing::info!("auto-unlock disabled records had no shadow flag; written again")
        }
        // nothing is trusted until it works: every device counts as disabled (`DisableStore::settled`), no record is
        // changed, and the next change (or start) tries again
        Err(e) => log.log(&ictl_l10n::log_trf!(
            "整理自动解锁停用记录失败，所有设备暂时停用自动解锁（修好后重启守护进程或运行 unlock-reset）：{e}",
            "Tidying the auto-unlock disabled records failed, so auto-unlock is off for every device for now (restart the daemon or run unlock-reset once fixed): {e}"
        )),
    }
}

impl Daemon {
    /// 自动解锁配置：用设备 `udid` 自己的密码。没接设备时密码文件不存在（自动解锁不可用）
    pub(crate) fn unlock_cfg(&self, udid: Option<&str>) -> UnlockConfig {
        let udid = udid.unwrap_or(NO_DEVICE);
        UnlockConfig {
            passcode_file: self.cfg.passcode_file_for(udid),
            disabled: self.cfg.unlock_disabled().device(udid),
            timing: Default::default(),
        }
    }

    /// `unlock-reset`: re-enables auto-unlock for `udid`, or for the device being controlled. Runs under the device
    /// lock, so this daemon isn't entering a passcode meanwhile; only that device's record goes
    /// `unlock-reset` as a request: a path of its own, not the device lane's. Not queued behind what holds the device,
    /// which may be entering a passcode (a reset waiting for it would clear the record a wrong entry just wrote), and
    /// nothing of the device lane is done on the way (no WDA restart, no cache cleared): it only changes files
    /// `expect`: the caller's [`crate::core::CallCtx::expect_udid`], checked against the device actually re-enabled
    /// (this path skips the device lane, where it is checked otherwise)
    pub(super) async fn unlock_reset_now(&self, req: &Request, expect: Option<&str>) -> Response {
        let udid = match req {
            Request::UnlockResetDevice { udid } => udid.as_deref(),
            _ => None,
        };
        let Ok(g) = self.inner.try_lock() else {
            return Response::error(ictl_l10n::tr!(
                "守护进程正在操作这台设备（可能正在输入锁屏密码），没有恢复自动解锁；稍后再运行 unlock-reset",
                "The daemon is busy with the device (it may be entering the passcode), so auto-unlock wasn't re-enabled; run unlock-reset again in a moment"
            ))
            .with_failure(Delivery::NotSent, FailureStage::Preflight);
        };
        let (udid, label, owns_lease) = match self.resolve_unlock_reset_target(&g, udid, expect) {
            Ok(v) => v,
            Err(e) => return Response::error(e.to_string()),
        };
        // Keep holding `g` across the blocking fs/flock/fsync work so this daemon cannot start entering a passcode
        // simultaneously, while offloading the blocking syscalls off the LocalSet thread.
        let cfg = self.cfg.clone();
        let log = self.log.clone();
        let lang = ictl_l10n::lang();
        let result = tokio::task::spawn_blocking(move || {
            ictl_l10n::with_lang(lang, || perform_unlock_reset(&cfg, &log, &udid, &label, owns_lease))
        })
        .await;
        drop(g);
        match result {
            Ok(Ok(text)) => Response::text_with(text, crate::protocol::Outcome::default()),
            Ok(Err(e)) => Response::error(e.to_string()),
            Err(e) => Response::error(e.to_string()),
        }
    }

    #[cfg(test)]
    pub(crate) fn unlock_reset(
        &self,
        g: &Inner,
        udid: Option<&str>,
        expect: Option<&str>,
    ) -> crate::error::Result<String> {
        let (udid, label, owns_lease) = self.resolve_unlock_reset_target(g, udid, expect)?;
        perform_unlock_reset(&self.cfg, &self.log, &udid, &label, owns_lease)
    }

    fn resolve_unlock_reset_target(
        &self,
        g: &Inner,
        udid: Option<&str>,
        expect: Option<&str>,
    ) -> crate::error::Result<(String, String, bool)> {
        let named = match udid {
            // a UDID of a device connected now; not a name (a name no longer the one in the daemon's list would pick
            // another device), and not a device that isn't there (its UDID mistyped, or the wrong one)
            Some(q) => match g.conn.connected.iter().find(|d| d.udid.eq_ignore_ascii_case(q.trim())) {
                Some(d) => Some(d.udid.clone()),
                None => {
                    return Err(ictl_l10n::trf!(
                        "没有接着 UDID 是 {q} 的设备（--device 只收 UDID，用 iphone-control devices 查看）",
                        "No device with the UDID {q} is connected (--device takes a UDID only; see iphone-control devices)"
                    )
                    .into());
                }
            },
            None => None,
        };
        let target = named.or_else(|| g.conn.device().map(|d| d.udid.clone()));
        if let (Some(want), Some(t)) = (expect, target.as_deref())
            && !want.eq_ignore_ascii_case(t)
        {
            return Err(ictl_l10n::trf!(
                "要恢复的是 {t}，和请求要求的设备 {want} 不一致，没有恢复",
                "The device to re-enable is {t}, not {want} as the request expected; nothing was re-enabled"
            )
            .into());
        }
        let udid = match target {
            Some(u) => u,
            None => {
                return Err(ictl_l10n::tr!(
                    "没在控制哪台设备，不知道要恢复哪台的自动解锁：用 --device 指定",
                    "No device is being controlled, so it isn't clear which one to re-enable auto-unlock for: pass --device"
                )
                .into());
            }
        };
        let label = self
            .connected_infos(g)
            .iter()
            .find(|i| i.udid.eq_ignore_ascii_case(&udid))
            .map(device_label)
            .unwrap_or_else(|| udid.clone());
        let owns_lease = g.conn.lease().is_some_and(|l| l.is_for(&udid));
        Ok((udid, label, owns_lease))
    }
}

fn perform_unlock_reset(
    cfg: &Config,
    log: &EventLog,
    udid: &str,
    label: &str,
    owns_lease: bool,
) -> crate::error::Result<String> {
    // a device this instance doesn't control: only while no other instance does (that one knows whether it is
    // entering the passcode now, this one can't), under a short lease of its own meanwhile
    // (docs/dev/multi-instance-plan.md 4.3)
    let _probe = if owns_lease {
        None
    } else {
        use crate::lease::{Claim, Holder};
        match crate::lease::try_claim(&cfg.devices_dir(), udid, Holder::probe(cfg.instance_name())) {
            Ok(Claim::Got(l)) => Some(l),
            Ok(Claim::Held(h)) => {
                return Err(match h.as_ref().and_then(|h| h.instance_name()) {
                    Some(n) => ictl_l10n::trf!(
                        "{label} 由实例 {n} 控制：在那个实例上恢复（iphone-control --instance {n} unlock-reset --device {udid}）",
                        "{label} is controlled by the instance {n}: re-enable it there (iphone-control --instance {n} unlock-reset --device {udid})"
                    ),
                    None => ictl_l10n::trf!(
                        "{label} 正被另一个进程使用，稍后再试",
                        "{label} is in use by another process; try again shortly"
                    ),
                }
                .into());
            }
            Err(e) => {
                return Err(ictl_l10n::trf!("拿不到 {label} 的租约：{e}", "Can't take {label}'s lease: {e}").into());
            }
        }
    };
    let store = cfg.unlock_disabled();
    let r = store
        .reset(udid)
        .map_err(|e| ictl_l10n::trf!("恢复自动解锁失败：{e}", "Re-enabling auto-unlock failed: {e}"))?;
    let mut text = match r {
        ictl_unlock::Reset::Cleared => {
            log.log(&ictl_l10n::log_trf!("已恢复 {udid} 的自动解锁", "Auto-unlock re-enabled for {udid}"));
            ictl_l10n::trf!("已恢复 {label} 的自动解锁", "Auto-unlock re-enabled for {label}")
        }
        ictl_unlock::Reset::WasEnabled => {
            ictl_l10n::trf!("{label} 的自动解锁没有停用", "Auto-unlock wasn't disabled for {label}")
        }
    };
    let retired = cfg.retire_legacy_unlock_disabled().unwrap_or_else(|e| {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "撤掉旧版本的停用标记时出错（可能没撤掉，也可能撤了一部分；没撤掉的照旧生效）：{e}",
                "Removing the older version's flag failed (it may not be removed, or only in part; what is left still applies): {e}"
            )
        );
        false
    });
    if retired {
        log.log(ictl_l10n::log_tr!(
            "存了锁屏密码的设备都已解除旧版本的停用，撤掉了旧版本留下的全局停用标记；各设备自己的停用记录仍保留",
            "Every device with a saved passcode is released from the older version's flag, so that global flag is removed; each device's own disabled record stays"
        ));
        text += ictl_l10n::tr!(
            "；已撤掉旧版本留下的全局停用标记（各设备自己的停用记录仍保留）",
            "; the global flag an older version left is removed (each device's own disabled record stays)"
        );
    } else if store.legacy() {
        text += ictl_l10n::tr!(
            "；旧版本留下的停用标记还在，其他设备在各自运行 unlock-reset 之前仍是停用的",
            "; the flag an older version left is still there: other devices stay disabled until unlock-reset is run for each"
        );
    }
    Ok(text)
}

impl Daemon {
    /// Only a single-instance host with a single known phone on USB can claim an unbound
    /// passcode. A migration already staged for this UDID resumes even on a shared host.
    pub(crate) fn adopt_legacy_passcode(&self, g: &Inner) {
        let Some(d) = g.conn.device() else { return };
        let staged = self.cfg.legacy_passcode_staged_for(&d.udid);
        if !staged {
            if !self.cfg.legacy_passcode_file().is_file() {
                return;
            }
            let only_phone =
                g.conn.connected.len() == 1 && d.is_endpoint(&g.conn.connected[0]) && d.link() == Link::Usb;
            // A grant can belong to a sleeping phone that is absent from today's endpoint list.
            if !only_phone
                || g.persisted.wifi_udids.iter().any(|u| !d.udid.eq_ignore_ascii_case(u))
                || self.cfg.shared_with_others()
            {
                return;
            }
        }
        match self.cfg.migrate_legacy_passcode(&d.udid, !staged) {
            Ok(false) => {}
            Ok(true) => self.log.log(&ictl_l10n::log_trf!(
                "已将旧版锁屏密码迁移到设备 {}",
                "Migrated the legacy passcode to device {}",
                d.udid
            )),
            Err(e) => tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "把旧的锁屏密码归到 {} 名下失败：{e}",
                    "Assigning the old passcode to {} failed: {e}",
                    d.udid
                )
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unbound_passcode_waits_on_a_shared_host_but_staged_adoption_finishes() {
        let (initial, dir) = super::super::tests::test_daemon("unbound-passcode");
        let mut cfg = initial.cfg.clone();
        cfg.registry = dir.join("registry");
        let daemon = Daemon::new(cfg);
        let mut g = daemon.inner.lock().await;
        let usb = Endpoint { udid: "USB-PHONE".into(), device_id: 1, link: Link::Usb, network_address: None };
        let wifi = Endpoint { udid: "WIFI-PHONE".into(), device_id: 2, link: Link::Wifi, network_address: None };
        let staged_dir = daemon.cfg.ensure_passcodes_dir().unwrap();
        let legacy = daemon.cfg.legacy_passcode_file();
        std::fs::write(&legacy, "test-only").unwrap();
        assert!(
            !daemon.cfg.migrate_legacy_passcode(&usb.udid, false).unwrap(),
            "a vanished staging file cannot claim the unbound file"
        );
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected = vec![usb.clone(), wifi.clone()];
        g.persisted.set_wifi(&wifi.udid, true);
        daemon.adopt_legacy_passcode(&g);
        assert!(legacy.exists() && !daemon.cfg.passcode_file_for(&usb.udid).exists());
        g.conn.connected.pop(); // The other phone sleeps and disappears from usbmuxd.
        daemon.adopt_legacy_passcode(&g);
        assert!(legacy.exists());

        g.persisted.set_wifi(&wifi.udid, false);
        let pending =
            crate::instance::Pending { name: "other".into(), udid: wifi.udid.clone(), port: 8203, started: 1 };
        std::fs::create_dir_all(&daemon.cfg.registry).unwrap();
        std::fs::write(daemon.cfg.registry.join("other.pending"), serde_json::to_vec(&pending).unwrap()).unwrap();
        daemon.adopt_legacy_passcode(&g);
        assert!(legacy.exists());
        std::fs::rename(&legacy, staged_dir.join(".legacy-for-WIFI-PHONE")).unwrap();
        daemon.adopt_legacy_passcode(&g);
        assert!(!daemon.cfg.passcode_file_for(&usb.udid).exists());

        g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
        g.conn.connected.push(wifi.clone());
        daemon.adopt_legacy_passcode(&g);
        assert_eq!(std::fs::read(daemon.cfg.passcode_file_for(&wifi.udid)).unwrap(), b"test-only");
        // On a single-instance host the original USB-only upgrade still succeeds.
        std::fs::remove_file(daemon.cfg.registry.join("other.pending")).unwrap();
        std::fs::write(&legacy, "single-device-test").unwrap();
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected = vec![usb.clone()];
        daemon.adopt_legacy_passcode(&g);
        assert_eq!(std::fs::read(daemon.cfg.passcode_file_for(&usb.udid)).unwrap(), b"single-device-test");
        drop(g);
        initial.tasks.shutdown();
        initial.log.shutdown();
        crate::core::tests::cleanup_test_daemon(&daemon, dir);
    }
}
