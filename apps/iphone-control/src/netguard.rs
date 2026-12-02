//! This fork makes no network connections. Every command except `ddi` (the two explicit developer-disk-image steps)
//! runs in a kernel sandbox that denies outbound sockets other than Unix sockets (usbmuxd, the control socket) and
//! loopback, so a dependency can't connect either. Child processes inherit it. DNS is denied too: names go to
//! mDNSResponder, which would query the network on this process's behalf.

use anyhow::{Context, bail};

#[cfg(target_os = "macos")]
const PROFILE: &std::ffi::CStr = c"(version 1)
(allow default)
(deny network-outbound)
(allow network-outbound (remote unix-socket))
(deny network-outbound (literal \"/private/var/run/mDNSResponder\"))
(allow network-outbound (remote ip \"localhost:*\"))";

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sandbox_init(profile: *const libc::c_char, flags: u64, errorbuf: *mut *mut libc::c_char) -> libc::c_int;
}

/// Denies this process and its children the network for good, or fails
pub fn deny() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut err = std::ptr::null_mut();
        // SAFETY: a NUL-terminated profile and a valid out pointer. The result isn't trusted: a process that inherited
        // the sandbox gets an error here although the network is denied, so what counts is the check below
        unsafe { sandbox_init(PROFILE.as_ptr(), 0, &mut err) };
        if !denied().context("netguard")? {
            bail!("{}", ictl_l10n::tr!("无法禁用网络，拒绝运行", "Couldn't turn the network off, refusing to run"));
        }
    }
    #[cfg(not(target_os = "macos"))]
    bail!(
        "{}",
        ictl_l10n::tr!(
            "这个分支只在 macOS 上能禁用网络，拒绝运行",
            "This fork can only turn the network off on macOS, refusing to run"
        )
    );
    #[cfg(target_os = "macos")]
    Ok(())
}

/// Connecting a UDP socket sends nothing, but the sandbox refuses it. 192.0.2.1 is reserved for documentation
#[cfg(target_os = "macos")]
fn denied() -> std::io::Result<bool> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    Ok(s.connect("192.0.2.1:9").is_err_and(|e| e.raw_os_error() == Some(libc::EPERM)))
}

/// For commands that can only work over the network
pub fn refuse<T>(what: &str) -> anyhow::Result<T> {
    bail!(
        "{}",
        ictl_l10n::trf!("{what}：这个分支不联网", "{what}: not available, this fork makes no network connections")
    )
}
