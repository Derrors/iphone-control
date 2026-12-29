//! `iphone-control doctor`：逐层诊断，每项失败都给出修复办法。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::core::{Daemon, DeviceProfile, Inner, Route};
use crate::machine::DeviceState;
use crate::protocol::{DoctorCheck, DoctorDevice, DoctorReport, DoctorSection, DoctorSeverity};

pub use ictl_ui::redact::redact_report;

fn check(id: &str, severity: DoctorSeverity, message: impl Into<String>) -> DoctorCheck {
    DoctorCheck { id: id.into(), severity, message: message.into(), hints: Vec::new() }
}

fn check_hints(id: &str, severity: DoctorSeverity, message: impl Into<String>, hints: Vec<String>) -> DoctorCheck {
    DoctorCheck { id: id.into(), severity, message: message.into(), hints }
}

/// Converts a single legacy formatted check string (with optional emoji prefix and `\n     → ` hint lines) into a
/// structured [`DoctorCheck`], preserving non-arrow indented continuation lines inside `message`.
fn check_from_line(id: &str, raw: String) -> DoctorCheck {
    let mut parts = raw.split("\n     → ");
    let head = parts.next().unwrap_or_default();
    let hints: Vec<String> = parts.map(ToOwned::to_owned).collect();
    let (severity, msg) = if let Some(rest) = head.strip_prefix("✅ ") {
        (DoctorSeverity::Ok, rest)
    } else if let Some(rest) = head.strip_prefix("❌ ") {
        (DoctorSeverity::Fail, rest)
    } else if let Some(rest) = head.strip_prefix("⚠️") {
        (DoctorSeverity::Warn, rest.trim_start())
    } else if let Some(rest) = head.strip_prefix("ℹ️") {
        (DoctorSeverity::Info, rest.trim_start())
    } else {
        (DoctorSeverity::Note, head)
    };
    check_hints(id, severity, msg, hints)
}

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

    fn doctor_device(&self, g: &Inner, native: bool) -> Option<DoctorDevice> {
        let d = g.conn.device()?;
        let info = g.conn.info.clone().unwrap_or_default();
        Some(DoctorDevice {
            udid: d.udid.clone(),
            product_type: info.product_type,
            ios_version: info.product_version,
            link: Some(match d.link() {
                ictl_device::Link::Usb => "usb".into(),
                ictl_device::Link::Wifi => "wifi".into(),
            }),
            state: self.state_describe(g),
            native,
        })
    }

    fn finish_report(&self, g: &Inner, native: bool, sections: Vec<DoctorSection>, reconnecting: bool) -> DoctorReport {
        let summary = DoctorReport::compute_summary(&sections, reconnecting);
        DoctorReport {
            schema_version: DoctorReport::SCHEMA_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            instance: self.cfg.instance.clone(),
            device: self.doctor_device(g, native),
            sections,
            summary,
            redacted: false,
        }
    }

    pub(crate) async fn doctor(
        &self,
        g: &mut Inner,
        host: DoctorHost,
        off_lock_probes: Option<&DoctorWifiProbes>,
    ) -> DoctorReport {
        let native = self.native(g);
        let mut sections: Vec<DoctorSection> = Vec::new();
        let mut conn = DoctorSection {
            id: "connection".into(),
            title: ictl_l10n::tr!("设备连接", "Device connection").into(),
            reference_only: false,
            checks: Vec::new(),
        };

        match &host.usbmuxd {
            // nothing on USB: Linux's usbmuxd has exited after the last phone. A phone on USB without it is the error below
            Ok(_) if !host.usbmuxd_up && host.usb != Some(true) => conn.checks.push(check(
                "usbmuxd",
                DoctorSeverity::Info,
                ictl_l10n::tr!(
                    "usbmuxd 没在运行（Linux 上拔掉最后一台手机后它会退出），不影响经 Wi-Fi 控制",
                    "usbmuxd isn't running (on Linux it exits once the last phone is unplugged); control over Wi-Fi is unaffected"
                ),
            )),
            Ok(_) if host.usbmuxd_up => conn.checks.push(check(
                "usbmuxd",
                DoctorSeverity::Ok,
                ictl_l10n::tr!("usbmuxd 在运行", "usbmuxd is running"),
            )),
            Ok(_) => conn.checks.push(check_hints(
                "usbmuxd",
                DoctorSeverity::Fail,
                ictl_l10n::tr!("USB 上接着手机，但 usbmuxd 没在运行", "A phone is on USB but usbmuxd isn't running"),
                vec![
                    ictl_l10n::tr!(
                        "用的是系统的 usbmuxd 服务（插上手机时由 udev 拉起）：确认已安装 usbmuxd，重新插一次手机",
                        "using the system usbmuxd service (udev starts it when the phone is plugged in): make sure usbmuxd is installed and plug the phone in again"
                    )
                    .into(),
                ],
            )),
            Err(e) => conn.checks.push(check_hints(
                "usbmuxd",
                DoctorSeverity::Fail,
                ictl_l10n::trf!("连不上 usbmuxd：{e}", "Can't reach usbmuxd: {e}"),
                vec![
                    if cfg!(target_os = "macos") {
                        ictl_l10n::tr!("macOS 自带 usbmuxd，应一直在运行：sudo launchctl kickstart -k system/com.apple.usbmuxd", "macOS ships usbmuxd and it should always be running: sudo launchctl kickstart -k system/com.apple.usbmuxd")
                    } else if cfg!(windows) {
                        ictl_l10n::tr!("Windows 上由「Apple 设备」应用（Microsoft Store）或 iTunes 提供：打开它并插好手机", "on Windows the Apple Devices app (Microsoft Store) or iTunes provides it: open it and plug the phone in")
                    } else {
                        ictl_l10n::tr!("用的是系统的 usbmuxd 服务（插上手机时由 udev 拉起）：确认已安装 usbmuxd、手机已插好", "using the system usbmuxd service (udev starts it when the phone is plugged in): make sure usbmuxd is installed and the phone is plugged in")
                    }
                    .into(),
                ],
            )),
        }
        // 判断不了（不是 Linux/macOS）就不报，免得误报「没有设备」
        match host.usb {
            Some(true) => conn.checks.push(check(
                "usb_device",
                DoctorSeverity::Ok,
                ictl_l10n::tr!("USB 上有 iPhone/iPad", "An iPhone/iPad is on USB"),
            )),
            Some(false) if g.conn.device().is_some_and(|d| d.link() == ictl_device::Link::Wifi) => {
                conn.checks.push(check(
                    "usb_device",
                    DoctorSeverity::Note,
                    ictl_l10n::tr!("当前通过 Wi-Fi 连接", "Connected over Wi-Fi"),
                ));
            }
            Some(false) => conn.checks.push(check_hints(
                "usb_device",
                DoctorSeverity::Fail,
                ictl_l10n::tr!("USB 上没有 iPhone/iPad", "No iPhone/iPad on USB"),
                vec![
                    ictl_l10n::tr!(
                        "插好数据线;用 USB-C 转接头的话换一根试试",
                        "check the data cable; if you use a USB-C adapter, try another cable"
                    )
                    .into(),
                ],
            )),
            None => {}
        }
        if let Ok(eps) = &host.usbmuxd {
            for udid in g.persisted.wifi_udids.clone() {
                if self.wifi_scope(&udid).is_err() || self.controlled_elsewhere(g, &udid).is_some() {
                    continue;
                }
                if g.persisted.wifi_is_blocked(&udid) {
                    conn.checks.push(check(
                        "wifi_device",
                        DoctorSeverity::Fail,
                        format!("{udid}: {}", crate::wifi::identity_message()),
                    ));
                    continue;
                }
                let network =
                    eps.iter().find(|e| e.udid.eq_ignore_ascii_case(&udid) && e.link == ictl_device::Link::Wifi);
                let discovery = self.discovery();
                let found = discovery.as_ref().and_then(|d| d.report(&udid));
                if network.is_none() && self.cfg.own_wifi_discovery {
                    conn.checks.push(check_from_line("wifi_device", discovery_line(&udid, found.as_ref())));
                } else if network.is_none() {
                    conn.checks.push(check(
                        "wifi_device",
                        DoctorSeverity::Warn,
                        ictl_l10n::trf!(
                            "{udid}：usbmuxd 没列出 Wi-Fi 端点。唤醒手机，确认手机和主机在同一子网且允许互访。企业或访客 Wi-Fi 可能隔离设备。",
                            "{udid}: no Wi-Fi endpoint in usbmuxd. Wake the phone and check that it shares a subnet with the host and that devices can reach each other. Corporate or guest Wi-Fi may isolate devices."
                        ),
                    ));
                    if cfg!(target_os = "macos") {
                        let hints = still_missing_hint(true)
                            .split('\n')
                            .map(|l| l.strip_prefix("     → ").unwrap_or(l).to_owned())
                            .collect();
                        conn.checks.push(check_hints(
                            "wifi_device",
                            DoctorSeverity::Note,
                            crate::wifi::finder_hint(),
                            hints,
                        ));
                    } else {
                        conn.checks.push(check("wifi_device", DoctorSeverity::Note, still_missing_hint(false)));
                    }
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
                                conn.checks.push(check(
                                    "wifi_device",
                                    DoctorSeverity::Warn,
                                    ictl_l10n::trf!(
                                        "{udid} 的连接在诊断期间变化，请重新运行 doctor",
                                        "The connection for {udid} changed during diagnostics. Run doctor again."
                                    ),
                                ));
                                continue;
                            }
                            None if self.gate.generation() == host.listed_gen => self.device_from_endpoint(ep),
                            None => {
                                conn.checks.push(check(
                                    "wifi_device",
                                    DoctorSeverity::Warn,
                                    ictl_l10n::trf!(
                                        "{udid} 的连接在诊断期间变化，请重新运行 doctor",
                                        "The connection for {udid} changed during diagnostics. Run doctor again."
                                    ),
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
                                conn.checks.push(check(
                                    "wifi_device",
                                    DoctorSeverity::Warn,
                                    ictl_l10n::trf!(
                                        "{udid} 的连接在诊断期间变化，请重新运行 doctor",
                                        "The connection for {udid} changed during diagnostics. Run doctor again."
                                    ),
                                ));
                                continue;
                            }
                        }
                    };
                    match probe_result {
                        Ok(enabled) => conn.checks.push(check(
                            "wifi_device",
                            if enabled { DoctorSeverity::Ok } else { DoctorSeverity::Fail },
                            format!("{udid} · {link} · TLS ✓ · EnableWifiConnections={enabled}"),
                        )),
                        Err(e) => {
                            conn.checks.push(check(
                                "wifi_device",
                                DoctorSeverity::Fail,
                                format!("{udid} · {link}: {e}"),
                            ));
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
                        let (sev, msg) = match (active, own) {
                            (true, false) => (
                                DoctorSeverity::Ok,
                                ictl_l10n::tr!(
                                    "无线控制会话仍在线（保活由 usbmuxd 管理）",
                                    "Wireless control session remains online (heartbeat managed by usbmuxd)"
                                ),
                            ),
                            (false, false) => (
                                DoctorSeverity::Note,
                                ictl_l10n::tr!(
                                    "保活由 usbmuxd 管理；持续连接尚未验证",
                                    "Heartbeat managed by usbmuxd; sustained connectivity not yet verified"
                                ),
                            ),
                            (true, true) => (
                                DoctorSeverity::Ok,
                                ictl_l10n::tr!(
                                    "无线控制会话仍在线（保活由守护进程管理）",
                                    "Wireless control session remains online (heartbeat held by the daemon)"
                                ),
                            ),
                            (false, true) => (
                                DoctorSeverity::Note,
                                ictl_l10n::tr!(
                                    "保活由守护进程管理；持续连接尚未验证",
                                    "Heartbeat held by the daemon; sustained connectivity not yet verified"
                                ),
                            ),
                        };
                        conn.checks.push(check("wifi_heartbeat", sev, msg));
                    }
                }
            }
        }
        if g.conn.missing.is_some() && g.waiting() {
            conn.checks.push(check(
                "reconnecting",
                DoctorSeverity::Note,
                ictl_l10n::tr!("正在等待手机重新连接", "Waiting for the phone to reconnect"),
            ));
            sections.push(conn);
            return self.finish_report(g, native, sections, true);
        }
        match (g.conn.device(), &g.conn.info) {
            (Some(d), info) => {
                let i = info.clone().unwrap_or_default();
                conn.checks.push(check(
                    "device_connection",
                    DoctorSeverity::Ok,
                    ictl_l10n::trf!(
                        "已连接 {} {} iOS {}",
                        "Connected {} {} iOS {}",
                        d.udid,
                        i.product_type,
                        i.product_version
                    ),
                ));
                let major = i.major_version();
                if major > 0 && major < 17 {
                    conn.checks.push(check(
                        "ios_version",
                        DoctorSeverity::Warn,
                        ictl_l10n::tr!("iOS 低于 17  未在此版本测试过", "iOS below 17  not tested on this version"),
                    ));
                } else if major > 0 && major < 27 {
                    conn.checks.push(check(
                        "ios_version",
                        DoctorSeverity::Warn,
                        ictl_l10n::tr!(
                            "iOS 低于 27  HID 后备路线(免签名截图/点击)不可用,只能走 WDA",
                            "iOS below 27  no HID fallback (screenshots/taps without signing), WDA only"
                        ),
                    ));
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
                conn.checks.push(check_hints(
                    "device_connection",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!("选定的设备 {p} 没连接", "The selected device {p} is not connected"),
                    vec![ictl_l10n::trf!("接上它{how}", "plug it in{how}")],
                ));
            }
            (None, _) => {
                let hint = if cfg!(target_os = "macos") {
                    ictl_l10n::tr!(
                        "重新插拔数据线;仍不行就 sudo launchctl kickstart -k system/com.apple.usbmuxd",
                        "replug the cable; if that doesn't help, sudo launchctl kickstart -k system/com.apple.usbmuxd"
                    )
                } else if cfg!(windows) {
                    ictl_l10n::tr!(
                        "重新插拔数据线;仍不行就关掉再打开「Apple 设备」应用",
                        "replug the cable; if that doesn't help, close the Apple Devices app and open it again"
                    )
                } else {
                    ictl_l10n::tr!(
                        "重新插拔数据线;仍不行就 sudo systemctl restart usbmuxd",
                        "replug the cable; if that doesn't help, sudo systemctl restart usbmuxd"
                    )
                };
                conn.checks.push(check_hints(
                    "device_connection",
                    DoctorSeverity::Fail,
                    ictl_l10n::tr!("守护进程看不到手机", "The daemon can't see the phone"),
                    vec![hint.into()],
                ));
            }
        }
        conn.checks.push(check(
            "device_state",
            DoctorSeverity::Note,
            ictl_l10n::trf!("   状态：{}", "   State: {}", self.state_describe(g)),
        ));
        if let Some(l) = self.devices_line(g) {
            conn.checks.push(check("other_devices", DoctorSeverity::Note, format!("   {l}")));
        }
        sections.push(conn);

        // 原生控制（iOS 27 起）不用 WDA：签名的事照样列出来（WDA 暂时还装着、照常重签），但不算问题
        sections.push(self.doctor_signing_section(g, &host, native).await);

        if native {
            let mut sec = DoctorSection {
                id: "native".into(),
                title: ictl_l10n::tr!("原生控制", "Native control").into(),
                reference_only: false,
                checks: Vec::new(),
            };
            match Box::pin(self.ax_read(g, self.ax_wait())).await {
                Ok(_) => sec.checks.push(check(
                    "native_ax",
                    DoctorSeverity::Ok,
                    ictl_l10n::tr!(
                        "无障碍服务可用（读界面、按名字点击不用 WDA；触摸、按键经 HID）",
                        "Accessibility service available (reading the screen and tapping by text without WDA; touches and keys through HID)"
                    ),
                )),
                Err(e) => sec.checks.push(check_hints(
                    "native_ax",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!("读不了界面：{e}", "Can't read the screen: {e}"),
                    vec![
                        ictl_l10n::tr!(
                            "等守护进程准备好(状态见上);一直不行就设 ICTL_IOS_BACKEND=wda 改回 WDA",
                            "wait for the daemon to get the phone ready (state above); if it never does, set ICTL_IOS_BACKEND=wda to go back to WDA"
                        )
                        .into(),
                    ],
                )),
            }
            sections.push(sec);
        } else {
            let mut sec =
                DoctorSection { id: "wda".into(), title: "WDA".into(), reference_only: false, checks: Vec::new() };
            match self.route(g) {
                Route::Wda { client: w, .. } if w.ready().await.unwrap_or(false) => {
                    sec.checks.push(check("wda_ready", DoctorSeverity::Ok, ictl_l10n::tr!("WDA 就绪", "WDA ready")))
                }
                Route::Wda { .. } | Route::Native | Route::Hid | Route::Unavailable => sec.checks.push(check(
                    "wda_ready",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!("WDA 不可用：{}", "WDA unavailable: {}", self.state_describe(g)),
                )),
            }
            sections.push(sec);
        }

        if let Some(inst) = self.instance_section() {
            sections.push(inst);
        }

        let mut extras = DoctorSection {
            id: "extras".into(),
            title: ictl_l10n::tr!("附加功能", "Extras").into(),
            reference_only: false,
            checks: Vec::new(),
        };
        if self.cfg.notify.any() {
            extras.checks.push(check(
                "notifications",
                DoctorSeverity::Ok,
                ictl_l10n::tr!("通知已配置", "Notifications configured"),
            ));
        } else {
            extras.checks.push(check(
                "notifications",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "没有配置通知  重签失败、手机离线、需要输密码时不会提醒你",
                    "No notifications configured  you won't be alerted when re-signing fails, the phone goes offline or a passcode is needed"
                ),
            ));
        }
        let unlock = self.unlock_cfg(g.conn.device().map(|d| d.udid.as_str()));
        if self.cfg.legacy_passcode_file().is_file() {
            extras.checks.push(check(
                "legacy_passcode",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "旧版锁屏密码还没有绑定设备。请确认目标设备的 UDID，再运行 iphone-control passcode set --device <UDID>",
                    "The legacy passcode is still unassigned. Confirm the intended device's UDID and run iphone-control passcode set --device <UDID>."
                ),
            ));
        }
        if unlock.disabled_by_failure() {
            extras.checks.push(check_hints(
                "auto_unlock",
                DoctorSeverity::Fail,
                ictl_l10n::tr!(
                    "自动解锁已停用(之前输错过或输入中途出错)",
                    "Auto-unlock is disabled (a wrong passcode or an error while entering it)"
                ),
                vec![
                    ictl_l10n::tr!(
                        "核对密码后 iphone-control unlock-reset",
                        "check the passcode, then iphone-control unlock-reset"
                    )
                    .into(),
                ],
            ));
        } else if unlock.enabled() {
            extras.checks.push(check(
                "auto_unlock",
                DoctorSeverity::Ok,
                ictl_l10n::tr!("自动解锁已启用(这台设备)", "Auto-unlock enabled (this device)"),
            ));
        } else if g.conn.device().is_some() {
            extras.checks.push(check(
                "auto_unlock",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "这台设备没设自动解锁密码  锁屏时需要人工解锁(可选:iphone-control passcode set)",
                    "No auto-unlock passcode for this device  unlock it by hand when locked (optional: iphone-control passcode set)"
                ),
            ));
        } else {
            extras.checks.push(check(
                "auto_unlock",
                DoctorSeverity::Warn,
                ictl_l10n::tr!("没接设备,看不了自动解锁", "No device connected, can't check auto-unlock"),
            ));
        }
        let store = self.cfg.unlock_disabled();
        if store.legacy() {
            extras.checks.push(check(
                "auto_unlock",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "旧版本停用过自动解锁、没记是哪台设备:还没解除的设备都停用着,逐台核对密码后各运行一次 unlock-reset(别的设备加 --device)",
                    "An older version disabled auto-unlock without saying for which device: every device not yet re-enabled stays disabled; check each one's passcode and run unlock-reset for each (--device for another one)"
                ),
            ));
        } else if !store.settled() {
            extras.checks.push(check(
                "auto_unlock",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "自动解锁的停用记录没整理好(上次中断或数据目录不可写),所有设备暂时停用;看 daemon.log,修好后重启守护进程",
                    "The auto-unlock disabled records aren't in order (cut short last time, or the data directory isn't writable), so every device is disabled for now; see daemon.log and restart the daemon once fixed"
                ),
            ));
        }
        extras.checks.push(check_from_line("viewer_picture", host.picture));
        for notice in format_removed_env_notices(&host.removed_env) {
            extras.checks.push(check_from_line("removed_env", notice));
        }
        sections.push(extras);

        self.finish_report(g, native, sections, false)
    }
}

