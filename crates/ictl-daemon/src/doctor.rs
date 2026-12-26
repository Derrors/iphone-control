//! `iphone-control doctor`：逐层诊断，每项失败都给出修复办法。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::core::{Daemon, DeviceProfile, Inner, Route};
use crate::machine::DeviceState;

/// One non-controlled Wi-Fi-enabled device scheduled for off-lock probing during `Request::Doctor` (S1).
pub(crate) struct DoctorWifiTarget {
    key: String,
    udid: String,
    device: ictl_device::Device,
}

/// Outcome of one off-lock `Device::wifi_connections()` probe during `Request::Doctor` (S1).
pub(crate) enum OffLockWifiProbe {
    /// Temporary lease could not be acquired (held by another instance/probe or lease error); skipped like `wifi_lease`.
    Skipped,
    /// Completed `Device::wifi_connections()` while `self.inner` was unlocked.
    Probed { link: ictl_device::Link, result: Result<bool, String> },
}

/// Pre-computed off-lock Wi-Fi probe results for non-controlled devices, bound to the attachment generation observed
/// right before dropping `self.inner`.
pub(crate) struct DoctorWifiProbes {
    generation: u64,
    results: HashMap<String, OffLockWifiProbe>,
}

/// Whether `udid` is controlled by this daemon instance (via its active connection lease or active `Device` handle,
/// regardless of whether the controlled link is USB or Wi-Fi).
///
/// Own-controlled devices remain on the in-lock `doctor` path so a USB-controlled device with a Wi-Fi endpoint keeps
/// its `wifi_lease` exemption (avoiding self-collision with `g.conn.lease()`) and an active Wi-Fi device keeps
/// `maybe_block_identity` atomicity.
fn is_own_controlled(g: &Inner, udid: &str) -> bool {
    g.conn.lease().is_some_and(|l| l.is_for(udid)) || g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(udid))
}

