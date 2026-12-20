//! Real-device measurements for docs/dev/wifi.md. This command does not run through the daemon.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use ictl_device::{Device, Endpoint, Link, ScreenSize, Tunnel};

#[derive(Clone, Copy, ValueEnum)]
enum ProbeLink {
    Usb,
    Wifi,
}

#[derive(Args)]
pub(super) struct WifiProbe {
    /// Only this UDID may be contacted. Without it, only enumerate usbmuxd entries.
    #[arg(long)]
    udid: Option<String>,
    /// Re-list endpoints for this many seconds and print changes with elapsed time.
    #[arg(long, default_value_t = 0)]
    watch_secs: u64,
    /// Read pairing, wireless-lockdown and the tunnel through exactly this link.
    #[arg(long, value_enum, requires = "udid")]
    link: Option<ProbeLink>,
    /// Write the device's wireless-lockdown switch on USB, then read it back.
    #[arg(long, requires = "link", action = clap::ArgAction::Set)]
    set_enabled: Option<bool>,
    /// During the native probe, explicitly tap this point via HID.
    #[arg(long, num_args = 2, value_names = ["X", "Y"], requires = "link")]
    tap: Vec<f64>,
    /// Re-read the tunnel after an idle interval to test usbmuxd keepalive.
    #[arg(long, requires = "link")]
    idle_secs: Option<u64>,
    /// Use the device's negotiated MTU for a Wi-Fi baseline instead of the production 1280 cap.
    #[arg(long, requires = "link")]
    device_mtu: bool,
    /// Mount an unmounted cryptex DDI from a local restore directory and time the transfer.
    #[arg(long, requires = "link", value_name = "RESTORE_DIR")]
    mount_ddi: Option<PathBuf>,
}

