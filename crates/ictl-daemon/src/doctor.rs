//! `iphone-control doctor`：逐层诊断，每项失败都给出修复办法。

use std::time::Duration;

use crate::core::{Daemon, DeviceProfile, Inner};
use crate::machine::DeviceState;

impl Daemon {
    pub(crate) async fn doctor(&self, g: &mut Inner) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut fails = 0;

        out.push(ictl_l10n::tr!("== 设备连接", "== Device connection").into());
        let endpoints = ictl_device::list_endpoints().await;
        match &endpoints {
            Ok(_) => out.push(ictl_l10n::tr!("✅ usbmuxd 在运行", "✅ usbmuxd is running").into()),
            Err(e) => {
                out.push(ictl_l10n::trf!("❌ 连不上 usbmuxd：{e}\n     → {}", "❌ Can't reach usbmuxd: {e}\n     → {}",
                    if cfg!(target_os = "macos") {
                        ictl_l10n::tr!("macOS 自带 usbmuxd，应一直在运行：sudo launchctl kickstart -k system/com.apple.usbmuxd", "macOS ships usbmuxd and it should always be running: sudo launchctl kickstart -k system/com.apple.usbmuxd")
                    } else {
                        ictl_l10n::tr!("用的是系统的 usbmuxd 服务（插上手机时由 udev 拉起）：确认已安装 usbmuxd、手机已插好", "using the system usbmuxd service (udev starts it when the phone is plugged in): make sure usbmuxd is installed and the phone is plugged in")
                    }
                ));
                fails += 1;
            }
        }
        // 判断不了（不是 Linux/macOS）就不报，免得误报「没有设备」
        match ictl_device::host_ios_usb_present().await {
            Some(true) => out.push(ictl_l10n::tr!("✅ USB 上有 iPhone/iPad", "✅ An iPhone/iPad is on USB").into()),
            Some(false) if g.device.as_ref().is_some_and(|d| d.link() == ictl_device::Link::Wifi) => {
                out.push(ictl_l10n::tr!("当前通过 Wi-Fi 连接", "Connected over Wi-Fi").into());
            }
            Some(false) => {
                out.push(ictl_l10n::tr!("❌ USB 上没有 iPhone/iPad\n     → 插好数据线;用 USB-C 转接头的话换一根试试", "❌ No iPhone/iPad on USB\n     → check the data cable; if you use a USB-C adapter, try another cable").into());
                fails += 1;
            }
            None => {}
        }
        if let Ok(eps) = &endpoints {
            for udid in g.persisted.wifi_udids.clone() {
                if g.persisted.wifi_is_blocked(&udid) {
                    out.push(format!("❌ {udid}: {}", crate::wifi::identity_message()));
                    fails += 1;
                    continue;
                }
                let network =
                    eps.iter().find(|e| e.udid.eq_ignore_ascii_case(&udid) && e.link == ictl_device::Link::Wifi);
                if network.is_none() {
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
                    let d = ictl_device::Device::from_endpoint(ep);
                    match d.wifi_connections().await {
                        Ok(enabled) => {
                            out.push(format!(
                                "{} {udid} · {} · TLS ✓ · EnableWifiConnections={enabled}",
                                if enabled { "✅" } else { "❌" },
                                d.link()
                            ));
                            fails += usize::from(!enabled);
                        }
                        Err(e) => {
                            if d.identity_failed() {
                                self.block_wifi(g, &udid).await;
                            }
                            out.push(format!("❌ {udid} · {}: {e}", d.link()));
                            fails += 1;
                            continue;
                        }
                    }
                    if network.is_some() {
                        let active =
                            g.device.as_ref().is_some_and(|d| {
                                d.udid.eq_ignore_ascii_case(&udid) && d.link() == ictl_device::Link::Wifi
                            }) && g.state == DeviceState::Ready
                                && g.connected_at.elapsed() > Duration::from_secs(10);
                        out.push(
                            if active {
                                ictl_l10n::tr!(
                                    "✅ 无线控制会话仍在线（保活由 usbmuxd 管理）",
                                    "✅ Wireless control session remains online (heartbeat managed by usbmuxd)"
                                )
                            } else {
                                ictl_l10n::tr!(
                                    "保活由 usbmuxd 管理；持续连接尚未验证",
                                    "Heartbeat managed by usbmuxd; sustained connectivity not yet verified"
                                )
                            }
                            .into(),
                        );
                    }
                }
            }
        }
        if g.missing.is_some() && g.waiting() {
            out.push(ictl_l10n::tr!("正在等待手机重新连接", "Waiting for the phone to reconnect").into());
            return out.join("\n");
        }
        match (&g.device, &g.info) {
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
            (None, _) if self.pinned(g).is_some() && !g.connected.is_empty() => {
                let p = self.pinned(g).unwrap_or_default();
                let how = if self.cfg.udid.is_some() {
                    ictl_l10n::tr!(
                        "或改 ~/.config/iphone-control/env 里的 IPHONE_UDID",
                        "or change IPHONE_UDID in ~/.config/iphone-control/env"
                    )
                } else {
                    ictl_l10n::tr!(
                        "或 iphone-control select 换成接着的另一台(auto 改回自动选)",
                        "or switch to another connected device with iphone-control select (auto for automatic)"
                    )
                };
                out.push(ictl_l10n::trf!(
                    "❌ 选定的设备 {p} 没连接\n     → 接上它;{how}",
                    "❌ The selected device {p} is not connected\n     → plug it in; {how}"
                ));
                fails += 1;
            }
            (None, _) => {
                out.push(
                    if cfg!(target_os = "macos") {
                        ictl_l10n::tr!("❌ 守护进程看不到手机\n     → 重新插拔数据线;仍不行就 sudo launchctl kickstart -k system/com.apple.usbmuxd", "❌ The daemon can't see the phone\n     → replug the cable; if that doesn't help, sudo launchctl kickstart -k system/com.apple.usbmuxd")
                    } else {
                        ictl_l10n::tr!("❌ 守护进程看不到手机\n     → 重新插拔数据线;仍不行就 sudo systemctl restart usbmuxd", "❌ The daemon can't see the phone\n     → replug the cable; if that doesn't help, sudo systemctl restart usbmuxd")
                    }
                    .into(),
                );
                fails += 1;
            }
        }
        out.push(ictl_l10n::trf!("   状态：{}", "   State: {}", g.state.describe()));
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
        match self.account().selected_email().await {
            Ok(_) => out.push(ictl_l10n::tr!("✅ 已登录 Apple ID", "✅ Signed in to an Apple ID").into()),
            Err(_) => {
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
        match &g.persisted.wda_bundle {
            Some(b) => {
                out.push(ictl_l10n::trf!("✅ WDA 已签名 {b}", "✅ WDA signed {b}"));
                // 接着手机时看手机上装的那份：最近一次签名可能是给别的手机签的
                if g.device.is_some() {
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
                match g.dev.device_profile.left(&g.persisted) {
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
                match (g.device.is_some(), g.dev.foreign_wda) {
                    (true, Some(true)) if g.state == DeviceState::Ready => out.push(ictl_l10n::tr!(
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
                match g.own_cert {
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
            match Box::pin(self.ax_read(g, crate::tools::AX_WAIT)).await {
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
        }
        match self.wda(g) {
            _ if native => {}
            Some(w) if w.ready().await.unwrap_or(false) => {
                out.push(ictl_l10n::tr!("✅ WDA 就绪", "✅ WDA ready").into())
            }
            _ => {
                out.push(ictl_l10n::trf!("❌ WDA 不可用：{}", "❌ WDA unavailable: {}", g.state.describe()));
                fails += 1;
            }
        }

        out.push(ictl_l10n::tr!("== 附加功能", "== Extras").into());
        if self.cfg.notify.any() {
            out.push(ictl_l10n::tr!("✅ 通知已配置", "✅ Notifications configured").into());
        } else {
            out.push(ictl_l10n::tr!("⚠️  没有配置通知  重签失败、手机离线、需要输密码时不会提醒你", "⚠️  No notifications configured  you won't be alerted when re-signing fails, the phone goes offline or a passcode is needed").into());
        }
        let unlock = self.unlock_cfg(g.device.as_ref().map(|d| d.udid.as_str()));
        if self.cfg.legacy_passcode_file().is_file() {
            out.push(
                ictl_l10n::tr!("⚠️  有一份旧版本保存的锁屏密码,没记是哪台设备的;同时接着几台时不会用它\n     \
→ 在要用的设备连着时运行 iphone-control passcode set(USB 上只接着一台时会自动归到那台名下)", "⚠️  There is a passcode saved by an older version without a device; it isn't used while several devices are connected\n     → run iphone-control passcode set while the device you want is connected (with only one device on USB it is assigned to it automatically)")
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
        } else if g.device.is_some() {
            out.push(ictl_l10n::tr!("⚠️  这台设备没设自动解锁密码  锁屏时需要人工解锁(可选:iphone-control passcode set)", "⚠️  No auto-unlock passcode for this device  unlock it by hand when locked (optional: iphone-control passcode set)").into());
        } else {
            out.push(
                ictl_l10n::tr!("⚠️  没接设备,看不了自动解锁", "⚠️  No device connected, can't check auto-unlock")
                    .into(),
            );
        }
        out.push(viewer_picture().await);
        out.push(String::new());
        out.push(if fails == 0 {
            ictl_l10n::tr!("全部正常", "All good").into()
        } else {
            ictl_l10n::trf!("{fails} 项需要处理", "{fails} item(s) need attention")
        });
        out.join("\n")
    }
}

/// 控制台（`iphone-control viewer`）的画面能不能用 H.264：macOS 上本程序直接调 VideoToolbox，不用 ffmpeg；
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
    if cfg!(target_os = "macos") {
        return ictl_l10n::tr!(
            "✅ 控制台画面用 H.264(VideoToolbox,本程序直接调用,不需要 ffmpeg)",
            "✅ The viewer's picture uses H.264 (VideoToolbox, called directly, no ffmpeg needed)"
        )
        .into();
    }
    let mut version = None;
    for p in crate::config::ffmpeg_paths() {
        let run = tokio::process::Command::new(&p).arg("-version").stdin(std::process::Stdio::null()).output();
        if let Ok(Ok(o)) = tokio::time::timeout(Duration::from_secs(5), run).await
            && o.status.success()
        {
            let line = String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or_default().to_owned();
            version = Some(line.split_whitespace().nth(2).unwrap_or("?").to_owned());
            break;
        }
    }
    let Some(version) = version else {
        return ictl_l10n::trf!(
            "⚠️  没找到 ffmpeg  控制台画面用 MJPEG,流量约为 H.264 的 15 倍,走外网会卡(可选:{})",
            "⚠️  ffmpeg not found  the viewer's picture uses MJPEG, about 15 times the traffic of H.264, which stutters over the internet (optional: {})",
            if cfg!(target_os = "macos") { "brew install ffmpeg" } else { "sudo apt install ffmpeg" }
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

/// 多久以前，粗到分钟、小时
fn ago(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m < 60 { ictl_l10n::trf!("{} 分钟", "{} min", m.max(1)) } else { ictl_l10n::trf!("{} 小时", "{} h", m / 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_rounds_to_minutes_and_hours() {
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(ago(Duration::from_secs(5)), "1 分钟");
            assert_eq!(ago(Duration::from_secs(59 * 60)), "59 分钟");
            assert_eq!(ago(Duration::from_secs(25 * 3600)), "25 小时");
        });
    }
}