impl Daemon {
    /// What [`Self::doctor`] checks without the phone, done before it takes the device lock (`ffmpeg -version` alone
    /// can take 5 s for each ffmpeg found, and the phone was held meanwhile)
    pub(crate) async fn doctor_host(&self) -> DoctorHost {
        let listed_gen = self.gate.generation();
        #[cfg(test)]
        if let Some(backend) = self.test_doctor.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return DoctorHost {
                listed_gen,
                usbmuxd: (backend.endpoints)(),
                usbmuxd_up: true,
                usb: None,
                signed_in: false,
                anisette: Ok(ictl_sign::account::OriginCheck::Known),
                picture: String::new(),
                removed_env: Vec::new(),
            };
        }
        DoctorHost {
            listed_gen,
            usbmuxd: self.list_endpoints().await.map_err(|e| e.to_string()),
            usbmuxd_up: ictl_device::usbmuxd_running().await,
            usb: ictl_device::host_ios_usb_present().await,
            signed_in: self.account().selected_email().await.is_ok(),
            anisette: self.account().anisette_origin().map_err(|e| e.to_string()),
            picture: viewer_picture().await,
            removed_env: crate::protocol::env::active_removed(),
        }
    }

    async fn doctor_wifi_connections(&self, device: &ictl_device::Device) -> ictl_device::Result<bool> {
        #[cfg(test)]
        {
            let backend = self.test_doctor.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(backend) = backend {
                return (backend.wifi_connections)(device.clone()).await;
            }
        }
        device.wifi_connections().await
    }

    /// Collects eligible non-controlled `wifi_udids` endpoints to probe off-lock (S1).
    ///
    /// Returns an empty list if attachment generation has already advanced since `host.listed_gen` (so stale
    /// `host.usbmuxd` snapshots are not probed off-lock). Own-controlled devices (matched by UDID across both USB and
    /// Wi-Fi via [`is_own_controlled`]) stay on the in-lock path; out-of-scope, elsewhere-controlled, blocked, and
    /// endpoint-less devices are skipped here and handled directly in [`Self::doctor`].
    pub(crate) fn doctor_off_lock_wifi_targets(&self, g: &Inner, host: &DoctorHost) -> Vec<DoctorWifiTarget> {
        if self.gate.generation() != host.listed_gen {
            return Vec::new();
        }
        let Ok(eps) = &host.usbmuxd else { return Vec::new() };
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        for udid in &g.persisted.wifi_udids {
            if self.wifi_scope(udid).is_err()
                || self.controlled_elsewhere(g, udid).is_some()
                || g.persisted.wifi_is_blocked(udid)
                || is_own_controlled(g, udid)
            {
                continue;
            }
            let network = eps.iter().find(|e| e.udid.eq_ignore_ascii_case(udid) && e.link == ictl_device::Link::Wifi);
            let Some(ep) = network.or_else(|| eps.iter().find(|e| e.udid.eq_ignore_ascii_case(udid))) else {
                continue;
            };
            let key = udid.to_ascii_uppercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            targets.push(DoctorWifiTarget { key, udid: udid.clone(), device: self.device_from_endpoint(ep) });
        }
        targets
    }

    /// Probes non-controlled Wi-Fi endpoints while `self.inner` is unlocked (S1), bounded by `self.probes`, holding a
    /// temporary `Holder::probe` file lease only for the duration of each probe, and aborting/draining all tasks
    /// promptly if `gone` fires.
    ///
    /// Returns `None` if the caller disconnected (`gone` resolved to `Ok(())`).
    pub(crate) async fn doctor_probe_off_lock_wifi(
        &self,
        generation: u64,
        targets: Vec<DoctorWifiTarget>,
        gone: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Option<DoctorWifiProbes> {
        if let Some(rx) = gone.as_mut() {
            match rx.try_recv() {
                Ok(()) => {
                    *gone = None;
                    return None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    *gone = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        let mut set: tokio::task::JoinSet<(String, OffLockWifiProbe)> = tokio::task::JoinSet::new();
        for target in targets {
            let probes = self.probes.clone();
            let devices_dir = self.cfg.devices_dir();
            let instance = self.cfg.instance_name().to_owned();
            #[cfg(test)]
            let test_probe =
                self.test_doctor.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|b| b.wifi_connections.clone());
            set.spawn(async move {
                let Ok(_permit) = probes.acquire_owned().await else {
                    return (target.key, OffLockWifiProbe::Skipped);
                };
                let lease = match crate::lease::try_claim_async(
                    &devices_dir,
                    &target.udid,
                    crate::lease::Holder::probe(&instance),
                )
                .await
                {
                    Ok(crate::lease::Claim::Got(lease)) => lease,
                    Ok(crate::lease::Claim::Held(_)) | Err(_) => {
                        return (target.key, OffLockWifiProbe::Skipped);
                    }
                };
                let link = target.device.link();
                #[cfg(test)]
                let res = match test_probe {
                    Some(f) => f(target.device).await,
                    None => target.device.wifi_connections().await,
                };
                #[cfg(not(test))]
                let res = target.device.wifi_connections().await;
                drop(lease);
                (target.key, OffLockWifiProbe::Probed { link, result: res.map_err(|e| e.to_string()) })
            });
        }

        let mut results = HashMap::new();
        while !set.is_empty() {
            if let Some(rx) = gone.as_mut() {
                tokio::select! {
                    biased;
                    res = rx => {
                        *gone = None;
                        if res.is_ok() {
                            set.abort_all();
                            while set.join_next().await.is_some() {}
                            return None;
                        }
                        continue;
                    }
                    joined = set.join_next() => {
                        if let Some(Ok((key, probe))) = joined {
                            results.insert(key, probe);
                        }
                    }
                }
            } else if let Some(joined) = set.join_next().await {
                if let Ok((key, probe)) = joined {
                    results.insert(key, probe);
                }
            } else {
                break;
            }
        }
        Some(DoctorWifiProbes { generation, results })
    }

    pub(crate) async fn doctor(
        &self,
        g: &mut Inner,
        host: DoctorHost,
        off_lock_probes: Option<&DoctorWifiProbes>,
    ) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut fails = 0;

        out.push(ictl_l10n::tr!("== 设备连接", "== Device connection").into());
        match &host.usbmuxd {
            // nothing on USB: Linux's usbmuxd has exited after the last phone. A phone on USB without it is the error below
            Ok(_) if !host.usbmuxd_up && host.usb != Some(true) => out.push(
                ictl_l10n::tr!(
                    "ℹ️ usbmuxd 没在运行（Linux 上拔掉最后一台手机后它会退出），不影响经 Wi-Fi 控制",
                    "ℹ️ usbmuxd isn't running (on Linux it exits once the last phone is unplugged); control over Wi-Fi is unaffected"
                )
                .into(),
            ),
            Ok(_) if host.usbmuxd_up => out.push(ictl_l10n::tr!("✅ usbmuxd 在运行", "✅ usbmuxd is running").into()),
            Ok(_) => {
                out.push(ictl_l10n::tr!(
                    "❌ USB 上接着手机，但 usbmuxd 没在运行\n     → 用的是系统的 usbmuxd 服务（插上手机时由 udev 拉起）：确认已安装 usbmuxd，重新插一次手机",
                    "❌ A phone is on USB but usbmuxd isn't running\n     → using the system usbmuxd service (udev starts it when the phone is plugged in): make sure usbmuxd is installed and plug the phone in again"
                ).into());
                fails += 1;
            }
            Err(e) => {
                out.push(ictl_l10n::trf!("❌ 连不上 usbmuxd：{e}\n     → {}", "❌ Can't reach usbmuxd: {e}\n     → {}",
                    if cfg!(target_os = "macos") {
                        ictl_l10n::tr!("macOS 自带 usbmuxd，应一直在运行：sudo launchctl kickstart -k system/com.apple.usbmuxd", "macOS ships usbmuxd and it should always be running: sudo launchctl kickstart -k system/com.apple.usbmuxd")
                    } else if cfg!(windows) {
                        ictl_l10n::tr!("Windows 上由「Apple 设备」应用（Microsoft Store）或 iTunes 提供：打开它并插好手机", "on Windows the Apple Devices app (Microsoft Store) or iTunes provides it: open it and plug the phone in")
                    } else {
                        ictl_l10n::tr!("用的是系统的 usbmuxd 服务（插上手机时由 udev 拉起）：确认已安装 usbmuxd、手机已插好", "using the system usbmuxd service (udev starts it when the phone is plugged in): make sure usbmuxd is installed and the phone is plugged in")
                    }
                ));
                fails += 1;
            }
        }
        // 判断不了（不是 Linux/macOS）就不报，免得误报「没有设备」
        match host.usb {
            Some(true) => out.push(ictl_l10n::tr!("✅ USB 上有 iPhone/iPad", "✅ An iPhone/iPad is on USB").into()),
            Some(false) if g.conn.device().is_some_and(|d| d.link() == ictl_device::Link::Wifi) => {
                out.push(ictl_l10n::tr!("当前通过 Wi-Fi 连接", "Connected over Wi-Fi").into());
            }
            Some(false) => {
                out.push(ictl_l10n::tr!("❌ USB 上没有 iPhone/iPad\n     → 插好数据线;用 USB-C 转接头的话换一根试试", "❌ No iPhone/iPad on USB\n     → check the data cable; if you use a USB-C adapter, try another cable").into());
                fails += 1;
            }
            None => {}
        }
        if let Ok(eps) = &host.usbmuxd {
            for udid in g.persisted.wifi_udids.clone() {
                if self.wifi_scope(&udid).is_err() || self.controlled_elsewhere(g, &udid).is_some() {
                    continue;
                }
                if g.persisted.wifi_is_blocked(&udid) {
                    out.push(format!("❌ {udid}: {}", crate::wifi::identity_message()));
                    fails += 1;
                    continue;
                }
                let network =
                    eps.iter().find(|e| e.udid.eq_ignore_ascii_case(&udid) && e.link == ictl_device::Link::Wifi);
                let discovery = self.discovery();
                let found = discovery.as_ref().and_then(|d| d.report(&udid));
                if network.is_none() && self.cfg.own_wifi_discovery {
                    out.push(discovery_line(&udid, found.as_ref()));
                } else if network.is_none() {
                    out.push(ictl_l10n::trf!("⚠️ {udid}：usbmuxd 没列出 Wi-Fi 端点。唤醒手机，确认手机和主机在同一子网且允许互访。企业或访客 Wi-Fi 可能隔离设备。",
                        "⚠️ {udid}: no Wi-Fi endpoint in usbmuxd. Wake the phone and check that it shares a subnet with the host and that devices can reach each other. Corporate or guest Wi-Fi may isolate devices."));
                    if cfg!(target_os = "macos") {
                        out.push(crate::wifi::finder_hint().into());
                    }
                    out.push(
                        ictl_l10n::tr!(
                            "若持续缺失，可重启 usbmuxd。",
                            "If the endpoint is still missing, you can restart usbmuxd."
                        )
                        .into(),
                    );
                }
                if let Some(ep) = network.or_else(|| eps.iter().find(|e| e.udid.eq_ignore_ascii_case(&udid))) {
                    let (link, probe_result) = if is_own_controlled(g, &udid) {
                        let Ok(_hold) = self.wifi_lease(g, &udid).await else { continue };
                        let active_dev =
                            g.conn.device().filter(|d| d.udid.eq_ignore_ascii_case(&udid) && d.link() == ep.link);
                        let is_active = active_dev.is_some();
                        let d = match active_dev {
                            Some(d) if current_probe(g, ep, host.listed_gen, self.gate.generation()) => d.clone(),
                            Some(_) => {
                                out.push(ictl_l10n::trf!(
                                    "⚠️ {udid} 的连接在诊断期间变化，请重新运行 doctor",
                                    "⚠️ The connection for {udid} changed during diagnostics. Run doctor again."
                                ));
                                continue;
                            }
                            None if self.gate.generation() == host.listed_gen => self.device_from_endpoint(ep),
                            None => {
                                out.push(ictl_l10n::trf!(
                                    "⚠️ {udid} 的连接在诊断期间变化，请重新运行 doctor",
                                    "⚠️ The connection for {udid} changed during diagnostics. Run doctor again."
                                ));
                                continue;
                            }
                        };
                        let link = d.link();
                        let res = self.doctor_wifi_connections(&d).await.map_err(|e| e.to_string());
                        if res.is_err() && is_active {
                            // Only the current attachment's own session may revoke its grant.
                            // A separate diagnostic probe reports its result without changing policy.
                            self.maybe_block_identity(g).await;
                        }
                        (link, res)
                    } else {
                        let probe = off_lock_probes
                            .filter(|p| p.generation == host.listed_gen && host.listed_gen == self.gate.generation())
                            .and_then(|p| p.results.get(&udid.to_ascii_uppercase()));
                        match probe {
                            Some(OffLockWifiProbe::Skipped) => continue,
                            Some(OffLockWifiProbe::Probed { link, result }) => (*link, result.clone()),
                            None => {
                                out.push(ictl_l10n::trf!(
                                    "⚠️ {udid} 的连接在诊断期间变化，请重新运行 doctor",
                                    "⚠️ The connection for {udid} changed during diagnostics. Run doctor again."
                                ));
                                continue;
                            }
                        }
                    };
                    match probe_result {
                        Ok(enabled) => {
                            out.push(format!(
                                "{} {udid} · {link} · TLS ✓ · EnableWifiConnections={enabled}",
                                if enabled { "✅" } else { "❌" },
                            ));
                            fails += u32::from(!enabled);
                        }
                        Err(e) => {
                            out.push(format!("❌ {udid} · {link}: {e}"));
                            fails += 1;
                            continue;
                        }
                    }
                    if network.is_some() {
                        let active =
                            g.conn.device().is_some_and(|d| {
                                d.udid.eq_ignore_ascii_case(&udid) && d.link() == ictl_device::Link::Wifi
                            }) && g.conn.state == DeviceState::Ready
                                && g.conn.connected_at.elapsed() > Duration::from_secs(10);
                        // by where this endpoint comes from: usbmuxd may list network devices too (macOS, netmuxd)
                        let own = network.is_some_and(|ep| discovery.as_ref().is_some_and(|d| d.owns(ep)));
                        out.push(
                            match (active, own) {
                                (true, false) => ictl_l10n::tr!(
                                    "✅ 无线控制会话仍在线（保活由 usbmuxd 管理）",
                                    "✅ Wireless control session remains online (heartbeat managed by usbmuxd)"
                                ),
                                (false, false) => ictl_l10n::tr!(
                                    "保活由 usbmuxd 管理；持续连接尚未验证",
                                    "Heartbeat managed by usbmuxd; sustained connectivity not yet verified"
                                ),
                                (true, true) => ictl_l10n::tr!(
                                    "✅ 无线控制会话仍在线（保活由守护进程管理）",
                                    "✅ Wireless control session remains online (heartbeat held by the daemon)"
                                ),
                                (false, true) => ictl_l10n::tr!(
                                    "保活由守护进程管理；持续连接尚未验证",
                                    "Heartbeat held by the daemon; sustained connectivity not yet verified"
                                ),
                            }
                            .into(),
                        );
                    }
                }
            }
        }
        if g.conn.missing.is_some() && g.waiting() {
            out.push(ictl_l10n::tr!("正在等待手机重新连接", "Waiting for the phone to reconnect").into());
            return out.join("\n");
        }
        match (g.conn.device(), &g.conn.info) {
            (Some(d), info) => {
                let i = info.clone().unwrap_or_default();
                out.push(ictl_l10n::trf!(
                    "✅ 已连接 {} {} iOS {}",
                    "✅ Connected {} {} iOS {}",
                    d.udid,
                    i.product_type,
                    i.product_version
                ));
                let major = i.major_version();
                if major > 0 && major < 17 {
                    out.push(
                        ictl_l10n::tr!(
                            "⚠️  iOS 低于 17  未在此版本测试过",
                            "⚠️  iOS below 17  not tested on this version"
                        )
                        .into(),
                    );
                } else if major > 0 && major < 27 {
                    out.push(
                        ictl_l10n::tr!(
                            "⚠️  iOS 低于 27  HID 后备路线(免签名截图/点击)不可用,只能走 WDA",
                            "⚠️  iOS below 27  no HID fallback (screenshots/taps without signing), WDA only"
                        )
                        .into(),
                    );
                }
            }
            // 选定的那台没接、别的接着：usbmuxd 没问题，不是重启它能解决的
            (None, _) if self.pinned(g).is_some() && !g.conn.connected.is_empty() => {
                let p = self.pinned(g).unwrap_or_default();
                // what select would do (as the device hints say): a named instance doesn't switch, the default
                // one only to a device no other instance has or is registered to
                let sw = self.switchable(None, g.conn.connected.iter().map(|d| d.udid.as_str()));
                let how = match (&self.cfg.instance, &self.cfg.udid) {
                    (Some(_), _) => None,
                    (None, Some(_)) => Some(ictl_l10n::tr!(
                        "或改 ~/.config/iphone-control/env 里的 IPHONE_UDID",
                        "or change IPHONE_UDID in ~/.config/iphone-control/env"
                    )),
                    (None, None) if !sw.free(None, g.conn.connected.iter().map(|d| d.udid.as_str())) => None,
                    // beside named instances the default one can't go back to automatic
                    (None, None) if sw.no_auto => Some(ictl_l10n::tr!(
                        "或 iphone-control select 换成接着的另一台",
                        "or switch to another connected device with iphone-control select"
                    )),
                    (None, None) => Some(ictl_l10n::tr!(
                        "或 iphone-control select 换成接着的另一台(auto 改回自动选)",
                        "or switch to another connected device with iphone-control select (auto for automatic)"
                    )),
                };
                let how = how.map(|h| ictl_l10n::trf!(";{h}", "; {h}")).unwrap_or_default();
                out.push(ictl_l10n::trf!(
                    "❌ 选定的设备 {p} 没连接\n     → 接上它{how}",
                    "❌ The selected device {p} is not connected\n     → plug it in{how}"
                ));
                fails += 1;
            }
            (None, _) => {
                out.push(
                    if cfg!(target_os = "macos") {
                        ictl_l10n::tr!("❌ 守护进程看不到手机\n     → 重新插拔数据线;仍不行就 sudo launchctl kickstart -k system/com.apple.usbmuxd", "❌ The daemon can't see the phone\n     → replug the cable; if that doesn't help, sudo launchctl kickstart -k system/com.apple.usbmuxd")
                    } else if cfg!(windows) {
                        ictl_l10n::tr!("❌ 守护进程看不到手机\n     → 重新插拔数据线;仍不行就关掉再打开「Apple 设备」应用", "❌ The daemon can't see the phone\n     → replug the cable; if that doesn't help, close the Apple Devices app and open it again")
                    } else {
                        ictl_l10n::tr!("❌ 守护进程看不到手机\n     → 重新插拔数据线;仍不行就 sudo systemctl restart usbmuxd", "❌ The daemon can't see the phone\n     → replug the cable; if that doesn't help, sudo systemctl restart usbmuxd")
                    }
                    .into(),
                );
                fails += 1;
            }
        }
        out.push(ictl_l10n::trf!("   状态：{}", "   State: {}", self.state_describe(g)));
        if let Some(l) = self.devices_line(g) {
            out.push(format!("   {l}"));
        }

        // 原生控制（iOS 27 起）不用 WDA：签名的事照样列出来（WDA 暂时还装着、照常重签），但不算问题
        let native = self.native(g);
        let fails_before_signing = fails;
        out.push(if native {
            ictl_l10n::tr!(
                "== Apple ID 与签名(原生控制用不到,仅供参考)",
                "== Apple ID and signing (not needed for native control, for reference)"
            )
            .into()
        } else {
            ictl_l10n::tr!("== Apple ID 与签名", "== Apple ID and signing").into()
        });
        match host.signed_in {
            true => out.push(ictl_l10n::tr!("✅ 已登录 Apple ID", "✅ Signed in to an Apple ID").into()),
            false => {
                out.push(
                    ictl_l10n::tr!(
                        "❌ 没有登录 Apple ID\n     → iphone-control login",
                        "❌ Not signed in to an Apple ID\n     → iphone-control login"
                    )
                    .into(),
                );
                fails += 1;
            }
        }
        if host.signed_in {
            use ictl_sign::account::OriginCheck;
            match &host.anisette {
                Ok(OriginCheck::Fresh | OriginCheck::Known) => {}
                Ok(OriginCheck::Unknown) => out.push(
                    ictl_l10n::tr!(
                        "⚠️  Anisette 状态是旧版本生成的，没记是用哪个地址生成的（单实例照旧能用；要加命名实例时先处理）\n     → iphone-control login --reprovision-anisette（确知就是现在的地址：--confirm-anisette-origin）",
                        "⚠️  The anisette state was made by an older version, without recording with which address (fine for a single instance; deal with it before adding a named instance)\n     → iphone-control login --reprovision-anisette (or --confirm-anisette-origin if you know it was the current address)"
                    )
                    .into(),
                ),
                Ok(OriginCheck::Mismatch { recorded, configured }) => {
                    out.push(ictl_l10n::trf!(
                        "❌ Anisette 状态是用 {recorded} 生成的，现在配置的是 {configured}：会话检查和签名都不会用它\n     → 改回原来的地址，或 iphone-control login --reprovision-anisette",
                        "❌ The anisette state was made with {recorded}, but {configured} is configured: session checks and signing won't use it\n     → set the old address again, or iphone-control login --reprovision-anisette"
                    ));
                    fails += 1;
                }
                Err(e) => {
                    out.push(ictl_l10n::trf!("❌ 读不了 Anisette 状态：{e}", "❌ Can't read the anisette state: {e}"));
                    fails += 1;
                }
            }
        }
        match &g.persisted.wda_bundle {
            Some(b) => {
                out.push(ictl_l10n::trf!("✅ WDA 已签名 {b}", "✅ WDA signed {b}"));
                // 接着手机时看手机上装的那份：最近一次签名可能是给别的手机签的
                if g.conn.device().is_some() {
                    self.refresh_device_profile(g).await;
                }
                let whose = match &g.dev.device_profile {
                    DeviceProfile::Expires(_) => {
                        ictl_l10n::tr!("这台手机上的描述文件", "The provisioning profile on this phone")
                    }
                    DeviceProfile::Unknown(e) => {
                        out.push(ictl_l10n::trf!("⚠️  读不到手机上的描述文件({e}),下面按上次签名的记录", "⚠️  Can't read the provisioning profiles on the phone ({e}), going by the last signing record"));
                        ictl_l10n::tr!("描述文件", "The provisioning profile")
                    }
                    _ => ictl_l10n::tr!("描述文件", "The provisioning profile"),
                };
                match g.dev.device_profile.left_with_fallback(g.persisted.profile_expires) {
                    _ if g.dev.device_profile == DeviceProfile::Missing => {
                        out.push(
                            ictl_l10n::tr!("❌ 这台手机上没有装当前 Apple ID 签的 WDA\n     → iphone-control setup(会把这台手机注册到 Apple ID 并装上 WDA)", "❌ No WDA signed by the current Apple ID on this phone\n     → iphone-control setup (registers this phone with the Apple ID and installs WDA)")
                                .into(),
                        );
                        fails += 1;
                    }
                    Some(left) if left.is_zero() => {
                        out.push(ictl_l10n::trf!(
                            "❌ {whose}已过期\n     → iphone-control resign --force",
                            "❌ {whose} has expired\n     → iphone-control resign --force"
                        ));
                        fails += 1;
                    }
                    Some(left) if left < Duration::from_secs(48 * 3600) => {
                        out.push(ictl_l10n::trf!(
                            "⚠️  {whose}只剩 {} 小时  守护进程会自动重签",
                            "⚠️  {whose} has only {} hours left  the daemon re-signs automatically",
                            left.as_secs() / 3600
                        ));
                    }
                    Some(left) => out.push(ictl_l10n::trf!(
                        "✅ {whose}有效  还剩 {} 天",
                        "✅ {whose} is valid  {} days left",
                        left.as_secs() / 86400
                    )),
                    None => out.push(
                        ictl_l10n::tr!(
                            "⚠️  不知道描述文件什么时候到期",
                            "⚠️  Unknown when the provisioning profile expires"
                        )
                        .into(),
                    ),
                }
                // 描述文件有效不代表能启动：签 WDA 的证书一被吊销（同一个 Apple ID 在别处新建证书、满了吊销旧的），
                // 每台设备上用它签的 WDA 都起不来
                match (g.conn.device().is_some(), g.dev.foreign_wda) {
                    (true, Some(true)) if g.conn.state == DeviceState::Ready => out.push(ictl_l10n::tr!(
                        "⚠️  这台设备上的 WDA 不是本机的签名证书签的(别的机器或旧的数据目录签的)  现在能用;签它的证书一被吊销就起不来,那时守护进程会自动重签",
                        "⚠️  The WDA on this device wasn't signed with this machine's certificate (another machine or an old data directory signed it)  works now; once that certificate is revoked it won't start, and the daemon re-signs it then"
                    ).into()),
                    (true, Some(true)) => {
                        out.push(ictl_l10n::tr!(
                            "❌ 这台设备上的 WDA 不是本机的签名证书签的(别的机器或旧的数据目录签的,签它的证书多半已被吊销)\n     → iphone-control sign",
                            "❌ The WDA on this device wasn't signed with this machine's certificate (another machine or an old data directory signed it, and that certificate was most likely revoked)\n     → iphone-control sign"
                        ).into());
                        fails += 1;
                    }
                    (true, Some(false)) => out.push(
                        ictl_l10n::tr!(
                            "✅ 这台设备上的 WDA 是本机的签名证书签的",
                            "✅ The WDA on this device was signed with this machine's certificate"
                        )
                        .into(),
                    ),
                    _ => {}
                }
                match g.upkeep.own_cert {
                    Some((at, true)) => out.push(ictl_l10n::trf!(
                        "✅ 本机的签名证书还在 Apple ID 的团队里  {}前查过",
                        "✅ This machine's signing certificate is still in the Apple ID's team  checked {} ago",
                        ago(at.elapsed())
                    )),
                    Some((at, false)) => {
                        out.push(ictl_l10n::trf!(
                            "❌ 本机的签名证书已不在 Apple ID 的团队里({}前查的):别处新建证书时把它吊销了,用它签的 WDA 都起不来\n     → iphone-control sign(新建证书并重签这台;其他设备切过去时会自动重签)",
                            "❌ This machine's signing certificate is no longer in the Apple ID's team (checked {} ago): it was revoked when a certificate was created elsewhere, so WDA signed with it won't start\n     → iphone-control sign (creates a new certificate and re-signs this device; other devices are re-signed automatically when you switch to them)",
                            ago(at.elapsed())
                        ));
                        fails += 1;
                    }
                    // 守护进程启动约 90 秒后的会话检查才第一次查
                    None => {}
                }
            }
            None => {
                out.push(
                    ictl_l10n::tr!(
                        "❌ WDA 还没签名安装\n     → iphone-control sign",
                        "❌ WDA not signed and installed yet\n     → iphone-control sign"
                    )
                    .into(),
                );
                fails += 1;
            }
        }
        if let Some(r) = g.persisted.last_resign_text() {
            out.push(ictl_l10n::trf!("   上次重签：{r}", "   Last re-sign: {r}"));
        }

        if native {
            fails = fails_before_signing;
            out.push(ictl_l10n::tr!("== 原生控制", "== Native control").into());
            match Box::pin(self.ax_read(g, self.ax_wait())).await {
                Ok(_) => out.push(
                    ictl_l10n::tr!(
                        "✅ 无障碍服务可用（读界面、按名字点击不用 WDA；触摸、按键经 HID）",
                        "✅ Accessibility service available (reading the screen and tapping by text without WDA; touches and keys through HID)"
                    )
                    .into(),
                ),
                Err(e) => {
                    out.push(ictl_l10n::trf!(
                        "❌ 读不了界面：{e}\n     → 等守护进程准备好(状态见上);一直不行就设 ICTL_IOS_BACKEND=wda 改回 WDA",
                        "❌ Can't read the screen: {e}\n     → wait for the daemon to get the phone ready (state above); if it never does, set ICTL_IOS_BACKEND=wda to go back to WDA"
                    ));
                    fails += 1;
                }
            }
        }
        if !native {
            out.push("== WDA".into());
            match self.route(g) {
                Route::Wda { client: w, .. } if w.ready().await.unwrap_or(false) => {
                    out.push(ictl_l10n::tr!("✅ WDA 就绪", "✅ WDA ready").into())
                }
                Route::Wda { .. } | Route::Native | Route::Hid | Route::Unavailable => {
                    out.push(ictl_l10n::trf!("❌ WDA 不可用：{}", "❌ WDA unavailable: {}", self.state_describe(g)));
                    fails += 1;
                }
            }
        }

        let (lines, failed) = self.instance_lines();
        out.extend(lines);
        fails += failed;

        out.push(ictl_l10n::tr!("== 附加功能", "== Extras").into());
        if self.cfg.notify.any() {
            out.push(ictl_l10n::tr!("✅ 通知已配置", "✅ Notifications configured").into());
        } else {
            out.push(ictl_l10n::tr!("⚠️  没有配置通知  重签失败、手机离线、需要输密码时不会提醒你", "⚠️  No notifications configured  you won't be alerted when re-signing fails, the phone goes offline or a passcode is needed").into());
        }
        let unlock = self.unlock_cfg(g.conn.device().map(|d| d.udid.as_str()));
        if self.cfg.legacy_passcode_file().is_file() {
            out.push(
                ictl_l10n::tr!("⚠️  旧版锁屏密码还没有绑定设备。请确认目标设备的 UDID，再运行 iphone-control passcode set --device <UDID>", "⚠️  The legacy passcode is still unassigned. Confirm the intended device's UDID and run iphone-control passcode set --device <UDID>.")
                    .into(),
            );
        }
        if unlock.disabled_by_failure() {
            out.push(
                ictl_l10n::tr!("❌ 自动解锁已停用(之前输错过或输入中途出错)\n     → 核对密码后 iphone-control unlock-reset", "❌ Auto-unlock is disabled (a wrong passcode or an error while entering it)\n     → check the passcode, then iphone-control unlock-reset").into(),
            );
            fails += 1;
        } else if unlock.enabled() {
            out.push(ictl_l10n::tr!("✅ 自动解锁已启用(这台设备)", "✅ Auto-unlock enabled (this device)").into());
        } else if g.conn.device().is_some() {
            out.push(ictl_l10n::tr!("⚠️  这台设备没设自动解锁密码  锁屏时需要人工解锁(可选:iphone-control passcode set)", "⚠️  No auto-unlock passcode for this device  unlock it by hand when locked (optional: iphone-control passcode set)").into());
        } else {
            out.push(
                ictl_l10n::tr!("⚠️  没接设备,看不了自动解锁", "⚠️  No device connected, can't check auto-unlock")
                    .into(),
            );
        }
        let store = self.cfg.unlock_disabled();
        if store.legacy() {
            out.push(
                ictl_l10n::tr!("⚠️  旧版本停用过自动解锁、没记是哪台设备:还没解除的设备都停用着,逐台核对密码后各运行一次 unlock-reset(别的设备加 --device)", "⚠️  An older version disabled auto-unlock without saying for which device: every device not yet re-enabled stays disabled; check each one's passcode and run unlock-reset for each (--device for another one)").into(),
            );
        } else if !store.settled() {
            out.push(
                ictl_l10n::tr!("⚠️  自动解锁的停用记录没整理好(上次中断或数据目录不可写),所有设备暂时停用;看 daemon.log,修好后重启守护进程", "⚠️  The auto-unlock disabled records aren't in order (cut short last time, or the data directory isn't writable), so every device is disabled for now; see daemon.log and restart the daemon once fixed").into(),
            );
        }
        out.push(host.picture);
        out.extend(format_removed_env_notices(&host.removed_env));
        out.push(String::new());
        out.push(if fails == 0 {
            ictl_l10n::tr!("全部正常", "All good").into()
        } else {
            ictl_l10n::trf!("{fails} 项需要处理", "{fails} item(s) need attention")
        });
        out.join("\n")
    }
}

impl Daemon {
    /// The instances' part (docs/dev/multi-instance-plan.md 5.5), only when there are named ones: the output of a
    /// lone default instance stays as it was
    fn instance_lines(&self) -> (Vec<String>, u32) {
        let (mut out, mut fails) = (Vec::new(), 0);
        let registry = self.cfg.registry_dir();
        let scan: crate::registry::FreshScan = match self.registry.fresh_scan(&registry) {
            Ok(s) => s,
            Err(e) => {
                out.push(ictl_l10n::tr!("== 实例", "== Instances").into());
                out.push(ictl_l10n::trf!(
                    "❌ 读不了实例登记（{}）：{e}",
                    "❌ The instance registry can't be read ({}): {e}",
                    registry.display()
                ));
                return (out, 1);
            }
        };
        if !scan.any() && self.cfg.instance.is_none() {
            return (out, 0);
        }
        out.push(ictl_l10n::tr!("== 实例", "== Instances").into());
        let names: Vec<&str> = scan.registered.iter().map(|r| r.name.as_str()).collect();
        out.push(ictl_l10n::trf!(
            "✅ 这是实例 {}；登记的命名实例：{}",
            "✅ This is the instance {}; named instances registered: {}",
            self.cfg.instance_name(),
            if names.is_empty() { "-".into() } else { names.join(", ") }
        ));
        let mut seen_udid: Vec<(String, &str)> = Vec::new();
        let mut seen_port: Vec<(u16, &str)> = Vec::new();
        for r in &scan.registered {
            let u = r.managed.udid.to_ascii_uppercase();
            if let Some((_, other)) = seen_udid.iter().find(|(x, _)| *x == u) {
                out.push(ictl_l10n::trf!(
                    "❌ 实例 {} 和 {other} 登记了同一台设备 {u}",
                    "❌ The instances {} and {other} have the same device {u}",
                    r.name
                ));
                fails += 1;
            }
            if let Some((_, other)) = seen_port.iter().find(|(p, _)| *p == r.managed.port) {
                out.push(ictl_l10n::trf!(
                    "❌ 实例 {} 和 {other} 登记了同一个端口 {}",
                    "❌ The instances {} and {other} have the same port {}",
                    r.name,
                    r.managed.port
                ));
                fails += 1;
            }
            seen_udid.push((u, &r.name));
            seen_port.push((r.managed.port, &r.name));
        }
        if self.cfg.instance.is_none()
            && let Some(u) = &self.cfg.udid
            && let Some(by) = scan.reserved_by(u)
        {
            out.push(ictl_l10n::trf!(
                "❌ 共用设置里的 IPHONE_UDID={u} 是实例 {by} 的设备\n     → 从 ~/.config/iphone-control/env 删掉它，用 iphone-control select 给默认实例选另一台",
                "❌ IPHONE_UDID={u} in the shared settings is the instance {by}'s device\n     → remove it from ~/.config/iphone-control/env and select another device for the default instance with iphone-control select"
            ));
            fails += 1;
        }
        for p in &scan.pending {
            out.push(ictl_l10n::trf!(
                "⚠️  实例 {} 的添加没做完\n     → iphone-control instance add --resume {} 继续，或 instance remove {} 清掉",
                "⚠️  Adding the instance {} didn't finish\n     → continue with iphone-control instance add --resume {}, or clear it with instance remove {}",
                p.name, p.name, p.name
            ));
        }
        for (udid, r) in crate::adopt::all(&self.cfg.adopt_dir()) {
            if r.cleanup_pending {
                out.push(ictl_l10n::trf!(
                    "⚠️  {udid} 上的后台 WDA（进程 {}）该结束而没结束：下一个控制这台的实例会结束它",
                    "⚠️  The background WDA on {udid} (pid {}) was to be ended and wasn't: the next instance to control the device ends it",
                    r.pid
                ));
            }
        }
        if self.cfg.unlock_disabled().legacy() {
            out.push(
                ictl_l10n::tr!(
                    "⚠️  有旧版本的自动解锁停用记录，不知道是哪台：所有设备都停用\n     → 核对每台的密码后 iphone-control unlock-reset --device <UDID>",
                    "⚠️  There is an older version's auto-unlock disabled record, of no known device: every device is disabled\n     → check each device's passcode, then iphone-control unlock-reset --device <UDID>"
                )
                .into(),
            );
        }
        if !crate::protocol::running_as_root() && std::path::Path::new("/run/iphone-control/ctl.sock").exists() {
            out.push(
                ictl_l10n::tr!(
                    "⚠️  root 的守护进程也在运行：它和本用户的实例会争同一批设备",
                    "⚠️  A daemon of root's is running too: it and this user's instances would compete for the same devices"
                )
                .into(),
            );
        }
        out.push(
            ictl_l10n::tr!(
                "ℹ️  有命名实例时不要降级到 0.3.2：先 instance remove 掉所有命名实例",
                "ℹ️  With named instances don't downgrade to 0.3.2: instance remove every named instance first"
            )
            .into(),
        );
        (out, fails)
    }
}

fn current_probe(g: &Inner, listed: &ictl_device::Endpoint, listed_gen: u64, current_gen: u64) -> bool {
    !g.waiting() && current_gen == listed_gen && g.conn.device().is_some_and(|d| d.is_endpoint(listed))
}

/// What the daemon's own discovery says of a Wi-Fi phone it doesn't reach now
fn discovery_line(udid: &str, report: Option<&ictl_device::discovery::Report>) -> String {
    let Some(r) = report else {
        return ictl_l10n::trf!(
            "⚠️ {udid}：还没开始在局域网里找它，稍后再运行 doctor",
            "⚠️ {udid}: not being looked for on the network yet; run doctor again shortly"
        );
    };
    let address = r.address.map(|a| a.ip().to_string()).unwrap_or_else(|| "-".into());
    let error = r.last_error.as_deref().unwrap_or("-");
    if r.advertised {
        ictl_l10n::trf!(
            "⚠️ {udid}：局域网里能看到它（{address}），但连不上：{error}",
            "⚠️ {udid}: seen on the network ({address}) but unreachable: {error}"
        )
    } else {
        ictl_l10n::trf!(
            "⚠️ {udid}：局域网里没看到它。唤醒手机，确认它和这台电脑在同一子网、Wi-Fi 允许设备互访（企业或访客 Wi-Fi 可能隔离设备）；在容器里运行要用 --network host。上次：{address}，{error}",
            "⚠️ {udid}: not seen on the network. Wake the phone and check that it shares a subnet with this computer and that the Wi-Fi lets devices reach each other (corporate or guest Wi-Fi may isolate them); in a container, use --network host. Last: {address}, {error}"
        )
    }
}

/// [`Daemon::doctor`]'s checks of this machine ([`Daemon::doctor_host`])
pub(crate) struct DoctorHost {
    pub(crate) listed_gen: u64,
    usbmuxd: Result<Vec<ictl_device::Endpoint>, String>,
    /// Listing can succeed without usbmuxd when this daemon finds Wi-Fi phones itself
    usbmuxd_up: bool,
    usb: Option<bool>,
    signed_in: bool,
    anisette: Result<ictl_sign::account::OriginCheck, String>,
    picture: String,
    removed_env: Vec<&'static crate::protocol::env::RemovedVar>,
}

/// Gentle `doctor` warning lines for removed environment variables that are still set to a non-empty value.
fn format_removed_env_notices(removed: &[&crate::protocol::env::RemovedVar]) -> Vec<String> {
    removed
        .iter()
        .map(|v| {
            ictl_l10n::trf!(
                "⚠️  已移除的配置项 {}（{}），可从 ~/.config/iphone-control/env 或环境中移除，移除后重启守护进程生效",
                "⚠️  Removed setting {} ({}); you can remove it from ~/.config/iphone-control/env or your environment and restart the daemon",
                v.name,
                v.reason()
            )
        })
        .collect()
}

/// 控制台（`iphone-control viewer`）的画面能不能用 H.264：macOS 上本程序直接调 VideoToolbox 编 WDA 的 JPEG，不用
/// ffmpeg，但 iOS 27 起的手机自己的 HEVC 视频要在浏览器解不了 HEVC 时转成 H.264，这得有 ffmpeg（[`mac_picture`]）；
/// 其他系统要有 ffmpeg，Linux 上用显卡编码还要能打开 `/dev/dri/renderD*`（`render` 组）。只看前提，不试编码：
/// 用哪个编码器，`viewer` 启动时会说
async fn viewer_picture() -> String {
    if crate::config::env(crate::protocol::env::VIEWER_CODEC).is_some_and(|v| v.eq_ignore_ascii_case("mjpeg")) {
        return ictl_l10n::tr!(
            "✅ 控制台画面按设置用 MJPEG(IPHONE_CONTROL_VIEWER_CODEC=mjpeg)",
            "✅ Viewer picture uses MJPEG as set (IPHONE_CONTROL_VIEWER_CODEC=mjpeg)"
        )
        .into();
    }
    let mut version = None;
    for p in crate::protocol::ffmpeg_paths() {
        // killed if it doesn't answer in time (the timeout drops it; without this it would run on)
        let run = tokio::process::Command::new(&p)
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        if let Ok(Ok(o)) = tokio::time::timeout(Duration::from_secs(5), run).await
            && o.status.success()
        {
            let line = String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or_default().to_owned();
            version = Some(line.split_whitespace().nth(2).unwrap_or("?").to_owned());
            break;
        }
    }
    if cfg!(target_os = "macos") {
        return mac_picture(version.as_deref());
    }
    let Some(version) = version else {
        return ictl_l10n::trf!(
            "⚠️  没找到 ffmpeg  控制台画面用 MJPEG,流量约为 H.264 的 15 倍,走外网会卡;iOS 27 起画面判稳也会回退较慢的整屏 PNG 轮询(可选:{})",
            "⚠️  ffmpeg not found  the viewer's picture uses MJPEG (about 15x H.264 traffic, stutters over the internet) and iOS 27+ visual settling falls back to slower full-screen PNG polling (optional: {})",
            if cfg!(windows) { "winget install Gyan.FFmpeg" } else { "sudo apt install ffmpeg" }
        );
    };
    if cfg!(target_os = "linux") {
        let nodes: Vec<std::path::PathBuf> = std::fs::read_dir("/dev/dri")
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
                    .collect()
            })
            .unwrap_or_default();
        let usable = nodes.iter().any(|n| std::fs::OpenOptions::new().read(true).write(true).open(n).is_ok());
        if !nodes.is_empty() && !usable {
            return ictl_l10n::trf!(
                "⚠️  ffmpeg {version} 在,但打不开显卡({}),控制台画面只能用 CPU 编码
     → sudo usermod -aG render $USER,重新登录后生效",
                "⚠️  ffmpeg {version} is there, but the GPU ({}) can't be opened, so the viewer's picture is encoded on the CPU
     → sudo usermod -aG render $USER, then log in again",
                nodes[0].display()
            );
        }
    }
    ictl_l10n::trf!(
        "✅ 控制台画面可用 H.264(ffmpeg {version};用哪个编码器,运行 viewer 时显示)",
        "✅ The viewer's picture can use H.264 (ffmpeg {version}; the encoder is shown when viewer starts)"
    )
}