impl Daemon {
    /// Builds the "Apple ID and signing" section of [`DoctorReport`].
    ///
    /// In native mode (`native == true`), skips `refresh_device_profile` (a 0.3–1.0 s `misagent` TLS round-trip held
    /// under `inner` lock) and the device-side provisioning-profile / WDA-certificate-ownership lines that depend on
    /// it, while keeping host-side Apple ID login, Anisette, WDA signed status, `own_cert`, and `last_resign_text()`
    /// as reference for dual-device users.
    async fn doctor_signing_section(&self, g: &mut Inner, host: &DoctorHost, native: bool) -> DoctorSection {
        let mut sec = DoctorSection {
            id: "signing".into(),
            title: if native {
                ictl_l10n::tr!(
                    "Apple ID 与签名(原生控制用不到,仅供参考)",
                    "Apple ID and signing (not needed for native control, for reference)"
                )
            } else {
                ictl_l10n::tr!("Apple ID 与签名", "Apple ID and signing")
            }
            .into(),
            reference_only: native,
            checks: Vec::new(),
        };
        match host.signed_in {
            true => sec.checks.push(check(
                "apple_id",
                DoctorSeverity::Ok,
                ictl_l10n::tr!("已登录 Apple ID", "Signed in to an Apple ID"),
            )),
            false => sec.checks.push(check_hints(
                "apple_id",
                DoctorSeverity::Fail,
                ictl_l10n::tr!("没有登录 Apple ID", "Not signed in to an Apple ID"),
                vec!["iphone-control login".into()],
            )),
        }
        if host.signed_in {
            use ictl_sign::account::OriginCheck;
            match &host.anisette {
                Ok(OriginCheck::Fresh | OriginCheck::Known) => {}
                Ok(OriginCheck::Unknown) => sec.checks.push(check_hints(
                    "anisette",
                    DoctorSeverity::Warn,
                    ictl_l10n::tr!(
                        "Anisette 状态是旧版本生成的，没记是用哪个地址生成的（单实例照旧能用；要加命名实例时先处理）",
                        "The anisette state was made by an older version, without recording with which address (fine for a single instance; deal with it before adding a named instance)"
                    ),
                    vec![
                        ictl_l10n::tr!(
                            "iphone-control login --reprovision-anisette（确知就是现在的地址：--confirm-anisette-origin）",
                            "iphone-control login --reprovision-anisette (or --confirm-anisette-origin if you know it was the current address)"
                        )
                        .into(),
                    ],
                )),
                Ok(OriginCheck::Mismatch { recorded, configured }) => sec.checks.push(check_hints(
                    "anisette",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!(
                        "Anisette 状态是用 {recorded} 生成的，现在配置的是 {configured}：会话检查和签名都不会用它",
                        "The anisette state was made with {recorded}, but {configured} is configured: session checks and signing won't use it"
                    ),
                    vec![
                        ictl_l10n::tr!(
                            "改回原来的地址，或 iphone-control login --reprovision-anisette",
                            "set the old address again, or iphone-control login --reprovision-anisette"
                        )
                        .into(),
                    ],
                )),
                Err(e) => sec.checks.push(check(
                    "anisette",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!("读不了 Anisette 状态：{e}", "Can't read the anisette state: {e}"),
                )),
            }
        }
        match &g.persisted.wda_bundle {
            Some(b) => {
                sec.checks.push(check(
                    "wda_signed",
                    DoctorSeverity::Ok,
                    ictl_l10n::trf!("WDA 已签名 {b}", "WDA signed {b}"),
                ));
                if !native {
                    // 接着手机时看手机上装的那份：最近一次签名可能是给别的手机签的
                    if g.conn.device().is_some() {
                        self.refresh_device_profile(g).await;
                    }
                    let whose = match &g.dev.device_profile {
                        DeviceProfile::Expires(_) => {
                            ictl_l10n::tr!("这台手机上的描述文件", "The provisioning profile on this phone")
                        }
                        DeviceProfile::Unknown(e) => {
                            sec.checks.push(check(
                                "provisioning_profile",
                                DoctorSeverity::Warn,
                                ictl_l10n::trf!(
                                    "读不到手机上的描述文件({e}),下面按上次签名的记录",
                                    "Can't read the provisioning profiles on the phone ({e}), going by the last signing record"
                                ),
                            ));
                            ictl_l10n::tr!("描述文件", "The provisioning profile")
                        }
                        _ => ictl_l10n::tr!("描述文件", "The provisioning profile"),
                    };
                    match g.dev.device_profile.left_with_fallback(g.persisted.profile_expires) {
                        _ if g.dev.device_profile == DeviceProfile::Missing => sec.checks.push(check_hints(
                            "provisioning_profile",
                            DoctorSeverity::Fail,
                            ictl_l10n::tr!(
                                "这台手机上没有装当前 Apple ID 签的 WDA",
                                "No WDA signed by the current Apple ID on this phone"
                            ),
                            vec![
                                ictl_l10n::tr!(
                                    "iphone-control setup(会把这台手机注册到 Apple ID 并装上 WDA)",
                                    "iphone-control setup (registers this phone with the Apple ID and installs WDA)"
                                )
                                .into(),
                            ],
                        )),
                        Some(left) if left.is_zero() => sec.checks.push(check_hints(
                            "provisioning_profile",
                            DoctorSeverity::Fail,
                            ictl_l10n::trf!("{whose}已过期", "{whose} has expired"),
                            vec!["iphone-control resign --force".into()],
                        )),
                        Some(left) if left < Duration::from_secs(48 * 3600) => sec.checks.push(check(
                            "provisioning_profile",
                            DoctorSeverity::Warn,
                            ictl_l10n::trf!(
                                "{whose}只剩 {} 小时  守护进程会自动重签",
                                "{whose} has only {} hours left  the daemon re-signs automatically",
                                left.as_secs() / 3600
                            ),
                        )),
                        Some(left) => sec.checks.push(check(
                            "provisioning_profile",
                            DoctorSeverity::Ok,
                            ictl_l10n::trf!(
                                "{whose}有效  还剩 {} 天",
                                "{whose} is valid  {} days left",
                                left.as_secs() / 86400
                            ),
                        )),
                        None => sec.checks.push(check(
                            "provisioning_profile",
                            DoctorSeverity::Warn,
                            ictl_l10n::tr!(
                                "不知道描述文件什么时候到期",
                                "Unknown when the provisioning profile expires"
                            ),
                        )),
                    }
                    // 描述文件有效不代表能启动：签 WDA 的证书一被吊销（同一个 Apple ID 在别处新建证书、满了吊销旧的），
                    // 每台设备上用它签的 WDA 都起不来
                    match (g.conn.device().is_some(), g.dev.foreign_wda) {
                        (true, Some(true)) if g.conn.state == DeviceState::Ready => sec.checks.push(check(
                            "wda_cert",
                            DoctorSeverity::Warn,
                            ictl_l10n::tr!(
                                "这台设备上的 WDA 不是本机的签名证书签的(别的机器或旧的数据目录签的)  现在能用;签它的证书一被吊销就起不来,那时守护进程会自动重签",
                                "The WDA on this device wasn't signed with this machine's certificate (another machine or an old data directory signed it)  works now; once that certificate is revoked it won't start, and the daemon re-signs it then"
                            ),
                        )),
                        (true, Some(true)) => sec.checks.push(check_hints(
                            "wda_cert",
                            DoctorSeverity::Fail,
                            ictl_l10n::tr!(
                                "这台设备上的 WDA 不是本机的签名证书签的(别的机器或旧的数据目录签的,签它的证书多半已被吊销)",
                                "The WDA on this device wasn't signed with this machine's certificate (another machine or an old data directory signed it, and that certificate was most likely revoked)"
                            ),
                            vec!["iphone-control sign".into()],
                        )),
                        (true, Some(false)) => sec.checks.push(check(
                            "wda_cert",
                            DoctorSeverity::Ok,
                            ictl_l10n::tr!(
                                "这台设备上的 WDA 是本机的签名证书签的",
                                "The WDA on this device was signed with this machine's certificate"
                            ),
                        )),
                        _ => {}
                    }
                }
                match g.upkeep.own_cert {
                    Some((at, true)) => sec.checks.push(check(
                        "own_cert",
                        DoctorSeverity::Ok,
                        ictl_l10n::trf!(
                            "本机的签名证书还在 Apple ID 的团队里  {}前查过",
                            "This machine's signing certificate is still in the Apple ID's team  checked {} ago",
                            ago(at.elapsed())
                        ),
                    )),
                    Some((at, false)) => sec.checks.push(check_hints(
                        "own_cert",
                        DoctorSeverity::Fail,
                        ictl_l10n::trf!(
                            "本机的签名证书已不在 Apple ID 的团队里({}前查的):别处新建证书时把它吊销了,用它签的 WDA 都起不来",
                            "This machine's signing certificate is no longer in the Apple ID's team (checked {} ago): it was revoked when a certificate was created elsewhere, so WDA signed with it won't start",
                            ago(at.elapsed())
                        ),
                        vec![
                            ictl_l10n::tr!(
                                "iphone-control sign(新建证书并重签这台;其他设备切过去时会自动重签)",
                                "iphone-control sign (creates a new certificate and re-signs this device; other devices are re-signed automatically when you switch to them)"
                            )
                            .into(),
                        ],
                    )),
                    // 守护进程启动约 90 秒后的会话检查才第一次查
                    None => {}
                }
            }
            None => sec.checks.push(check_hints(
                "wda_signed",
                DoctorSeverity::Fail,
                ictl_l10n::tr!("WDA 还没签名安装", "WDA not signed and installed yet"),
                vec!["iphone-control sign".into()],
            )),
        }
        if let Some(r) = g.persisted.last_resign_text() {
            sec.checks.push(check(
                "last_resign",
                DoctorSeverity::Note,
                ictl_l10n::trf!("   上次重签：{r}", "   Last re-sign: {r}"),
            ));
        }
        sec
    }

