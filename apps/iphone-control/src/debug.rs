//! `iphone-control debug …`：真机诊断（`--features debug-cmds` 才编译）。直接调用设备层和 WDA 客户端，
//! 不经守护进程。`wda`、`e2e` 会启动 XCTest、`hid` 会开屏幕媒体流，和守护进程同时跑会互相干扰：
//! 先停掉守护进程。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use ictl_device::{Button, Device, ScreenSize};
use ictl_wda::client::SPRINGBOARD;

mod wifi;

#[derive(Args)]
pub struct DebugArgs {
    /// 屏幕点尺寸（HID 坐标换算用；默认是 iPhone 15 Pro Max，别的机型按 `iphone-control status` 里的屏幕尺寸传）
    #[arg(long, default_value_t = 430.0)]
    width: f64,
    #[arg(long, default_value_t = 932.0)]
    height: f64,
    #[command(subcommand)]
    check: Check,
}

#[derive(Subcommand)]
enum Check {
    /// Inspect usbmuxd endpoints or probe a paired device's selected transport (stop the daemon before a probe).
    Wifi(wifi::WifiProbe),
    /// 1. 开发者镜像：已挂载就报告版本；否则用 restore_dir（缺文件会下载）个性化 + TSS 并挂载
    Ddi {
        restore_dir: PathBuf,
        #[arg(long, default_value = ictl_device::ddi::DEFAULT_BASE_URL)]
        url: String,
    },
    /// 2. HID：媒体流 + universalhidservice tap，再按 Home（以截图对比为准，调用成功不代表生效）
    Hid { x: f64, y: f64 },
    /// 2a. HID 键盘：逐键输入美式键盘按得出来的文字（先在手机上点中一个输入框，以截图为准）
    Type { text: String },
    /// 2b. HID 粘贴：存下剪贴板、写入文字、按 Cmd-V，等一会再还原剪贴板（先在手机上点中一个输入框；
    /// 手机会弹「允许粘贴」，要在还原之前点掉，以截图为准）
    Paste {
        text: String,
        /// 按完 Cmd-V 后等几秒还原剪贴板
        #[arg(long, default_value_t = 30)]
        restore_after: u64,
    },
    /// 2c. 不经 WDA 读界面（remoteAXService，iOS 27 起）：打印用时、元素和 SpringBoard 盖在上面的东西，
    /// 把转成的 WDA 式 XML 存到 `out`（含屏幕文字，用完删）。`watch` 秒内每次推送都再读一次
    AxScreen {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        watch: u64,
        /// 每秒重新读一次（走一遍树），不等推送
        #[arg(long)]
        dump: bool,
    },
    /// 2d. Hit test without WDA (remoteAXService, iOS 27 on): which element is on top at (x, y), asked every
    /// `every_ms` for `seconds` seconds. Prints each change of answer (named from one screen read at the start, so it
    /// shows screen text) and whether the accessibility connection closed, then the counts and times. Switch apps,
    /// lock and unlock the phone meanwhile to see that the connection holds
    AxHit {
        x: f64,
        y: f64,
        /// The display to ask about: its `displayId` (`xcrun devicectl device info displays`). Without it the phone
        /// answers for its first display, on a foldable the cover also while the inner one is lit
        #[arg(long)]
        display: Option<i64>,
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        #[arg(long, default_value_t = 100)]
        every_ms: u64,
    },
    /// 3. 截图：screencaptureservice PNG
    Screenshot { out: PathBuf },
    /// 3a. 截屏服务认哪些格式名（`requestedFormat`）：逐个试，打印大小、用时和文件头，或手机的报错
    ShotFormats { formats: Vec<String> },
    /// 4. 隧道稳定性：同一条隧道持续截图 N 分钟
    Soak {
        #[arg(long, default_value_t = 30)]
        minutes: u64,
    },
    /// 5. 启动 WDA：读 /status、/source、/screenshot，最后停掉 runner
    Wda {
        bundle_id: String,
        /// 等 WDA 就绪的秒数（排查「Enable UI Automation」时调大）
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// 阶段 1 完成标准：隧道 → 镜像 → WDA → 截图 → 读元素 → 点「设置」→ Home，每步以 WDA 报告的前台 App 为准。
    /// 再用 HID 重做「点设置 → Home」一遍，确认 HID 点击真的生效
    E2e {
        bundle_id: String,
        /// 截图保存位置
        #[arg(long, default_value = "e2e.png")]
        out: PathBuf,
    },
}

const PREFERENCES: &str = "com.apple.Preferences";

/// 等前台 App 变成 `want`，最多 8 秒；返回最后看到的前台 App
async fn wait_foreground(wda: &ictl_wda::WdaClient<ictl_wda::http::DeviceTransport>, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let now = wda.active_app().await.unwrap_or_default();
        if now == want || Instant::now() >= deadline {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// 一步的结果：打印并在失败时带上说明返回错误
fn check(step: &str, t0: Instant, ok: bool, detail: String) -> anyhow::Result<()> {
    let el = t0.elapsed().as_secs_f64();
    if ok {
        println!("{}", ictl_l10n::trf!("✓ {step}（{el:.2}s）{detail}", "✓ {step} ({el:.2}s){detail}"));
        Ok(())
    } else {
        println!("{}", ictl_l10n::trf!("✗ {step}（{el:.2}s）{detail}", "✗ {step} ({el:.2}s){detail}"));
        anyhow::bail!("{}", ictl_l10n::trf!("{step} 失败：{detail}", "{step} failed: {detail}"))
    }
}

async fn e2e(device: &Device, legacy_ddi: bool, bundle_id: &str, out: &std::path::Path) -> anyhow::Result<()> {
    let t = Instant::now();
    let mut tunnel = device.open_tunnel().await?;
    check(ictl_l10n::tr!("建隧道", "open tunnel"), t, true, String::new())?;

    let t = Instant::now();
    let ddi = if legacy_ddi {
        device.legacy_ddi_mounted().await?.then(|| "personalized".to_owned())
    } else {
        tunnel.ddi_mounted().await?
    };
    check(
        ictl_l10n::tr!("开发者镜像", "developer disk image"),
        t,
        ddi.is_some(),
        ddi.unwrap_or_else(|| {
            ictl_l10n::tr!("未挂载（先运行 ddi 子命令）", "not mounted (run the ddi subcommand first)").into()
        }),
    )?;

    let t = Instant::now();
    let (runner, mut wda) =
        ictl_wda::WdaRunner::start(device.usb_provider()?, bundle_id, Duration::from_secs(60)).await?;
    check(ictl_l10n::tr!("启动 WDA", "start WDA"), t, true, String::new())?;
    let r = e2e_with_wda(&mut tunnel, &mut wda, out).await;
    runner.stop();
    r
}

async fn e2e_with_wda(
    tunnel: &mut ictl_device::Tunnel,
    wda: &mut ictl_wda::WdaClient<ictl_wda::http::DeviceTransport>,
    out: &std::path::Path,
) -> anyhow::Result<()> {
    // 先回主屏，保证「设置」图标在当前页
    let t = Instant::now();
    wda.press_button("home").await?;
    let now = wait_foreground(wda, SPRINGBOARD).await;
    check(
        ictl_l10n::tr!("回主屏", "home screen"),
        t,
        now == SPRINGBOARD,
        ictl_l10n::trf!("前台 {now}", "foreground {now}"),
    )?;

    let t = Instant::now();
    let png = wda.screenshot_png().await?;
    std::fs::write(out, &png)?;
    check(
        ictl_l10n::tr!("WDA 截图", "WDA screenshot"),
        t,
        png.starts_with(b"\x89PNG"),
        ictl_l10n::trf!("{} 字节 → {}", "{} bytes → {}", png.len(), out.display()),
    )?;

    let t = Instant::now();
    let els = wda.elements().await?;
    // 系统语言是中文或英文时主屏上「设置」的名字
    let icon = els.iter().find(|e| matches!(e.label.as_str(), "设置" | "Settings") && e.kind == "Icon").cloned();
    check(
        ictl_l10n::tr!("读元素", "read elements"),
        t,
        icon.is_some(),
        ictl_l10n::trf!(
            "{} 个元素；「设置」{}",
            "{} elements; “Settings” {}",
            els.len(),
            icon.as_ref().map_or(ictl_l10n::tr!("未找到", "not found").into(), |e| e.describe())
        ),
    )?;
    let (x, y) = icon.unwrap().center;
    let (x, y) = (x as f64, y as f64);

    let t = Instant::now();
    wda.tap(x, y).await?;
    let now = wait_foreground(wda, PREFERENCES).await;
    check(
        ictl_l10n::tr!("WDA 点「设置」", "WDA tap “Settings”"),
        t,
        now == PREFERENCES,
        ictl_l10n::trf!("前台 {now}", "foreground {now}"),
    )?;

    let t = Instant::now();
    wda.press_button("home").await?;
    let now = wait_foreground(wda, SPRINGBOARD).await;
    check("WDA Home", t, now == SPRINGBOARD, ictl_l10n::trf!("前台 {now}", "foreground {now}"))?;

    // HID 路线：同样的点击和 Home，以 WDA 的前台 App 判断是否生效
    let screen = wda.screen_size().await?;
    let t = Instant::now();
    let hid = tunnel.hid(screen, ictl_device::FULL_BITRATE).await?;
    check(ictl_l10n::tr!("打开 HID 会话", "open HID session"), t, true, String::new())?;
    let r = async {
        let t = Instant::now();
        hid.tap(x, y).await?;
        let now = wait_foreground(wda, PREFERENCES).await;
        check(
            ictl_l10n::tr!("HID 点「设置」", "HID tap “Settings”"),
            t,
            now == PREFERENCES,
            ictl_l10n::trf!("前台 {now}", "foreground {now}"),
        )?;
        let t = Instant::now();
        hid.press(Button::Home).await?;
        let now = wait_foreground(wda, SPRINGBOARD).await;
        check("HID Home", t, now == SPRINGBOARD, ictl_l10n::trf!("前台 {now}", "foreground {now}"))
    }
    .await;
    // 停掉屏幕媒体流，否则手机端一直挂着
    tunnel.close_hid().await;
    r
}

fn claim_debug_device(data_dir: &Path, udid: &str) -> anyhow::Result<ictl_daemon::lease::Lease> {
    // the device's lease for as long as this runs: not while a daemon (of any instance) controls it
    // (docs/dev/multi-instance-plan.md 4.5)
    match ictl_daemon::lease::try_claim(
        &crate::client::devices_dir(data_dir),
        udid,
        ictl_daemon::lease::Holder::probe("debug"),
    )? {
        ictl_daemon::lease::Claim::Got(l) => Ok(l),
        ictl_daemon::lease::Claim::Held(h) => anyhow::bail!(
            "{}",
            ictl_l10n::trf!(
                "{} 正被 {} 使用：先停掉它（debug 会和它争 XCTest、HID）",
                "{} is in use by {}: stop it first (debug would compete with it for XCTest and HID)",
                udid,
                h.map(|h| h.by).unwrap_or_else(|| "?".into())
            )
        ),
    }
}

pub async fn run(data_dir: &Path, udid: Option<&str>, args: DebugArgs) -> anyhow::Result<()> {
    let screen = ScreenSize { width: args.width, height: args.height };
    if let Check::Wifi(probe) = args.check {
        return wifi::run(data_dir, probe, screen, udid).await;
    }
    let wish =
        ictl_device::display::DisplayWish::parse(std::env::var(ictl_daemon::protocol::env::DISPLAY).ok().as_deref());
    let ax_timeout = ictl_daemon::config::parse_ax_timeout_ms(
        std::env::var(ictl_daemon::protocol::env::AX_TIMEOUT_MS).ok().as_deref(),
    );
    let device = Device::find(udid).await?.with_display_wish(wish).with_ax_request_timeout(ax_timeout);
    let _lease = claim_debug_device(data_dir, &device.udid)?;
    let info = device.info().await?;
    println!("{}", ictl_l10n::trf!("手机 {} iOS {}", "Phone {} iOS {}", info.product_type, info.product_version));
    match args.check {
        Check::Wifi(_) => unreachable!("handled before the USB-only checks"),
        Check::Ddi { restore_dir, url } => {
            // iOS 17–18: the classic personalized image through mobile_image_mounter, in `<restore_dir>/personalized`
            let legacy = ictl_device::ddi::legacy(info.major_version());
            let files = ictl_device::ddi::files_for(legacy);
            let mut t = device.open_tunnel().await?;
            let mounted = if legacy {
                device.legacy_ddi_mounted().await?.then(|| "personalized".to_owned())
            } else {
                t.ddi_mounted().await?
            };
            match mounted {
                Some(v) => println!(
                    "{}",
                    ictl_l10n::trf!(
                        "开发者镜像已挂载 {v}（要测挂载流程，先在手机重启后的未挂载状态下运行）",
                        "Developer disk image already mounted {v} (to test mounting, run it after a phone reboot while it is unmounted)"
                    )
                ),
                None => {
                    let t0 = Instant::now();
                    let v = if legacy {
                        let dir = ictl_device::ddi::ensure_cache(
                            &restore_dir.join("personalized"),
                            &ictl_device::ddi::personalized_url(&url),
                            files,
                        )
                        .await?;
                        device.mount_legacy_ddi(&dir).await?;
                        "personalized".to_owned()
                    } else {
                        let dir = ictl_device::ddi::ensure_cache(&restore_dir, &url, files).await?;
                        t.mount_ddi(&dir).await?
                    };
                    println!(
                        "{}",
                        ictl_l10n::trf!(
                            "挂载成功 {v}，耗时 {:.1}s",
                            "Mounted {v} in {:.1}s",
                            t0.elapsed().as_secs_f64()
                        )
                    );
                }
            }
            t.close().await;
            let t = device.open_tunnel().await?;
            println!("universalhidservice: {}", t.has_service("com.apple.coredevice.hid.universalhidservice"));
        }
        Check::Hid { x, y } => {
            let mut t = device.open_tunnel().await?;
            let r = async {
                let hid = t.hid(screen, ictl_device::FULL_BITRATE).await?;
                hid.tap(x, y).await?;
                println!(
                    "{}",
                    ictl_l10n::trf!("已点 ({x},{y})，3 秒后按 Home", "Tapped ({x},{y}), pressing Home in 3 seconds")
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
                hid.press(Button::Home).await
            }
            .await;
            // 停掉屏幕媒体流，否则手机端一直挂着
            t.close().await;
            r?;
            println!(
                "{}",
                ictl_l10n::tr!(
                    "完成：请以截图/肉眼确认是否真的生效",
                    "Done: confirm with a screenshot or by eye that it really worked"
                )
            );
        }
        Check::Type { text } => {
            let mut t = device.open_tunnel().await?;
            let r = async {
                let hid = t.hid(screen, ictl_device::FULL_BITRATE).await?;
                hid.type_ascii(&text).await
            }
            .await;
            t.close().await;
            r?;
            println!("{}", ictl_l10n::tr!("已发出按键", "Keys sent"));
        }
        Check::Paste { text, restore_after } => {
            let mut t = device.open_tunnel().await?;
            let r = async {
                t.hid(screen, ictl_device::FULL_BITRATE).await?;
                let pending = t.paste_text(&text).await?;
                println!(
                    "{}",
                    ictl_l10n::trf!(
                        "已按 Cmd-V：在手机上点「允许粘贴」，{restore_after} 秒后还原剪贴板",
                        "Cmd-V pressed: tap “Allow Paste” on the phone; the pasteboard is restored in {restore_after} s"
                    )
                );
                tokio::time::sleep(Duration::from_secs(restore_after)).await;
                Ok::<_, ictl_device::DeviceError>(match pending {
                    Some(p) => format!("{:?}", t.restore_pasteboard(p).await),
                    None => {
                        ictl_l10n::tr!("原来的剪贴板没存下，不还原", "The old pasteboard wasn't saved; not restored")
                            .into()
                    }
                })
            }
            .await;
            t.close().await;
            println!("{}", r?);
        }
        Check::AxScreen { out, watch, dump } => {
            let mut t = device.open_tunnel().await?;
            let r = async {
                let t0 = Instant::now();
                t.ax().await?;
                println!("connected in {:.2}s", t0.elapsed().as_secs_f64());
                let mut after: Option<Instant> = None;
                let end = Instant::now() + Duration::from_secs(watch);
                loop {
                    let s = match after {
                        Some(_) if dump => {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            let asked = Instant::now();
                            let s = t.ax_screen(Duration::from_secs(5), true).await?;
                            println!("  read in {:.0} ms", asked.elapsed().as_secs_f64() * 1000.0);
                            s
                        }
                        Some(at) => {
                            let left = end.saturating_duration_since(Instant::now()).max(Duration::from_secs(1));
                            if t.ax().await?.wait_push(at, left).await.is_none() {
                                break;
                            }
                            t.ax_screen(Duration::from_secs(5), true).await?
                        }
                        None => t.ax_screen(Duration::from_secs(5), true).await?,
                    };
                    let xml = ictl_ax::node::to_node(
                        &s.app,
                        &s.overlays,
                        args.width,
                        args.height,
                        &Default::default(),
                        s.springboard_front,
                    )
                    .to_xml();
                    let labelled: Vec<&str> =
                        s.app.iter().filter(|e| !e.label.is_empty()).map(|e| e.label.as_str()).take(6).collect();
                    println!(
                        "{:7.2}s app pid {} with {} elements ({} typed), {} over it: {} | {}",
                        t0.elapsed().as_secs_f64(),
                        s.app_pid,
                        s.app.len(),
                        s.app.iter().filter(|e| e.xc_type > 0).count(),
                        s.overlays.len(),
                        labelled.join(" / "),
                        s.overlays
                            .iter()
                            .filter(|e| !e.label.is_empty())
                            .map(|e| e.label.as_str())
                            .take(6)
                            .collect::<Vec<_>>()
                            .join(" / "),
                    );
                    if let Some(p) = &out {
                        std::fs::write(p, &xml)?;
                    }
                    if Instant::now() >= end {
                        break;
                    }
                    after = Some(s.at);
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            t.close().await;
            r?;
        }
        Check::AxHit { x, y, display, seconds, every_ms } => {
            let mut t = device.open_tunnel().await?;
            let r = async {
                // the answers name elements by pid and ID: what they are, from one read
                let s = t.ax_screen(Duration::from_secs(5), true).await?;
                let names: std::collections::HashMap<(i64, u64), String> = s
                    .app
                    .iter()
                    .chain(&s.overlays)
                    .filter_map(|e| {
                        let o = e.object?;
                        let text: String = e.label.chars().take(40).collect();
                        Some(((o.pid, o.id), format!("{:?} (xc_type {})", text, e.xc_type)))
                    })
                    .collect();
                println!("read: app pid {} with {} elements, {} over it", s.app_pid, s.app.len(), s.overlays.len());
                let t0 = Instant::now();
                let (mut asked, mut found, mut errors, mut closed, mut reopened) = (0u32, 0u32, 0u32, 0u32, 0u32);
                let (mut total, mut slowest) = (Duration::ZERO, Duration::ZERO);
                let (mut last, mut open) = (None, t.ax_open());
                while t0.elapsed() < Duration::from_secs(seconds) {
                    let at = Instant::now();
                    let answer = match t.ax().await {
                        Ok(ax) => ax.element_at_within(x, y, display, Duration::from_secs(2)).await.map_err(Into::into),
                        Err(e) => Err(anyhow::Error::from(e)),
                    };
                    let took = at.elapsed();
                    (asked, total, slowest) = (asked + 1, total + took, slowest.max(took));
                    let line = match answer {
                        Ok(Some(o)) => {
                            found += 1;
                            let name = names.get(&(o.pid, o.id)).map_or("not in the read", String::as_str);
                            format!("pid {} id {}: {name}", o.pid, o.id)
                        }
                        Ok(None) => "nothing (the phone answered with an error)".to_owned(),
                        Err(e) => {
                            errors += 1;
                            format!("failed: {e}")
                        }
                    };
                    let now = t0.elapsed().as_secs_f64();
                    if last.as_ref() != Some(&line) {
                        println!("{now:7.2}s {:4.0} ms {line}", took.as_secs_f64() * 1000.0);
                        last = Some(line);
                    }
                    match (open, t.ax_open()) {
                        (true, false) => {
                            closed += 1;
                            println!("{now:7.2}s the accessibility connection closed");
                        }
                        (false, true) => reopened += 1,
                        _ => {}
                    }
                    open = t.ax_open();
                    tokio::time::sleep(Duration::from_millis(every_ms)).await;
                }
                println!(
                    "{asked} hit tests in {:.0}s: {found} named an element, {errors} failed; the connection closed {closed} \
                     times and was opened again {reopened} times; {:.1} ms on average, the slowest {:.0} ms",
                    t0.elapsed().as_secs_f64(),
                    total.as_secs_f64() * 1000.0 / f64::from(asked.max(1)),
                    slowest.as_secs_f64() * 1000.0,
                );
                Ok::<_, anyhow::Error>(())
            }
            .await;
            t.close().await;
            r?;
        }
        Check::ShotFormats { formats } => {
            let mut t = device.open_tunnel().await?;
            for i in 0..3 {
                let t0 = Instant::now();
                let png = t.screenshot_png().await?;
                println!(
                    "png #{i} (kept connection after the first): {} bytes in {:.2}s",
                    png.len(),
                    t0.elapsed().as_secs_f64()
                );
            }
            for f in formats {
                let t0 = Instant::now();
                match t.screenshot_as(&f).await {
                    Ok(b) => println!(
                        "{f}: {} bytes in {:.2}s, starts {:02x?}",
                        b.len(),
                        t0.elapsed().as_secs_f64(),
                        &b[..b.len().min(4)]
                    ),
                    Err(e) => println!("{f}: {}", e.to_string().chars().take(200).collect::<String>()),
                }
            }
            t.close().await;
        }
        Check::Screenshot { out } => {
            let mut t = device.open_tunnel().await?;
            let t0 = Instant::now();
            let png = t.screenshot_png().await?;
            std::fs::write(&out, &png)?;
            println!(
                "{}",
                ictl_l10n::trf!(
                    "{} 字节，耗时 {:.2}s → {}",
                    "{} bytes in {:.2}s → {}",
                    png.len(),
                    t0.elapsed().as_secs_f64(),
                    out.display()
                )
            );
        }
        Check::Soak { minutes } => {
            let mut t = device.open_tunnel().await?;
            let end = Instant::now() + Duration::from_secs(minutes * 60);
            let (mut n, mut bytes, mut worst, mut fails) = (0u64, 0usize, 0f64, 0u64);
            while Instant::now() < end {
                let t0 = Instant::now();
                match t.screenshot_png().await {
                    Ok(p) => {
                        n += 1;
                        bytes += p.len();
                        worst = worst.max(t0.elapsed().as_secs_f64());
                    }
                    Err(e) => {
                        fails += 1;
                        eprintln!(
                            "{}",
                            ictl_l10n::trf!("截图失败：{e}，重建隧道", "Screenshot failed: {e}, reopening the tunnel")
                        );
                        t = device.open_tunnel().await?;
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            println!(
                "{}",
                ictl_l10n::trf!(
                    "{n} 次成功、{fails} 次失败，共 {:.1} MB，最慢 {worst:.2}s",
                    "{n} succeeded, {fails} failed, {:.1} MB total, slowest {worst:.2}s",
                    bytes as f64 / 1e6
                )
            );
        }
        Check::Wda { bundle_id, timeout } => {
            let t0 = Instant::now();
            let (runner, mut wda) =
                ictl_wda::WdaRunner::start(device.usb_provider()?, &bundle_id, Duration::from_secs(timeout)).await?;
            println!("{}", ictl_l10n::trf!("WDA 就绪，耗时 {:.1}s", "WDA ready in {:.1}s", t0.elapsed().as_secs_f64()));
            println!("{}", ictl_l10n::trf!("屏幕 {:?}", "Screen {:?}", wda.screen_size().await?));
            let t1 = Instant::now();
            let xml = wda.source_xml().await?;
            println!(
                "{}",
                ictl_l10n::trf!(
                    "元素树 {} 字节，耗时 {:.2}s，解析出 {} 个元素",
                    "Element tree {} bytes in {:.2}s, {} elements parsed",
                    xml.len(),
                    t1.elapsed().as_secs_f64(),
                    wda.elements().await?.len()
                )
            );
            let t2 = Instant::now();
            println!(
                "{}",
                ictl_l10n::trf!(
                    "截图 {} 字节，耗时 {:.2}s",
                    "Screenshot {} bytes in {:.2}s",
                    wda.screenshot_png().await?.len(),
                    t2.elapsed().as_secs_f64()
                )
            );
            runner.stop();
            println!("{}", ictl_l10n::tr!("runner 已停止", "runner stopped"));
        }
        Check::E2e { bundle_id, out } => {
            let t0 = Instant::now();
            e2e(&device, ictl_device::ddi::legacy(info.major_version()), &bundle_id, &out).await?;
            println!(
                "{}",
                ictl_l10n::trf!("全部通过，总耗时 {:.1}s", "All passed in {:.1}s", t0.elapsed().as_secs_f64())
            );
        }
    }
    Ok(())
}