/// [`viewer_picture`] on macOS, given ffmpeg's version if there is one. WDA's picture is H.264 without ffmpeg; the
/// phone's own HEVC (iOS 27 and later) is shown as it is where the browser decodes HEVC, and transcoded by ffmpeg
/// where it doesn't: without ffmpeg such a page gets no picture (the control page's `/video` refuses, 404)
fn mac_picture(ffmpeg: Option<&str>) -> String {
    match ffmpeg {
        Some(version) => ictl_l10n::trf!(
            "✅ 控制台画面用 H.264(VideoToolbox,本程序直接调用);浏览器解不了手机的 HEVC 视频(iOS 27 起)时由 ffmpeg {version} 转成 H.264",
            "✅ The viewer's picture uses H.264 (VideoToolbox, called directly); ffmpeg {version} turns the phone's HEVC video (iOS 27 and later) into H.264 for a browser that can't decode HEVC"
        ),
        None => ictl_l10n::tr!(
            "✅ 控制台画面用 H.264(VideoToolbox,本程序直接调用,WDA 的画面不需要 ffmpeg)
   iOS 27 起画面是手机自己的 HEVC 视频:浏览器解不了 HEVC 时要 ffmpeg 转成 H.264,没找到 ffmpeg 就没有画面,画面判稳也会回退整屏 PNG 轮询(可选:brew install ffmpeg)",
            "✅ The viewer's picture uses H.264 (VideoToolbox, called directly, no ffmpeg needed for WDA's picture)
   From iOS 27 the picture is the phone's own HEVC video: a browser that can't decode HEVC needs ffmpeg to turn it into H.264 (without it, no picture) and visual settling falls back to PNG polling (optional: brew install ffmpeg)"
        )
        .into(),
    }
}