    #[cfg(test)]
    async fn doctor_signing_lines(&self, g: &mut Inner, host: &DoctorHost, native: bool) -> (Vec<String>, u32) {
        let sec = self.doctor_signing_section(g, host, native).await;
        let fails = sec.checks.iter().filter(|c| c.severity == DoctorSeverity::Fail).count() as u32;
        let report = DoctorReport {
            schema_version: DoctorReport::SCHEMA_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            instance: None,
            device: None,
            sections: vec![sec],
            summary: crate::protocol::DoctorSummary {
                ok: fails == 0,
                failures: fails,
                warnings: 0,
                reconnecting: true,
            },
            redacted: false,
        };
        (report.render_text().lines().map(ToOwned::to_owned).collect(), fails)
    }

    /// The instances' part (docs/dev/multi-instance-plan.md 5.5), only when there are named ones: the output of a
    /// lone default instance stays as it was
    fn instance_section(&self) -> Option<DoctorSection> {
        let mut sec = DoctorSection {
            id: "instances".into(),
            title: ictl_l10n::tr!("实例", "Instances").into(),
            reference_only: false,
            checks: Vec::new(),
        };
        let registry = self.cfg.registry_dir();
        let scan: crate::registry::FreshScan = match self.registry.fresh_scan(&registry) {
            Ok(s) => s,
            Err(e) => {
                sec.checks.push(check(
                    "instance_registry",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!(
                        "读不了实例登记（{}）：{e}",
                        "The instance registry can't be read ({}): {e}",
                        registry.display()
                    ),
                ));
                return Some(sec);
            }
        };
        if !scan.any() && self.cfg.instance.is_none() {
            return None;
        }
        let names: Vec<&str> = scan.registered.iter().map(|r| r.name.as_str()).collect();
        sec.checks.push(check(
            "instance_registry",
            DoctorSeverity::Ok,
            ictl_l10n::trf!(
                "这是实例 {}；登记的命名实例：{}",
                "This is the instance {}; named instances registered: {}",
                self.cfg.instance_name(),
                if names.is_empty() { "-".into() } else { names.join(", ") }
            ),
        ));
        let mut seen_udid: Vec<(String, &str)> = Vec::new();
        let mut seen_port: Vec<(u16, &str)> = Vec::new();
        for r in &scan.registered {
            let u = r.managed.udid.to_ascii_uppercase();
            if let Some((_, other)) = seen_udid.iter().find(|(x, _)| *x == u) {
                sec.checks.push(check(
                    "instance_conflict",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!(
                        "实例 {} 和 {other} 登记了同一台设备 {u}",
                        "The instances {} and {other} have the same device {u}",
                        r.name
                    ),
                ));
            }
            if let Some((_, other)) = seen_port.iter().find(|(p, _)| *p == r.managed.port) {
                sec.checks.push(check(
                    "instance_conflict",
                    DoctorSeverity::Fail,
                    ictl_l10n::trf!(
                        "实例 {} 和 {other} 登记了同一个端口 {}",
                        "The instances {} and {other} have the same port {}",
                        r.name,
                        r.managed.port
                    ),
                ));
            }
            seen_udid.push((u, &r.name));
            seen_port.push((r.managed.port, &r.name));
        }
        if self.cfg.instance.is_none()
            && let Some(u) = &self.cfg.udid
            && let Some(by) = scan.reserved_by(u)
        {
            sec.checks.push(check_hints(
                "instance_conflict",
                DoctorSeverity::Fail,
                ictl_l10n::trf!(
                    "共用设置里的 IPHONE_UDID={u} 是实例 {by} 的设备",
                    "IPHONE_UDID={u} in the shared settings is the instance {by}'s device"
                ),
                vec![
                    ictl_l10n::tr!(
                        "从 ~/.config/iphone-control/env 删掉它，用 iphone-control select 给默认实例选另一台",
                        "remove it from ~/.config/iphone-control/env and select another device for the default instance with iphone-control select"
                    )
                    .into(),
                ],
            ));
        }
        for p in &scan.pending {
            sec.checks.push(check_hints(
                "instance_conflict",
                DoctorSeverity::Warn,
                ictl_l10n::trf!("实例 {} 的添加没做完", "Adding the instance {} didn't finish", p.name),
                vec![ictl_l10n::trf!(
                    "iphone-control instance add --resume {} 继续，或 instance remove {} 清掉",
                    "continue with iphone-control instance add --resume {}, or clear it with instance remove {}",
                    p.name,
                    p.name
                )],
            ));
        }
        for (udid, r) in crate::adopt::all(&self.cfg.adopt_dir()) {
            if r.cleanup_pending {
                sec.checks.push(check(
                    "detached_wda",
                    DoctorSeverity::Warn,
                    ictl_l10n::trf!(
                        "{udid} 上的后台 WDA（进程 {}）该结束而没结束：下一个控制这台的实例会结束它",
                        "The background WDA on {udid} (pid {}) was to be ended and wasn't: the next instance to control the device ends it",
                        r.pid
                    ),
                ));
            }
        }
        if self.cfg.unlock_disabled().legacy() {
            sec.checks.push(check_hints(
                "legacy_unlock_disabled",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "有旧版本的自动解锁停用记录，不知道是哪台：所有设备都停用",
                    "There is an older version's auto-unlock disabled record, of no known device: every device is disabled"
                ),
                vec![
                    ictl_l10n::tr!(
                        "核对每台的密码后 iphone-control unlock-reset --device <UDID>",
                        "check each device's passcode, then iphone-control unlock-reset --device <UDID>"
                    )
                    .into(),
                ],
            ));
        }
        if !crate::protocol::running_as_root() && std::path::Path::new("/run/iphone-control/ctl.sock").exists() {
            sec.checks.push(check(
                "root_daemon_conflict",
                DoctorSeverity::Warn,
                ictl_l10n::tr!(
                    "root 的守护进程也在运行：它和本用户的实例会争同一批设备",
                    "A daemon of root's is running too: it and this user's instances would compete for the same devices"
                ),
            ));
        }
        sec.checks.push(check(
            "downgrade_notice",
            DoctorSeverity::Info,
            ictl_l10n::tr!(
                "有命名实例时不要降级到 0.3.2：先 instance remove 掉所有命名实例",
                "With named instances don't downgrade to 0.3.2: instance remove every named instance first"
            ),
        ));
        Some(sec)
    }
}