pub(super) async fn run(
    data_dir: &Path,
    args: WifiProbe,
    screen: ScreenSize,
    pinned: Option<&str>,
) -> anyhow::Result<()> {
    let link = args.link.map(|l| match l {
        ProbeLink::Usb => Link::Usb,
        ProbeLink::Wifi => Link::Wifi,
    });
    anyhow::ensure!(args.set_enabled.is_none() || link == Some(Link::Usb), "--set-enabled requires --link usb");
    anyhow::ensure!(!args.device_mtu || link == Some(Link::Wifi), "--device-mtu requires --link wifi");
    if let (Some(pinned), Some(requested)) = (pinned, &args.udid) {
        anyhow::ensure!(pinned.eq_ignore_ascii_case(requested), "This instance is pinned to {pinned}");
    }
    let endpoints = watch_endpoints(args.udid.as_deref().or(pinned), Duration::from_secs(args.watch_secs)).await?;
    let Some(link) = link else { return Ok(()) };
    let endpoint = endpoints
        .iter()
        .find(|e| e.link == link)
        .ok_or_else(|| anyhow::anyhow!("Requested {link} endpoint is absent"))?;
    let _lease = super::claim_debug_device(data_dir, &endpoint.udid)?;
    let wish =
        ictl_device::display::DisplayWish::parse(std::env::var(ictl_daemon::protocol::env::DISPLAY).ok().as_deref());
    let ax_timeout = ictl_daemon::config::parse_ax_timeout_ms(
        std::env::var(ictl_daemon::protocol::env::AX_TIMEOUT_MS).ok().as_deref(),
    );
    let device = Device::from_endpoint(endpoint).with_display_wish(wish).with_ax_request_timeout(ax_timeout);
    anyhow::ensure!(device.paired().await?, "No pairing record for this device");
    let started = Instant::now();
    let info = device.info().await?;
    println!("{link}: {} iOS {} ({:?})", info.product_type, info.product_version, started.elapsed());
    if let Some(enabled) = args.set_enabled {
        device.set_wifi_connections(enabled).await?;
    }
    println!("EnableWifiConnections: {}", device.wifi_connections().await?);
    probe_lockdown_services(&device).await;
    let started = Instant::now();
    let mut tunnel = device.open_tunnel_for_mtu_probe(args.device_mtu).await?;
    let mtu = if link == Link::Wifi && !args.device_mtu { "capped at 1280" } else { "device negotiation" };
    println!("CoreDeviceProxy/RSD: {:?}, MTU {mtu}", started.elapsed());
    if let Some(dir) = &args.mount_ddi {
        anyhow::ensure!(
            !ictl_device::ddi::legacy(info.major_version()),
            "iOS 17–18 mount the DDI through lockdown; use debug ddi"
        );
        if let Some(version) = tunnel.ddi_mounted().await? {
            println!("DDI already mounted ({version}); no transfer measured");
        } else {
            let started = Instant::now();
            let version = tunnel.mount_ddi(dir).await?;
            println!("DDI {version} mounted in {:?}", started.elapsed());
            // Read the new service list after the image has attached.
            tunnel.close().await;
            tunnel = device.open_tunnel_for_mtu_probe(args.device_mtu).await?;
        }
    }
    let result = async {
        let started = Instant::now();
        let png = tunnel.screenshot_png().await?;
        println!("Screenshot: {} bytes in {:?}", png.len(), started.elapsed());
        if info.major_version() >= 27 {
            check_native(&mut tunnel, screen, &args.tap).await?;
            tunnel.close_hid().await;
        } else {
            anyhow::ensure!(args.tap.is_empty(), "Native HID tap requires iOS 27 or later");
        }
        if let Some(secs) = args.idle_secs {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            println!("Screenshot after {secs}s idle: {} bytes", tunnel.screenshot_png().await?.len());
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    tunnel.close().await;
    result
}

async fn probe_lockdown_services(device: &Device) {
    let t = Instant::now();
    match device.developer_mode_enabled().await {
        Ok(on) => println!("Lockdown amfi (DeveloperMode): {on} ({:?})", t.elapsed()),
        Err(e) => println!("Lockdown amfi (DeveloperMode): ERR {e} ({:?})", t.elapsed()),
    }
    let t = Instant::now();
    match device.passcode_locked().await {
        Ok(locked) => println!("Lockdown PasswordProtected: {locked} ({:?})", t.elapsed()),
        Err(e) => println!("Lockdown PasswordProtected: ERR {e} ({:?})", t.elapsed()),
    }
    let t = Instant::now();
    match device.interface_rotation().await {
        Ok(rot) => println!("Lockdown springboardservices (rotation): {rot:?} ({:?})", t.elapsed()),
        Err(e) => println!("Lockdown springboardservices (rotation): ERR {e} ({:?})", t.elapsed()),
    }
    let t = Instant::now();
    match device.installed_profiles().await {
        Ok(profiles) => println!("Lockdown misagent (profiles): {} ({:?})", profiles.len(), t.elapsed()),
        Err(e) => println!("Lockdown misagent (profiles): ERR {e} ({:?})", t.elapsed()),
    }
    let t = Instant::now();
    match device.list_apps(false).await {
        Ok(apps) => println!("Lockdown installation_proxy (user apps): {} ({:?})", apps.len(), t.elapsed()),
        Err(e) => println!("Lockdown installation_proxy (user apps): ERR {e} ({:?})", t.elapsed()),
    }
    let t = Instant::now();
    match device.log_stream().await {
        Ok(_stream) => println!("Lockdown os_trace_relay: ok ({:?})", t.elapsed()),
        Err(e) => println!("Lockdown os_trace_relay: ERR {e} ({:?})", t.elapsed()),
    }
}

async fn watch_endpoints(udid: Option<&str>, watch: Duration) -> anyhow::Result<Vec<Endpoint>> {
    let start = Instant::now();
    let mut previous = None;
    loop {
        let mut endpoints = ictl_device::list_endpoints().await?;
        endpoints.retain(|e| udid.is_none_or(|u| u.eq_ignore_ascii_case(&e.udid)));
        endpoints.sort_by_key(|e| e.device_id);
        if previous.as_ref() != Some(&endpoints) {
            println!("{:.2}s endpoints: {endpoints:?}", start.elapsed().as_secs_f64());
        }
        if start.elapsed() >= watch {
            return Ok(endpoints);
        }
        previous = Some(endpoints);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn check_native(tunnel: &mut Tunnel, screen: ScreenSize, tap: &[f64]) -> anyhow::Result<()> {
    let started = Instant::now();
    let tree = tunnel.ax_screen(Duration::from_secs(5), true).await?;
    println!("AX: {} elements in {:?}", tree.app.len(), started.elapsed());
    let started = Instant::now();
    let hid = tunnel.hid(screen, ictl_device::FULL_BITRATE).await?;
    let feed = hid.screen_feed().ok_or_else(|| anyhow::anyhow!("HEVC feed unavailable"))?;
    let mut frames = feed.subscribe().ok_or_else(|| anyhow::anyhow!("HEVC feed closed"))?;
    let key = tokio::time::timeout(Duration::from_secs(15), async {
        // As in the viewer, keep asking until the phone starts sending decodable frames.
        let mut retry = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = retry.tick() => feed.request_keyframe(),
                frame = frames.recv() => match frame {
                    Ok(f) if f.key => return Ok(f),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => return Err(e),
                },
            }
        }
    })
    .await??;
    println!("HID/HEVC first keyframe: {} bytes in {:?}", key.data.len(), started.elapsed());
    if let [x, y] = tap {
        let started = Instant::now();
        hid.tap(*x, *y).await?;
        println!("HID tap ({x},{y}) sent in {:?}", started.elapsed());
    }
    Ok(())
}