/// Redacts sensitive device identifiers, network addresses, email addresses, and host home usernames from a
/// `doctor` report while keeping loopback addresses (`127.0.0.1`, `::1`), iOS versions, and port numbers intact.
/// Returns `(redacted_text, changed)` where `changed` is `true` iff at least one value was redacted.
pub fn redact_report(report: &str) -> (String, bool) {
    let mut changed = false;
    let mut out = String::with_capacity(report.len());
    for (idx, line) in report.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let (r, c) = redact_line(line);
        changed |= c;
        out.push_str(&r);
    }
    (out, changed)
}

fn is_token_boundary(ch: Option<char>) -> bool {
    !ch.is_some_and(|c| c.is_ascii_alphanumeric())
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn mask_udid(s: &str) -> String {
    format!("{}…{}", &s[..4], &s[s.len() - 4..])
}

fn match_modern_udid(bytes: &[u8], i: usize) -> Option<usize> {
    // 8 hex + '-' + 16 hex = 25 bytes
    if i + 25 > bytes.len() || bytes[i + 8] != b'-' {
        return None;
    }
    if !bytes[i..i + 8].iter().all(|&b| is_hex(b)) || !bytes[i + 9..i + 25].iter().all(|&b| is_hex(b)) {
        return None;
    }
    Some(25)
}

fn match_legacy_udid(bytes: &[u8], i: usize) -> Option<usize> {
    // 40 contiguous hex bytes
    if i + 40 > bytes.len() || !bytes[i..i + 40].iter().all(|&b| is_hex(b)) {
        return None;
    }
    Some(40)
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn match_email(bytes: &[u8], i: usize) -> Option<usize> {
    let mut j = i;
    while j < bytes.len() && is_email_local(bytes[j]) {
        j += 1;
    }
    if j == i || j >= bytes.len() || bytes[j] != b'@' {
        return None;
    }
    let domain_start = j + 1;
    let mut k = domain_start;
    while k < bytes.len() && is_email_domain(bytes[k]) {
        k += 1;
    }
    // Trim trailing dots/hyphens so sentence punctuation (`foo@bar.com.`) is kept.
    while k > domain_start && matches!(bytes[k - 1], b'.' | b'-') {
        k -= 1;
    }
    let domain = &bytes[domain_start..k];
    if domain.is_empty()
        || !domain.contains(&b'.')
        || domain.starts_with(b".")
        || domain.starts_with(b"-")
        || domain.windows(2).any(|w| w == b"..")
    {
        return None;
    }
    let tld_len = domain.rsplit(|&b| b == b'.').next().map_or(0, <[u8]>::len);
    if tld_len < 2 {
        return None;
    }
    Some(k - i)
}

fn match_ipv4(bytes: &[u8], i: usize) -> Option<(usize, bool)> {
    // Must not be preceded by digit or dot.
    if i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.') {
        return None;
    }
    let mut j = i;
    let mut octets = [0u8; 4];
    for (idx, oct) in octets.iter_mut().enumerate() {
        let start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let len = j - start;
        if len == 0 || len > 3 {
            return None;
        }
        let val: u16 = std::str::from_utf8(&bytes[start..j]).ok()?.parse().ok()?;
        if val > 255 {
            return None;
        }
        *oct = val as u8;
        if idx < 3 {
            if j >= bytes.len() || bytes[j] != b'.' {
                return None;
            }
            j += 1;
        }
    }
    // Must not be followed by a digit, or by `.` + digit (avoids prefixes of 5-part strings while allowing sentence
    // periods like `IP 192.168.2.10.`).
    if j < bytes.len()
        && (bytes[j].is_ascii_digit() || (bytes[j] == b'.' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit()))
    {
        return None;
    }
    let is_loopback = octets == [127, 0, 0, 1];
    Some((j - i, is_loopback))
}

fn is_ipv6_char(b: u8) -> bool {
    b.is_ascii_hexdigit() || b == b':' || b == b'.'
}

fn is_home_user_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn match_home_dir(bytes: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'/' | b'\\' | b'_' | b'-')) {
        return None;
    }
    let rest = &bytes[i..];
    let prefix_len = if rest.starts_with(b"/Users/") {
        7
    } else if rest.starts_with(b"/home/") {
        6
    } else if rest.len() > 9
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && matches!(rest[2], b'\\' | b'/')
        && rest[3..8].eq_ignore_ascii_case(b"users")
        && rest[8] == rest[2]
    {
        9
    } else {
        return None;
    };
    let mut j = i + prefix_len;
    while j < bytes.len() && is_home_user_char(bytes[j]) {
        j += 1;
    }
    if j == i + prefix_len {
        return None;
    }
    Some(j - i)
}