fn current_probe(g: &Inner, listed: &ictl_device::Endpoint, listed_gen: u64, current_gen: u64) -> bool {
    !g.waiting() && current_gen == listed_gen && g.conn.device().is_some_and(|d| d.is_endpoint(listed))
}

/// What to do when usbmuxd keeps not listing a Wi-Fi phone that is awake and on the same network. macOS's may not list
/// it again for a long time once it dropped off (issue #483); the daemon's own discovery doesn't depend on that
fn still_missing_hint(macos: bool) -> &'static str {
    if macos {
        ictl_l10n::tr!(
            "     → 手机已解锁、和 Mac 在同一 Wi-Fi，30 秒后仍没列出：macOS 的 usbmuxd 可能在断开后很久不再列出它。在 ~/.config/iphone-control/env 里加一行 ICTL_WIFI_DISCOVERY=self，再运行 iphone-control service restart，改由守护进程自己找手机\n     → 不想改设置，可以试试重启 usbmuxd：sudo launchctl kickstart -k system/com.apple.usbmuxd",
            "     → still not listed 30 seconds after unlocking the phone on the Mac's Wi-Fi: macOS's usbmuxd may not list a phone again for a long time once it dropped off. Add the line ICTL_WIFI_DISCOVERY=self to ~/.config/iphone-control/env and run iphone-control service restart, so the daemon finds the phone itself\n     → to keep the settings as they are, try restarting usbmuxd: sudo launchctl kickstart -k system/com.apple.usbmuxd"
        )
    } else {
        ictl_l10n::tr!("若持续缺失，可重启 usbmuxd。", "If the endpoint is still missing, you can restart usbmuxd.")
    }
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
/// Windows 上有 ffmpeg 时优先探测 NVENC / QSV 硬件编码并回退 x264（[`windows_picture`]）；Linux 上要有 ffmpeg，
/// 用显卡编码还要能打开 `/dev/dri/renderD*`（`render` 组）。只看前提，不试编码：用哪个编码器，`viewer` 启动时会说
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
    if cfg!(windows) {
        return windows_picture(version.as_deref());
    }
    let Some(version) = version else {
        return ictl_l10n::tr!(
            "⚠️  没找到 ffmpeg  控制台画面用 MJPEG,流量约为 H.264 的 15 倍,走外网会卡;iOS 27 起画面判稳也会回退较慢的整屏 PNG 轮询(可选:sudo apt install ffmpeg)",
            "⚠️  ffmpeg not found  the viewer's picture uses MJPEG (about 15x H.264 traffic, stutters over the internet) and iOS 27+ visual settling falls back to slower full-screen PNG polling (optional: sudo apt install ffmpeg)"
        )
        .into();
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

/// [`viewer_picture`] on Windows, given ffmpeg's version if there is one. When ffmpeg is installed, `viewer` probes
/// NVENC / QSV hardware H.264 encoding first and falls back to software x264.
fn windows_picture(ffmpeg: Option<&str>) -> String {
    match ffmpeg {
        Some(version) => ictl_l10n::trf!(
            "✅ 控制台画面可用 H.264(ffmpeg {version},优先探测 NVENC / QSV 硬件编码并自动回退 x264;用哪个编码器,运行 viewer 时显示)",
            "✅ The viewer's picture can use H.264 (ffmpeg {version}, probes NVENC / QSV hardware encoding first and falls back to x264; the encoder is shown when viewer starts)"
        ),
        None => ictl_l10n::tr!(
            "⚠️  没找到 ffmpeg  控制台画面用 MJPEG,流量约为 H.264 的 15 倍,走外网会卡;iOS 27 起画面判稳也会回退较慢的整屏 PNG 轮询(可选:winget install Gyan.FFmpeg)",
            "⚠️  ffmpeg not found  the viewer's picture uses MJPEG (about 15x H.264 traffic, stutters over the internet) and iOS 27+ visual settling falls back to slower full-screen PNG polling (optional: winget install Gyan.FFmpeg)"
        )
        .into(),
    }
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
    fn windows_picture_reports_hw_probe_and_missing_ffmpeg_hint() {
        for lang in [ictl_l10n::Lang::Zh, ictl_l10n::Lang::En] {
            ictl_l10n::with_lang(lang, || {
                let without = windows_picture(None);
                assert!(without.contains("winget install Gyan.FFmpeg"), "{without}");
                assert!(without.contains("MJPEG"), "{without}");
                let with = windows_picture(Some("7.1"));
                assert!(
                    with.contains("ffmpeg 7.1")
                        && with.contains("NVENC")
                        && with.contains("QSV")
                        && with.contains("x264"),
                    "{with}"
                );
                assert!(!with.contains("winget install"), "{with}");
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

    #[test]
    fn a_mac_whose_usbmuxd_stops_listing_the_phone_is_told_of_the_daemons_own_discovery() {
        let mac = still_missing_hint(true);
        assert!(mac.contains(&format!("{}=self", crate::protocol::env::WIFI_DISCOVERY)), "{mac}");
        assert!(mac.contains("iphone-control service restart"), "{mac}");
        // the setting it names turns it on
        assert!(crate::config::own_wifi_discovery(Some("self")));
        assert!(!still_missing_hint(false).contains(crate::protocol::env::WIFI_DISCOVERY));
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

    /// P2-1: in native mode, `doctor_signing_lines` skips `refresh_device_profile` (no `misagent` TLS round-trip)
    /// and omits device-side provisioning-profile and WDA-certificate-ownership lines while preserving host-side
    /// Apple ID login, Anisette, WDA signed status, `own_cert`, and `last_resign_text()` for reference.
    #[tokio::test]
    async fn doctor_signing_lines_skips_device_profile_in_native_mode_while_keeping_host_reference() {
        use ictl_sign::account::OriginCheck;

        let daemon = crate::core::tests::test_daemon("doctor-native-signing-skip");
        let mut g = daemon.inner.lock().await;
        let ep = usb_endpoint("00008130-00AA00AA00AA00AA", 11);
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.persisted.wda_bundle = Some("com.example.wda".into());
        // Stale expired timestamp from another phone + foreign_wda flag: must NOT surface in native mode.
        g.persisted.profile_expires = Some(1);
        g.persisted.record_resign(1_700_000_000, None);
        g.dev.device_profile = DeviceProfile::NotChecked;
        g.dev.foreign_wda = Some(true);
        g.upkeep.own_cert = Some((std::time::Instant::now(), true));

        let host = DoctorHost {
            listed_gen: 0,
            usbmuxd: Ok(Vec::new()),
            usbmuxd_up: true,
            usb: Some(true),
            signed_in: true,
            anisette: Ok(OriginCheck::Unknown),
            picture: String::new(),
            removed_env: Vec::new(),
        };

        let (native_lines, native_fails) =
            ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor_signing_lines(&mut g, &host, true)).await;
        let native_text = native_lines.join("\n");
        assert_eq!(
            g.dev.device_profile,
            DeviceProfile::NotChecked,
            "native mode must skip refresh_device_profile instead of querying misagent"
        );
        assert_eq!(native_fails, 0);
        assert!(native_text.contains("not needed for native control"), "{native_text}");
        assert!(native_text.contains("Signed in to an Apple ID"), "{native_text}");
        assert!(native_text.contains("anisette state"), "{native_text}");
        assert!(native_text.contains("WDA signed com.example.wda"), "{native_text}");
        assert!(native_text.contains("signing certificate is still in the Apple ID's team"), "{native_text}");
        assert!(native_text.contains("Last re-sign:"), "{native_text}");
        assert!(
            !native_text.contains("provisioning profile"),
            "native mode must omit device provisioning profile lines:\n{native_text}"
        );
        assert!(
            !native_text.contains("wasn't signed with this machine's certificate"),
            "native mode must omit device WDA cert ownership lines:\n{native_text}"
        );

        // Non-native mode keeps device-side provisioning profile & WDA cert ownership reporting.
        g.conn.set_device_for_test(None);
        let (wda_lines, wda_fails) =
            ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor_signing_lines(&mut g, &host, false)).await;
        let wda_text = wda_lines.join("\n");
        assert!(wda_text.contains("The provisioning profile has expired"), "{wda_text}");
        assert!(wda_fails >= 1, "expired profile must count as a failure in WDA mode: {wda_text}");
    }

    /// Closes `#470` surviving mutants 3 & 4: `Daemon::doctor` excludes `signing_fails` from the total failure count
    /// when `native == true`, and includes `signing_fails` when `native == false`.
    #[tokio::test]
    async fn doctor_counts_signing_failures_only_when_not_native() {
        use ictl_sign::account::OriginCheck;

        let daemon = crate::core::tests::test_daemon("doctor-signing-fails-gate");
        let ep = usb_endpoint("00008130-00AA00AA00AA00AA", 12);
        let make_host = || DoctorHost {
            listed_gen: 0,
            usbmuxd: Ok(vec![ep.clone()]),
            usbmuxd_up: true,
            usb: Some(true),
            // Not signed in (+1 signing fail) + no wda_bundle (+1 signing fail) = 2 signing fails.
            signed_in: false,
            anisette: Ok(OriginCheck::Fresh),
            picture: "✅ picture ok".into(),
            removed_env: Vec::new(),
        };

        let mut g = daemon.inner.lock().await;
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.persisted.wda_bundle = None;

        // 1. Native device (iOS 27.3): 2 signing fails must NOT be added to total `fails` (only `ax_read` fails = 1).
        g.conn.info = Some(crate::protocol::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        assert!(daemon.native(&g));
        let native_report = ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor(&mut g, make_host(), None)).await;
        let native_out = native_report.render_text();
        assert_eq!(native_report.summary.failures, 1);
        assert!(!native_report.summary.ok);
        assert!(
            native_out.ends_with("1 item(s) need attention"),
            "native doctor must exclude 2 signing fails (expect 1 fail from unavailable AX only):\n{native_out}"
        );

        // 2. WDA device (iOS 26.7): 2 signing fails MUST be added to total `fails` (2 signing + 1 WDA unavailable = 3).
        g.conn.info = Some(crate::protocol::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPad".into(),
            product_type: "iPad11,1".into(),
            product_version: "26.7.4".into(),
        });
        assert!(!daemon.native(&g));
        let wda_report = ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor(&mut g, make_host(), None)).await;
        let wda_out = wda_report.render_text();
        assert_eq!(wda_report.summary.failures, 3);
        assert!(!wda_report.summary.ok);
        assert!(
            wda_out.ends_with("3 item(s) need attention"),
            "non-native doctor must include 2 signing fails + 1 WDA fail = 3:\n{wda_out}"
        );
    }

    #[tokio::test]
    async fn doctor_report_single_source_rendering_redaction_and_reconnecting_summary() {
        use ictl_sign::account::OriginCheck;

        let daemon = crate::core::tests::test_daemon("doctor-structured-report");
        let ep = usb_endpoint("00008130-00AA00AA00AA00AA", 12);
        let make_host = || DoctorHost {
            listed_gen: 0,
            usbmuxd: Ok(vec![ep.clone()]),
            usbmuxd_up: true,
            usb: Some(true),
            signed_in: true,
            // Unknown anisette is a Warn inside `signing`; in native mode (`reference_only`), it must NOT count toward
            // `summary.warnings`.
            anisette: Ok(OriginCheck::Unknown),
            picture: "✅ picture ok".into(),
            removed_env: Vec::new(),
        };

        let mut g = daemon.inner.lock().await;
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(crate::protocol::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.persisted.wda_bundle = Some("com.example.wda".into());

        // 1. Native mode: `signing` section is `reference_only`, so its `Warn` is excluded from `summary.warnings`.
        let mut report = ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor(&mut g, make_host(), None)).await;
        let signing = report.sections.iter().find(|s| s.id == "signing").expect("signing section");
        assert!(signing.reference_only);
        assert!(signing.checks.iter().any(|c| c.id == "anisette" && c.severity == DoctorSeverity::Warn));
        let non_ref_warns = report
            .sections
            .iter()
            .filter(|s| !s.reference_only)
            .flat_map(|s| &s.checks)
            .filter(|c| c.severity == DoctorSeverity::Warn)
            .count() as u32;
        assert_eq!(report.summary.warnings, non_ref_warns);
        assert!(!report.redacted);
        assert_eq!(report.device.as_ref().unwrap().udid, ep.udid);

        // 2. Structured redaction scrubs `device.udid` and check messages and sets `redacted = true`.
        assert!(report.redact_with(redact_report));
        assert!(report.redacted);
        assert_eq!(report.device.as_ref().unwrap().udid, "0000…00AA");
        let rendered = report.render_text();
        assert!(!rendered.contains(&ep.udid), "{rendered}");
        assert!(rendered.contains("0000…00AA"), "{rendered}");

        // 3. Reconnecting early return sets `summary.reconnecting == true` and `summary.ok == false` even with 0 fails.
        g.conn.missing = Some(crate::devices::Missing {
            udid: ep.udid.clone(),
            link: ictl_device::Link::Usb,
            since: std::time::Instant::now(),
            was_ready: true,
        });
        let reconn = ictl_l10n::scope(ictl_l10n::Lang::En, daemon.doctor(&mut g, make_host(), None)).await;
        assert!(reconn.summary.reconnecting);
        assert_eq!(reconn.summary.failures, 0);
        assert!(!reconn.summary.ok, "reconnecting must never report summary.ok = true");
        assert!(reconn.render_text().contains("Waiting for the phone to reconnect"));
    }
}
