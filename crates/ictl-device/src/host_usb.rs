//! Host-side USB device probing (sysfs on Linux, IORegistry on macOS) and usbmuxd address lookup.

use std::path::Path;

use idevice::usbmuxd::UsbmuxdAddr;

/// usbmuxd 报告的一台 USB 设备
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub udid: String,
    pub device_id: u32,
}

/// usbmuxd 地址：环境变量 `USBMUXD_SOCKET_ADDRESS` 优先，否则默认 `/var/run/usbmuxd`
pub fn usbmuxd_addr() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

/// sysfs 里 iPhone/iPad/iPod 的台数：厂商号 05ac、产品名以 iPhone/iPad/iPod 开头（Apple 键盘之类的配件不算）。
/// `root` 一般是 `/sys/bus/usb/devices`。
/// 接着几台时和 usbmuxd 认到的台数比，才看得出「新插的那台没被认出来」
pub fn ios_usb_count(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    let read = |p: &Path, f: &str| std::fs::read_to_string(p.join(f)).map(|v| v.trim().to_owned()).unwrap_or_default();
    entries
        .flatten()
        .filter(|e| {
            let p = e.path();
            read(&p, "idVendor") == "05ac"
                && ["iPhone", "iPad", "iPod"].iter().any(|n| read(&p, "product").starts_with(n))
        })
        .count()
}

/// Linux 上 USB 设备在 sysfs 里的目录
pub const SYSFS_USB: &str = "/sys/bus/usb/devices";

/// 宿主机 USB 上有没有 iPhone/iPad：Linux 读 sysfs（[`ios_usb_count`]），macOS 查 IORegistry。
/// 判断不了（其他系统、`ioreg` 运行失败）返回 `None`，调用方应跳过这项检查而不是当成「没有」。
pub async fn host_ios_usb_present() -> Option<bool> {
    if cfg!(target_os = "linux") {
        return Some(ios_usb_count(Path::new(SYSFS_USB)) > 0);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    // Mac 上没有 sysfs；Apple Silicon 自带的 Apple 设备（键盘、触控板）也不在 IOUSB 平面上，但外接的 Apple 配件会在，
    // 所以按节点名认手机而不是只看厂商号
    let out = tokio::process::Command::new("/usr/sbin/ioreg").args(["-p", "IOUSB", "-w0"]).output().await.ok()?;
    out.status.success().then(|| ioreg_has_ios_device(&String::from_utf8_lossy(&out.stdout)))
}

/// `ioreg -p IOUSB` 的输出里有没有 iPhone/iPad/iPod 节点（形如 `+-o iPhone@00100000  <class IOUSBHostDevice, …>`）
fn ioreg_has_ios_device(out: &str) -> bool {
    out.lines().filter_map(|l| l.split("+-o ").nth(1)).any(|node| {
        let name = node.split('@').next().unwrap_or("");
        ["iPhone", "iPad", "iPod"].contains(&name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ios_usb_count_counts_iphones_and_ipads_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let dev = |name: &str, vendor: &str, product: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("idVendor"), format!("{vendor}\n")).unwrap();
            std::fs::write(d.join("product"), format!("{product}\n")).unwrap();
        };
        dev("5-1", "05ac", "iPhone");
        dev("7-1", "05ac", "iPad");
        dev("3-1", "05ac", "Magic Keyboard");
        dev("1-1", "2109", "USB2.0 Hub");
        // 接口目录没有 idVendor
        std::fs::create_dir_all(root.join("5-1:1.0")).unwrap();
        assert_eq!(ios_usb_count(&root), 2);
        drop(tmp);
        assert_eq!(ios_usb_count(&root), 0);
    }

    #[test]
    fn ioreg_finds_phone_node() {
        let with = "+-o Root  <class IORegistryEntry, id 0x100000100, retain 35>
  +-o AppleT8122USBXHCI@00000000  <class AppleT8122USBXHCI, id 0x1000003f8, registered>
  | +-o iPhone@00100000  <class IOUSBHostDevice, id 0x10009fe32, registered, matched>
  +-o AppleT8122USBXHCI@02000000  <class AppleT8122USBXHCI, id 0x100000424, registered>";
        assert!(ioreg_has_ios_device(with));
        let without = "+-o Root  <class IORegistryEntry>
  +-o AppleT8122USBXHCI@00000000  <class AppleT8122USBXHCI>
  | +-o Magic Keyboard@00100000  <class IOUSBHostDevice>";
        assert!(!ioreg_has_ios_device(without));
    }
}