fn match_ipv6(bytes: &[u8], i: usize) -> Option<(usize, bool, bool)> {
    let bracketed = bytes[i] == b'[';
    let start = if bracketed { i + 1 } else { i };
    if start >= bytes.len() || !is_ipv6_char(bytes[start]) {
        return None;
    }
    // Must not start inside another hex/alphanumeric token. Allow a preceding `:` only when it terminates a
    // non-hex label word (e.g. `IPv6:fe80::abcd`, `addr:fd00::1`).
    if !bracketed && i > 0 {
        if bytes[i - 1].is_ascii_alphanumeric() {
            return None;
        }
        if bytes[i - 1] == b':' {
            let mut k = i - 1;
            while k > 0 && bytes[k - 1].is_ascii_alphanumeric() {
                k -= 1;
            }
            let label = &bytes[k..i - 1];
            let is_label_delim = !label.is_empty() && label.iter().any(|b| !b.is_ascii_hexdigit());
            if !is_label_delim {
                return None;
            }
        }
    }
    let mut j = start;
    while j < bytes.len() && is_ipv6_char(bytes[j]) {
        j += 1;
    }
    let addr_end = j;
    let addr_str = std::str::from_utf8(&bytes[start..addr_end]).ok()?;
    // Trim trailing dot/colon if unbracketed prose punctuation (`fe80::1:`).
    let trimmed = if bracketed { addr_str } else { addr_str.trim_end_matches('.') };
    let mut core = trimmed;
    let mut consumed_addr = trimmed.len();
    if !bracketed && core.ends_with(':') && !core.ends_with("::") {
        core = &core[..core.len() - 1];
        consumed_addr -= 1;
    }
    if core.matches(':').count() < 2 {
        return None;
    }
    let parsed: std::net::Ipv6Addr = core.parse().ok()?;
    let mut end = start + consumed_addr;
    // Optional `%zone` scope identifier (e.g. `fe80::1%en0`).
    if end < bytes.len() && bytes[end] == b'%' {
        let z_start = end + 1;
        let mut z = z_start;
        while z < bytes.len() && (bytes[z].is_ascii_alphanumeric() || matches!(bytes[z], b'_' | b'-' | b'.')) {
            z += 1;
        }
        if z > z_start {
            end = z;
        }
    }
    if bracketed {
        if end >= bytes.len() || bytes[end] != b']' {
            return None;
        }
        end += 1;
    } else if end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        return None;
    }
    Some((end - i, parsed.is_loopback(), bracketed))
}

fn is_url_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'`')
}

fn match_and_redact_url(line: &str, i: usize) -> Option<(usize, String, bool)> {
    let rest = &line[i..];
    let scheme_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else {
        return None;
    };
    if i > 0 && line.as_bytes()[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    // Scan until ASCII whitespace, quotes, angle brackets, or non-ASCII punctuation/whitespace.
    let mut end = scheme_len;
    for ch in rest[scheme_len..].chars() {
        if ch.is_ascii() {
            if is_url_stop(ch as u8) {
                break;
            }
        } else if ch.is_whitespace()
            || matches!(
                ch,
                '，' | '。'
                    | '；'
                    | '：'
                    | '（'
                    | '）'
                    | '、'
                    | '！'
                    | '？'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '【'
                    | '】'
            )
        {
            break;
        }
        end += ch.len_utf8();
    }
    // Trim trailing sentence punctuation.
    while end > scheme_len {
        let last = rest.as_bytes()[end - 1];
        if matches!(last, b'.' | b',' | b';' | b')' | b']') {
            end -= 1;
        } else {
            break;
        }
    }
    if end <= scheme_len {
        return None;
    }
    let url = &rest[..end];
    let scheme = &url[..scheme_len];
    let after_scheme = &url[scheme_len..];

    let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let tail = &after_scheme[auth_end..];

    let mut changed = false;
    let mut out = String::with_capacity(url.len());
    out.push_str(scheme);

    let host_port = if let Some((_userinfo, hp)) = authority.rsplit_once('@') {
        out.push_str("<redacted>@");
        changed = true;
        hp
    } else {
        authority
    };

    if host_port.starts_with('[') {
        if let Some(close) = host_port.find(']') {
            let inside = &host_port[1..close];
            let port = &host_port[close + 1..];
            let is_loopback = inside.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback());
            if !is_loopback && inside.parse::<std::net::Ipv6Addr>().is_ok() {
                out.push_str("[<ip>]");
                changed = true;
            } else {
                out.push_str(&host_port[..=close]);
            }
            out.push_str(port);
        } else {
            out.push_str(host_port);
        }
    } else {
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
            _ => (host_port, None),
        };
        if let Some((len, is_loopback)) = match_ipv4(host.as_bytes(), 0)
            && len == host.len()
            && !is_loopback
        {
            out.push_str("<ip>");
            changed = true;
        } else {
            out.push_str(host);
        }
        if let Some(p) = port {
            out.push(':');
            out.push_str(p);
        }
    }

    // Separate path, query, and fragment: scrub sensitive tokens inside the path without recursing into URL matching,
    // replace query with `?<redacted>`, and drop `#fragment`.
    let (path_and_query, has_frag) = match tail.split_once('#') {
        Some((pq, _)) => (pq, true),
        None => (tail, false),
    };
    if has_frag {
        changed = true;
    }
    match path_and_query.split_once('?') {
        Some((path, _query)) => {
            let (clean_path, _path_changed) = redact_url_path(path);
            out.push_str(&clean_path);
            out.push_str("?<redacted>");
            changed = true;
        }
        None => {
            let (clean_path, path_changed) = redact_url_path(path_and_query);
            out.push_str(&clean_path);
            changed |= path_changed;
        }
    }

    Some((end, out, changed))
}

fn redact_url_path(path: &str) -> (String, bool) {
    let (clean, changed) = redact_line_inner(path, false);
    if let Some(rest) = clean.strip_prefix('~') { (format!("/~{rest}"), changed) } else { (clean, changed) }
}

fn redact_line(line: &str) -> (String, bool) {
    redact_line_inner(line, true)
}

fn redact_line_inner(line: &str, scan_urls: bool) -> (String, bool) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        let prev_char = line[..i].chars().next_back();
        if scan_urls && let Some((len, url_out, url_changed)) = match_and_redact_url(line, i) {
            out.push_str(&url_out);
            i += len;
            changed |= url_changed;
            continue;
        }
        if let Some(len) = match_home_dir(bytes, i) {
            out.push('~');
            i += len;
            changed = true;
            continue;
        }
        if is_token_boundary(prev_char)
            && let Some(len) = match_modern_udid(bytes, i)
        {
            let next_char = line[i + len..].chars().next();
            if is_token_boundary(next_char) {
                out.push_str(&mask_udid(&line[i..i + len]));
                i += len;
                changed = true;
                continue;
            }
        }
        if is_token_boundary(prev_char)
            && let Some(len) = match_legacy_udid(bytes, i)
        {
            let next_char = line[i + len..].chars().next();
            if is_token_boundary(next_char) {
                out.push_str(&mask_udid(&line[i..i + len]));
                i += len;
                changed = true;
                continue;
            }
        }
        if (i == 0 || !is_email_local(bytes[i - 1]))
            && let Some(len) = match_email(bytes, i)
        {
            out.push_str("<email>");
            i += len;
            changed = true;
            continue;
        }
        if let Some((len, is_loopback)) = match_ipv4(bytes, i) {
            if is_loopback {
                out.push_str(&line[i..i + len]);
            } else {
                out.push_str("<ip>");
                changed = true;
            }
            i += len;
            continue;
        }
        if let Some((len, is_loopback, bracketed)) = match_ipv6(bytes, i) {
            if is_loopback {
                out.push_str(&line[i..i + len]);
            } else if bracketed {
                out.push_str("[<ip>]");
                changed = true;
            } else {
                out.push_str("<ip>");
                changed = true;
            }
            i += len;
            continue;
        }
        let ch = line[i..].chars().next().expect("i < bytes.len()");
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, changed)
}

/// 多久以前，粗到分钟、小时
fn ago(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m < 60 { ictl_l10n::trf!("{} 分钟", "{} min", m.max(1)) } else { ictl_l10n::trf!("{} 小时", "{} h", m / 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_current_generation_can_use_the_active_identity_session() {
        use ictl_device::{Device, Endpoint, Link};
        let daemon = crate::core::tests::test_daemon("doctor-probe-generation");
        let mut g = daemon.inner.lock().await;
        let ep = Endpoint {
            udid: "PHONE".into(),
            device_id: 5,
            link: Link::Wifi,
            network_address: Some("[::1]:0".parse().unwrap()),
        };
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        let listed_gen = daemon.gate.generation();
        assert!(current_probe(&g, &ep, listed_gen, daemon.gate.generation()));
        let old = Endpoint { network_address: Some("[::2]:0".parse().unwrap()), ..ep.clone() };
        assert!(!current_probe(&g, &old, listed_gen, daemon.gate.generation()));
        daemon.gate.advance_attachment_for_test(); // A new session happens to reuse the same address and mux ID.
        assert!(!current_probe(&g, &ep, listed_gen, daemon.gate.generation()));
    }

    #[test]
    fn ago_rounds_to_minutes_and_hours() {
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(ago(Duration::from_secs(5)), "1 分钟");
            assert_eq!(ago(Duration::from_secs(59 * 60)), "59 分钟");
            assert_eq!(ago(Duration::from_secs(25 * 3600)), "25 小时");
        });
    }

    /// On a Mac without ffmpeg, doctor no longer says H.264 needs none: the phone's HEVC (iOS 27) does, for a browser
    /// that can't decode HEVC
    #[test]
    fn a_mac_without_ffmpeg_is_told_hevc_needs_it() {
        for lang in [ictl_l10n::Lang::Zh, ictl_l10n::Lang::En] {
            ictl_l10n::with_lang(lang, || {
                let without = mac_picture(None);
                assert!(without.contains("HEVC") && without.contains("brew install ffmpeg"), "{without}");
                let with = mac_picture(Some("8.0"));
                assert!(with.contains("ffmpeg 8.0") && with.contains("HEVC"), "{with}");
                assert!(!with.contains("brew install"), "{with}");
            });
        }
    }

    #[test]
    fn doctor_warns_about_removed_env_vars_in_both_languages() {
        assert!(format_removed_env_notices(&[]).is_empty());
        let first = &crate::protocol::env::REMOVED[0];
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            let lines = format_removed_env_notices(&[first]);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].starts_with("⚠️") && lines[0].contains(first.name) && lines[0].contains(first.reason_zh));
        });
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            let lines = format_removed_env_notices(&[first]);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].starts_with("⚠️") && lines[0].contains(first.name) && lines[0].contains(first.reason_en));
        });
    }

    #[test]
    fn redact_report_masks_sensitive_values_and_preserves_diagnostics() {
        let sample = "\
== Device connection
✅ Connected 00008130-001A2B3C4D5E6F78 iPhone16,2 iOS 27.2.1
Legacy 0123456789abcdef0123456789abcdef01234567
⚠️ seen on the network (192.168.1.42) and 10.0.0.5 and 172.16.0.1 and 203.0.113.7
IPv6 fe80::1a2b:3c4d:5e6f:7890%en0 and fd00::1 and [2001:db8::1]:62078
Loopback 127.0.0.1:8200 and [::1]:62078 stay visible
Account user.name+tag@example.com
Path /Users/alice/work and /home/bob/.config/iphone-control/env
Keep iOS 18.7.12, ffmpeg 8.0, com.example.wda";
        let (out, changed) = redact_report(sample);
        assert!(changed);
        assert!(out.contains("0000…6F78"), "{out}");
        assert!(!out.contains("00008130-001A2B3C4D5E6F78"), "{out}");
        assert!(out.contains("0123…4567"), "{out}");
        assert!(!out.contains("0123456789abcdef0123456789abcdef01234567"), "{out}");
        assert!(!out.contains("192.168.1.42") && !out.contains("10.0.0.5") && !out.contains("203.0.113.7"), "{out}");
        assert!(out.contains("(<ip>)"), "{out}");
        assert!(!out.contains("fe80::1a2b") && !out.contains("fd00::1") && !out.contains("2001:db8::1"), "{out}");
        assert!(out.contains("[<ip>]:62078"), "{out}");
        assert!(out.contains("127.0.0.1:8200") && out.contains("[::1]:62078"), "{out}");
        assert!(out.contains("Account <email>") && !out.contains("user.name+tag@example.com"), "{out}");
        assert!(out.contains("Path ~/work and ~/.config/iphone-control/env"), "{out}");
        assert!(!out.contains("/Users/alice") && !out.contains("/home/bob"), "{out}");
        assert!(out.contains("iOS 27.2.1") && out.contains("iOS 18.7.12"), "{out}");
        assert!(out.contains("ffmpeg 8.0") && out.contains("com.example.wda"), "{out}");

        let clean = "✅ All good\nLoopback 127.0.0.1 and ::1\niOS 27.2.1";
        let (same, changed_clean) = redact_report(clean);
        assert!(!changed_clean);
        assert_eq!(same, clean);
    }

    #[test]
    fn redact_report_handles_punctuation_labels_and_urls() {
        let sample = "\
IP 192.168.2.10.
IPv6:fe80::abcd
Last:192.168.2.12,
URL1 https://alice:abc123@host.example.com/api?token=sample#frag
URL2 http://192.168.1.5:6969/v1?k=v
ERR Can't reach 00008130-001A2B3C4D5E6F78 at 10.20.30.40 via /Users/alice/ctl.sock";
        let (out, changed) = redact_report(sample);
        assert!(changed);
        assert!(out.contains("IP <ip>."), "{out}");
        assert!(out.contains("IPv6:<ip>"), "{out}");
        assert!(out.contains("Last:<ip>,"), "{out}");
        assert!(out.contains("URL1 https://<redacted>@host.example.com/api?<redacted>"), "{out}");
        assert!(!out.contains("alice") && !out.contains("abc123") && !out.contains("sample") && !out.contains("#frag"));
        assert!(out.contains("URL2 http://<ip>:6969/v1?<redacted>"), "{out}");
        assert!(out.contains("0000…6F78") && out.contains("<ip>") && out.contains("~/ctl.sock"), "{out}");

        let path_url = "https://host.example.com/Users/alice/devices/00008130-001A2B3C4D5E6F78/log";
        let (path_out, path_changed) = redact_report(path_url);
        assert!(path_changed, "{path_out}");
        assert_eq!(path_out, "https://host.example.com/~/devices/0000…6F78/log");
        assert!(!path_out.contains("alice") && !path_out.contains("00008130-001A2B3C4D5E6F78"));

        let win = r"Config C:\Users\alice\.config\iphone-control\env and D:/Users/bob/data";
        let (win_out, win_changed) = redact_report(win);
        assert!(win_changed);
        assert!(win_out.contains(r"~\.config\iphone-control\env"), "{win_out}");
        assert!(win_out.contains("~/data"), "{win_out}");
        assert!(!win_out.contains("alice") && !win_out.contains("bob"), "{win_out}");

        let safe_url = "http://127.0.0.1:8200/health and https://api.day.app";
        let (same, changed_safe) = redact_report(safe_url);
        assert!(!changed_safe, "{same}");
        assert_eq!(same, safe_url);
    }

    fn wifi_endpoint(udid: &str, id: u32, addr: &str) -> ictl_device::Endpoint {
        ictl_device::Endpoint {
            udid: udid.into(),
            device_id: id,
            link: ictl_device::Link::Wifi,
            network_address: Some(addr.parse().unwrap()),
        }
    }

    fn usb_endpoint(udid: &str, id: u32) -> ictl_device::Endpoint {
        ictl_device::Endpoint { udid: udid.into(), device_id: id, link: ictl_device::Link::Usb, network_address: None }
    }

    fn install_test_doctor(
        daemon: &std::sync::Arc<Daemon>,
        endpoints: Vec<ictl_device::Endpoint>,
        probe: impl Fn(
            ictl_device::Device,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ictl_device::Result<bool>> + Send>>
        + Send
        + Sync
        + 'static,
    ) {
        *daemon.test_doctor.lock().unwrap() = Some(crate::core::TestDoctorBackend {
            endpoints: std::sync::Arc::new(move || Ok(endpoints.clone())),
            wifi_connections: std::sync::Arc::new(probe),
        });
    }

    /// S1: slow non-controlled Wi-Fi endpoints are probed off-lock (allowing concurrent `Request::Status` and
    /// `inner.try_lock()` to succeed immediately), hold a temporary `Holder::probe` lease only during probing,
    /// release the lease once done, and preserve exact `wifi_udids` output ordering.
    #[tokio::test]
    async fn doctor_probes_non_controlled_wifi_off_lock_allowing_concurrent_status_and_releasing_lease() {
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        const PHONE_B: &str = "00008130-00000000000000BB";
        const PHONE_C: &str = "00008130-00000000000000CC";

        let td = crate::core::tests::test_daemon("doctor-s1-off-lock");
        let daemon = std::sync::Arc::clone(&td);
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_B.into(), PHONE_C.into()]);
        }

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started_tx)));
        let release = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

        install_test_doctor(
            &daemon,
            vec![wifi_endpoint(PHONE_B, 11, "[::1]:11"), wifi_endpoint(PHONE_C, 12, "[::1]:12")],
            move |dev| {
                let started = started.clone();
                let release = release.clone();
                Box::pin(async move {
                    if dev.udid == PHONE_B {
                        if let Some(tx) = started.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release.lock().await.take() {
                            let _ = rx.await;
                        }
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })
            },
        );

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let d_req = daemon.clone();
                let doctor_task = tokio::task::spawn_local(async move {
                    d_req
                        .handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default())
                        .await
                });

                tokio::time::timeout(Duration::from_secs(2), started_rx)
                    .await
                    .expect("PHONE_B probe should start")
                    .unwrap();

                // Device lock must be free while the slow off-lock Wi-Fi probe is running.
                assert!(
                    daemon.inner.try_lock().is_ok(),
                    "self.inner must stay unlocked during off-lock doctor Wi-Fi probes"
                );

                // Concurrent `Request::Status` must complete immediately without waiting for `PHONE_B`.
                let status = tokio::time::timeout(
                    Duration::from_millis(500),
                    daemon.handle(crate::protocol::Request::Status, Instant::now(), crate::core::CallCtx::default()),
                )
                .await
                .expect("Status must not block behind off-lock doctor Wi-Fi probe");
                assert!(matches!(status, crate::protocol::Response::Text { .. }), "{status:?}");

                // Temporary `Holder::probe` lease must be held while `PHONE_B` is actively probing.
                match crate::lease::try_claim(
                    &daemon.cfg.devices_dir(),
                    PHONE_B,
                    crate::lease::Holder::probe("observer"),
                )
                .unwrap()
                {
                    crate::lease::Claim::Held(Some(holder)) => {
                        assert!(holder.is_probe(), "off-lock doctor probe must use Holder::probe, got: {holder:?}");
                    }
                    other => panic!("expected PHONE_B probe lease to be held during probe, got {other:?}"),
                }

                let _ = release_tx.send(());
                let resp = tokio::time::timeout(Duration::from_secs(2), doctor_task).await.unwrap().unwrap();
                let crate::protocol::Response::Text { text, .. } = resp else {
                    panic!("expected doctor text response, got {resp:?}");
                };
                let pos_b = text
                    .find(&format!("✅ {PHONE_B} · Wi-Fi · TLS ✓ · EnableWifiConnections=true"))
                    .unwrap_or_else(|| panic!("missing PHONE_B success line in:\n{text}"));
                let pos_c = text
                    .find(&format!("❌ {PHONE_C} · Wi-Fi · TLS ✓ · EnableWifiConnections=false"))
                    .unwrap_or_else(|| panic!("missing PHONE_C disabled line in:\n{text}"));
                assert!(
                    pos_b < pos_c,
                    "doctor output must preserve wifi_udids order (PHONE_B before PHONE_C):\n{text}"
                );

                // Temporary probe lease must be released once probing finishes.
                assert!(
                    matches!(
                        crate::lease::try_claim(
                            &daemon.cfg.devices_dir(),
                            PHONE_B,
                            crate::lease::Holder::probe("after")
                        )
                        .unwrap(),
                        crate::lease::Claim::Got(_)
                    ),
                    "temporary probe lease must be released after doctor finishes"
                );
            })
            .await;
    }

    /// S1 cross-link lease boundary: a device controlled by this daemon over USB that also has a Wi-Fi endpoint
    /// remains on the in-lock path so `wifi_lease` exempts `g.conn.lease()` instead of self-colliding with
    /// `try_claim_async` and dropping the Wi-Fi diagnostic line.
    #[tokio::test]
    async fn doctor_keeps_usb_controlled_device_with_wifi_endpoint_on_own_lease_path() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;

        const PHONE_A: &str = "00008130-00000000000000AA";

        let td = crate::core::tests::test_daemon("doctor-s1-usb-own-lease");
        let daemon = std::sync::Arc::clone(&td);
        let usb_ep = usb_endpoint(PHONE_A, 1);
        let wifi_ep = wifi_endpoint(PHONE_A, 2, "[::1]:2");

        let crate::lease::Claim::Got(own_lease) = crate::lease::try_claim(
            &daemon.cfg.devices_dir(),
            PHONE_A,
            crate::lease::Holder::instance(daemon.cfg.instance_name()),
        )
        .unwrap() else {
            panic!("failed to claim own lease for test");
        };
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_A.into()]);
            g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&usb_ep)));
            g.conn.set_lease_for_test(Some(own_lease));
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = calls.clone();
        install_test_doctor(&daemon, vec![usb_ep, wifi_ep], move |dev| {
            let calls_cb = calls_cb.clone();
            Box::pin(async move {
                assert_eq!(dev.link(), ictl_device::Link::Wifi);
                calls_cb.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
        });

        let resp =
            daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text, .. } = resp else {
            panic!("expected doctor text response, got {resp:?}");
        };
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "USB-controlled device's Wi-Fi endpoint must be probed, not skipped"
        );
        assert!(
            text.contains(&format!("✅ {PHONE_A} · Wi-Fi · TLS ✓ · EnableWifiConnections=true")),
            "expected Wi-Fi diagnostic line for USB-controlled phone, got:\n{text}"
        );
    }

    /// S1 identity-blocking invariant: a failing `wifi_connections()` on the active Wi-Fi device triggers
    /// `maybe_block_identity`, whereas a failing off-lock probe for a non-controlled Wi-Fi device never does.
    #[tokio::test]
    async fn doctor_blocks_identity_only_for_active_wifi_device_not_off_lock_probes() {
        use std::time::Instant;

        const PHONE_A: &str = "00008130-00000000000000AA";
        const PHONE_B: &str = "00008130-00000000000000BB";

        let td = crate::core::tests::test_daemon("doctor-s1-identity-block");
        let daemon = std::sync::Arc::clone(&td);
        let wifi_a = wifi_endpoint(PHONE_A, 1, "[::1]:1");
        let wifi_b = wifi_endpoint(PHONE_B, 2, "[::1]:2");
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_A.into(), PHONE_B.into()]);
            g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&wifi_a)));
        }

        // Case 1: Active PHONE_A succeeds, non-controlled PHONE_B fails -> no extra maybe_block_identity from doctor().
        install_test_doctor(&daemon, vec![wifi_a.clone(), wifi_b.clone()], |dev| {
            Box::pin(async move {
                if dev.udid == PHONE_A {
                    Ok(true)
                } else {
                    Err(ictl_device::DeviceError::Idevice("peer unreachable".into()))
                }
            })
        });
        daemon.test_identity_checks.lock().unwrap().clear();
        let resp =
            daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text, .. } = resp else {
            panic!("expected doctor text response, got {resp:?}");
        };
        assert!(text.contains(&format!("❌ {PHONE_B} · Wi-Fi:")) && text.contains("peer unreachable"), "{text}");
        // Two entry checks in Lane::Doctor (before + after off-lock probe), zero extra check for PHONE_B failure.
        assert_eq!(
            daemon.test_identity_checks.lock().unwrap().len(),
            2,
            "off-lock probe failure must NOT call maybe_block_identity"
        );

        // Case 2: Active PHONE_A fails -> doctor() triggers one additional maybe_block_identity check.
        install_test_doctor(&daemon, vec![wifi_a, wifi_b], |dev| {
            Box::pin(async move {
                if dev.udid == PHONE_A {
                    Err(ictl_device::DeviceError::Idevice("tls identity mismatch".into()))
                } else {
                    Ok(true)
                }
            })
        });
        daemon.test_identity_checks.lock().unwrap().clear();
        let resp =
            daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text, .. } = resp else {
            panic!("expected doctor text response, got {resp:?}");
        };
        assert!(text.contains(&format!("❌ {PHONE_A} · Wi-Fi:")) && text.contains("tls identity mismatch"), "{text}");
        assert_eq!(
            daemon.test_identity_checks.lock().unwrap().len(),
            3,
            "active Wi-Fi probe failure must call maybe_block_identity"
        );
    }

    /// S1 lease contention: a non-controlled Wi-Fi device whose disk lease is already held by either a concurrent
    /// `Holder::probe` (which passes `controlled_elsewhere` and enters `doctor_probe_off_lock_wifi`, hitting
    /// `Claim::Held -> OffLockWifiProbe::Skipped`) or another controlling `Holder::instance` is skipped cleanly
    /// without invoking `wifi_connections()`.
    #[tokio::test]
    async fn doctor_skips_off_lock_wifi_device_held_by_another_instance() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;

        const PHONE_B: &str = "00008130-00000000000000BB";

        let td = crate::core::tests::test_daemon("doctor-s1-lease-held");
        let daemon = std::sync::Arc::clone(&td);
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_B.into()]);
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = calls.clone();
        install_test_doctor(&daemon, vec![wifi_endpoint(PHONE_B, 9, "[::1]:9")], move |_| {
            let calls_cb = calls_cb.clone();
            Box::pin(async move {
                calls_cb.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
        });

        // Case A: concurrent `Holder::probe` lease (`instance_name() == None` -> bypasses `controlled_elsewhere`,
        // enters `doctor_probe_off_lock_wifi`, hits `Claim::Held(_) -> OffLockWifiProbe::Skipped` and
        // `Some(OffLockWifiProbe::Skipped) => continue`).
        {
            let crate::lease::Claim::Got(_probe_lease) =
                crate::lease::try_claim(&daemon.cfg.devices_dir(), PHONE_B, crate::lease::Holder::probe("other-probe"))
                    .unwrap()
            else {
                panic!("failed to claim concurrent probe lease");
            };
            {
                let g = daemon.inner.lock().await;
                assert!(
                    daemon.controlled_elsewhere(&g, PHONE_B).is_none(),
                    "Holder::probe must pass controlled_elsewhere so off-lock try_claim_async contention is exercised"
                );
            }
            let resp =
                daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
            let crate::protocol::Response::Text { text, .. } = resp else {
                panic!("expected doctor text response, got {resp:?}");
            };
            assert_eq!(calls.load(Ordering::SeqCst), 0, "probe-held device must not call wifi_connections");
            assert!(!text.contains(PHONE_B), "probe-held device must be skipped cleanly without warnings:\n{text}");
        }

        // Case B: another controlling `Holder::instance` lease.
        {
            let crate::lease::Claim::Got(_other_lease) =
                crate::lease::try_claim(&daemon.cfg.devices_dir(), PHONE_B, crate::lease::Holder::instance("other"))
                    .unwrap()
            else {
                panic!("failed to claim external instance lease");
            };
            let resp =
                daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
            let crate::protocol::Response::Text { text, .. } = resp else {
                panic!("expected doctor text response, got {resp:?}");
            };
            assert_eq!(calls.load(Ordering::SeqCst), 0, "instance-held device must not call wifi_connections");
            assert!(!text.contains(PHONE_B), "instance-held device should be skipped cleanly:\n{text}");
        }
    }

    /// S1 generation staleness:
    /// 1) If attachment generation advances while `self.inner` is unlocked for off-lock probing, `doctor()` discards
    ///    the stale off-lock result and reports the connection-changed warning without falling back to an in-lock probe.
    /// 2) If attachment generation already advanced during `doctor_host()` (between `host.listed_gen` and Lock #1),
    ///    `doctor_off_lock_wifi_targets` skips launching stale probes altogether (`calls == 0`) and reports the warning.
    #[tokio::test]
    async fn doctor_discards_stale_off_lock_wifi_probe_when_generation_changes() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;

        const PHONE_B: &str = "00008130-00000000000000BB";

        let td = crate::core::tests::test_daemon("doctor-s1-gen-change");
        let daemon = std::sync::Arc::clone(&td);
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_B.into()]);
        }

        // Case 1: generation changes during the off-lock probe.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = calls.clone();
        let daemon_cb = daemon.clone();
        install_test_doctor(&daemon, vec![wifi_endpoint(PHONE_B, 7, "[::1]:7")], move |_| {
            let calls_cb = calls_cb.clone();
            let daemon_cb = daemon_cb.clone();
            Box::pin(async move {
                calls_cb.fetch_add(1, Ordering::SeqCst);
                daemon_cb.gate.advance_attachment_for_test();
                Ok(true)
            })
        });

        let resp =
            daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text, .. } = resp else {
            panic!("expected doctor text response, got {resp:?}");
        };
        assert_eq!(calls.load(Ordering::SeqCst), 1, "stale probe must not fall back to an in-lock probe");
        assert!(!text.contains("EnableWifiConnections=true"), "stale probe result must be discarded:\n{text}");
        assert!(
            text.contains(&format!("⚠️ {PHONE_B}")) || text.contains(&format!("⚠️ The connection for {PHONE_B}")),
            "expected connection-changed warning for {PHONE_B}:\n{text}"
        );

        // Case 2: generation already advanced during `doctor_host()` (after `host.listed_gen`, before Lock #1) ->
        // `doctor_off_lock_wifi_targets` skips stale off-lock probing altogether (`calls == 0`) and warns cleanly.
        let calls2 = Arc::new(AtomicUsize::new(0));
        let calls2_cb = calls2.clone();
        let daemon_ep = daemon.clone();
        *daemon.test_doctor.lock().unwrap() = Some(crate::core::TestDoctorBackend {
            endpoints: std::sync::Arc::new(move || {
                daemon_ep.gate.advance_attachment_for_test();
                Ok(vec![wifi_endpoint(PHONE_B, 7, "[::1]:7")])
            }),
            wifi_connections: std::sync::Arc::new(move |_| {
                let calls2_cb = calls2_cb.clone();
                Box::pin(async move {
                    calls2_cb.fetch_add(1, Ordering::SeqCst);
                    Ok(true)
                })
            }),
        });

        let resp2 =
            daemon.handle(crate::protocol::Request::Doctor, Instant::now(), crate::core::CallCtx::default()).await;
        let crate::protocol::Response::Text { text: text2, .. } = resp2 else {
            panic!("expected doctor text response, got {resp2:?}");
        };
        assert_eq!(
            calls2.load(Ordering::SeqCst),
            0,
            "stale host.listed_gen snapshot must not launch an off-lock probe"
        );
        assert!(!text2.contains("EnableWifiConnections=true"), "stale host snapshot must not be probed:\n{text2}");
        assert!(
            text2.contains(&format!("⚠️ {PHONE_B}")) || text2.contains(&format!("⚠️ The connection for {PHONE_B}")),
            "expected connection-changed warning when generation advanced during doctor_host:\n{text2}"
        );
    }

    /// S1 caller cancellation: firing `ctx.gone` during a slow off-lock Wi-Fi probe aborts and drains the probe task
    /// promptly, returns `Delivery::NotSent` + `FailureStage::Preflight`, and releases the temporary disk lease before
    /// returning.
    #[tokio::test]
    async fn doctor_cancels_slow_off_lock_wifi_probe_on_caller_disconnect_and_releases_lease() {
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        const PHONE_B: &str = "00008130-00000000000000BB";

        let td = crate::core::tests::test_daemon("doctor-s1-cancel");
        let daemon = std::sync::Arc::clone(&td);
        {
            let mut g = daemon.inner.lock().await;
            g.persisted.wifi_udids = std::collections::BTreeSet::from([PHONE_B.into()]);
        }

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started_tx)));
        install_test_doctor(&daemon, vec![wifi_endpoint(PHONE_B, 8, "[::1]:8")], move |_| {
            let started = started.clone();
            Box::pin(async move {
                if let Some(tx) = started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<ictl_device::Result<bool>>().await
            })
        });

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
                let d_req = daemon.clone();
                let doctor_task = tokio::task::spawn_local(async move {
                    d_req
                        .handle(
                            crate::protocol::Request::Doctor,
                            Instant::now(),
                            crate::core::CallCtx { gone: Some(gone_rx), ..crate::core::CallCtx::default() },
                        )
                        .await
                });

                tokio::time::timeout(Duration::from_secs(2), started_rx).await.expect("probe should start").unwrap();
                assert!(
                    matches!(
                        crate::lease::try_claim(
                            &daemon.cfg.devices_dir(),
                            PHONE_B,
                            crate::lease::Holder::probe("check")
                        )
                        .unwrap(),
                        crate::lease::Claim::Held(_)
                    ),
                    "probe lease should be held while blocked"
                );

                let _ = gone_tx.send(());
                let resp = tokio::time::timeout(Duration::from_millis(500), doctor_task)
                    .await
                    .expect("doctor must abort promptly on caller disconnect")
                    .unwrap();
                match resp {
                    crate::protocol::Response::Error { failure: Some(f), .. } => {
                        assert_eq!(f.delivery, crate::protocol::Delivery::NotSent);
                        assert_eq!(f.stage, crate::protocol::FailureStage::Preflight);
                    }
                    other => panic!("expected Preflight/NotSent error on cancellation, got {other:?}"),
                }

                assert!(
                    matches!(
                        crate::lease::try_claim(
                            &daemon.cfg.devices_dir(),
                            PHONE_B,
                            crate::lease::Holder::probe("after")
                        )
                        .unwrap(),
                        crate::lease::Claim::Got(_)
                    ),
                    "cancelled off-lock probe must drain and release its temporary lease before returning"
                );
            })
            .await;

        // Dropping `gone_tx` without sending `()` while a probe is in flight must NOT cancel doctor or panic on
        // subsequent `JoinSet` polling iterations.
        let daemon = std::sync::Arc::clone(&td);
        let (started2_tx, started2_rx) = tokio::sync::oneshot::channel();
        let (release2_tx, release2_rx) = tokio::sync::oneshot::channel();
        let started2 = Arc::new(Mutex::new(Some(started2_tx)));
        let release2 = Arc::new(tokio::sync::Mutex::new(Some(release2_rx)));
        install_test_doctor(&daemon, vec![wifi_endpoint(PHONE_B, 8, "[::1]:8")], move |_| {
            let started2 = started2.clone();
            let release2 = release2.clone();
            Box::pin(async move {
                if let Some(tx) = started2.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release2.lock().await.take() {
                    let _ = rx.await;
                }
                Ok(true)
            })
        });
        let local2 = tokio::task::LocalSet::new();
        local2
            .run_until(async move {
                let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
                let d_req = daemon.clone();
                let task = tokio::task::spawn_local(async move {
                    d_req
                        .handle(
                            crate::protocol::Request::Doctor,
                            Instant::now(),
                            crate::core::CallCtx { gone: Some(gone_rx), ..crate::core::CallCtx::default() },
                        )
                        .await
                });
                tokio::time::timeout(Duration::from_secs(2), started2_rx).await.unwrap().unwrap();
                drop(gone_tx);
                tokio::task::yield_now().await;
                let _ = release2_tx.send(());
                let resp = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
                let crate::protocol::Response::Text { text, .. } = resp else {
                    panic!("dropped gone_tx must not cancel doctor, got {resp:?}");
                };
                assert!(text.contains(&format!("✅ {PHONE_B} · Wi-Fi · TLS ✓ · EnableWifiConnections=true")), "{text}");
            })
            .await;
    }
}
