//! Pure session-device binding state machine shared by `ictl-mcp` ([`crate::McpServer`]) and
//! `iphone-control mcp --url` (`mcp_bridge`).
//!
//! Prevents blind device-pinned tool calls from landing on a different phone after an external device switch
//! or an unguarded HTTP 404 session rebuild, while clearing cleanly on explicit `iphone_select_device` or
//! re-observation.

use ictl_protocol::{self as protocol, DaemonSnapshot};

/// Classification of an MCP tool with respect to session-device binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceToolKind {
    /// Explicit device selection (`iphone_select_device`): clears any prior binding.
    Select,
    /// Read/observe tool (`iphone_status`, `iphone_screenshot`, ...): observes and rebinds to the current device.
    Observe,
    /// Action tool (`iphone_tap`, `iphone_batch`, ...): requires the bound device to match (or be verified).
    Act,
    /// Tool unrelated to device binding (e.g. `iphone_confirm`, unknown tool).
    Other,
}

/// Whether an MCP tool acts on the currently controlled device and requires session-device pinning
/// (so blindly replaying it on a freshly rebuilt HTTP session without server-side principal memory could land
/// on a different phone after an external device switch).
pub fn requires_session_device(name: &str) -> bool {
    matches!(
        name,
        "iphone_batch"
            | "iphone_scroll_collect"
            | "iphone_install_app"
            | "iphone_uninstall_app"
            | "iphone_pull"
            | "iphone_push"
            | "iphone_web_eval"
            | "iphone_tap"
            | "iphone_tap_element"
            | "iphone_long_press"
            | "iphone_swipe"
            | "iphone_pinch"
            | "iphone_type_text"
            | "iphone_fill_secret"
            | "iphone_press_button"
            | "iphone_launch_app"
            | "iphone_terminate_app"
            | "iphone_open_url"
            | "iphone_annotate"
    )
}

/// Whether an MCP tool observes the currently controlled device and therefore rebinds session-device state
/// (matches `observes_controlled_device`). Used by `iphone-control mcp --url` against older pre-guard viewers to
/// know which successful tool calls clear the post-rebuild re-observation requirement.
pub fn observes_device_tool(name: &str) -> bool {
    matches!(
        name,
        "iphone_status"
            | "iphone_list_devices"
            | "iphone_screenshot"
            | "iphone_list_elements"
            | "iphone_wait_for"
            | "iphone_wait_auth"
            | "iphone_list_apps"
            | "iphone_app_logs"
            | "iphone_crash_reports"
            | "iphone_web_targets"
    )
}

/// Classifies an MCP tool name for session-device binding transitions.
pub fn classify_device_tool(name: &str) -> DeviceToolKind {
    if name == "iphone_select_device" {
        DeviceToolKind::Select
    } else if observes_device_tool(name) {
        DeviceToolKind::Observe
    } else if requires_session_device(name) {
        DeviceToolKind::Act
    } else {
        DeviceToolKind::Other
    }
}

/// Identity of a concrete device bound to an MCP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDevice {
    pub udid: String,
    pub label: String,
}

impl BoundDevice {
    pub fn from_response(dev: &protocol::ResponseDevice) -> Self {
        let name = dev.name.trim();
        let label = if name.is_empty() { dev.udid.clone() } else { format!("{name} ({})", dev.udid) };
        Self { udid: dev.udid.clone(), label }
    }

    pub fn from_snapshot(snapshot: &DaemonSnapshot) -> Option<Self> {
        let dev = snapshot.device.as_ref()?;
        if dev.udid.is_empty() {
            return None;
        }
        let name = dev.name.trim();
        let label = if name.is_empty() { dev.udid.clone() } else { format!("{name} ({})", dev.udid) };
        Some(Self { udid: dev.udid.clone(), label })
    }
}

/// Pure anti-misoperation state machine tracking session-device binding across direct MCP sessions
/// ([`crate::McpServer`]) and proxied stdio-to-HTTP bridge sessions (`iphone-control mcp --url`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DeviceBinding {
    /// No device has been observed or acted on yet, or the caller explicitly ran `iphone_select_device`.
    #[default]
    Unbound,
    /// Bound to a known device (either directly observed/acted on in this session, or inherited from per-principal
    /// memory across HTTP session rebuilds).
    Known { device: BoundDevice, inherited: bool },
    /// Bound to some device whose UDID is opaque to this side (used by `mcp_bridge` talking to an HTTP `/mcp` server).
    Opaque,
    /// A previously bound session was rebuilt against an unguarded legacy server; device-pinned actions must be
    /// refused until an observing tool or `iphone_select_device` succeeds.
    NeedsReobserve,
}

impl DeviceBinding {
    /// Seeds a newly initialized session from per-principal memory without overwriting an existing binding.
    pub fn seed_inherited(&mut self, device: BoundDevice) {
        if matches!(self, Self::Unbound) {
            *self = Self::Known { device, inherited: true };
        }
    }

    /// Verifies that a device-pinned action targeting `current` does not silently land on a different device.
    /// Does not mutate state on refusal.
    pub fn check_known(&self, current: &BoundDevice) -> Result<(), String> {
        match self {
            Self::Known { device: prev, inherited } if !prev.udid.eq_ignore_ascii_case(&current.udid) => {
                Err(if *inherited {
                    inherited_device_switched_error(&prev.label, &current.label)
                } else {
                    device_switched_error(&prev.label, &current.label)
                })
            }
            Self::NeedsReobserve => Err(rebuilt_session_guard_message()),
            _ => Ok(()),
        }
    }

    /// Records `current` as directly bound by this session (clearing any inherited flag).
    pub fn bind_known(&mut self, current: BoundDevice) {
        *self = Self::Known { device: current, inherited: false };
    }

    /// Observes `current`, rebinding this session to it and returning the previous device iff the UDID changed.
    pub fn observe_known(&mut self, current: BoundDevice) -> Option<BoundDevice> {
        let prev = match self {
            Self::Known { device: p, .. } if !p.udid.eq_ignore_ascii_case(&current.udid) => Some(p.clone()),
            _ => None,
        };
        *self = Self::Known { device: current, inherited: false };
        prev
    }

    /// Clears any binding (called after an explicit `iphone_select_device`).
    pub fn clear(&mut self) {
        *self = Self::Unbound;
    }

    /// Preflight check for `mcp_bridge` before forwarding a `tools/call` when talking to an HTTP `/mcp` server.
    /// Refuses device-pinned calls outside a task if the session was rebuilt against an unguarded legacy viewer.
    pub fn check_tool_call(&self, in_task: bool, tool: Option<&str>) -> Result<(), String> {
        if !in_task
            && matches!(tool.map(classify_device_tool), Some(DeviceToolKind::Act))
            && matches!(self, Self::NeedsReobserve)
        {
            return Err(rebuilt_session_guard_message());
        }
        Ok(())
    }

    /// Records a transparent HTTP 404 session rebuild. Against an older viewer without server-side per-principal
    /// device memory (`!server_guarded`), a previously bound non-task session must re-observe or select before acting.
    pub fn on_session_rebuilt(&mut self, in_task: bool, server_guarded: bool) {
        if !in_task && !server_guarded && !matches!(self, Self::Unbound) {
            *self = Self::NeedsReobserve;
        }
    }

    /// Updates opaque bridge binding state after a `tools/call` reply succeeds without error.
    pub fn on_tool_succeeded(&mut self, tool: &str) {
        match classify_device_tool(tool) {
            DeviceToolKind::Select => *self = Self::Unbound,
            DeviceToolKind::Observe => *self = Self::Opaque,
            DeviceToolKind::Act => {
                if matches!(self, Self::Unbound) {
                    *self = Self::Opaque;
                }
            }
            DeviceToolKind::Other => {}
        }
    }
}

pub(crate) fn device_switched_error(previous: &str, current: &str) -> String {
    ictl_l10n::trf!(
        "当前控制的设备已从 {previous} 变为 {current}，操作未执行。请先用 iphone_status、iphone_screenshot 或 iphone_list_elements 查看新设备，或用 iphone_select_device 切回原设备",
        "The controlled device changed from {previous} to {current}; action not sent. Inspect the new device with iphone_status, iphone_screenshot or iphone_list_elements first, or switch back with iphone_select_device"
    )
}

pub(crate) fn inherited_device_switched_error(previous: &str, current: &str) -> String {
    ictl_l10n::trf!(
        "该令牌上次操作的设备是 {previous}，当前控制的设备已变为 {current}，操作未执行。请先用 iphone_status、iphone_screenshot 或 iphone_list_elements 查看当前设备以确认并更新绑定，或用 iphone_select_device 切回原设备",
        "This token last acted on {previous}, but the controlled device is now {current}; action not sent. Inspect the current device with iphone_status, iphone_screenshot or iphone_list_elements to confirm and rebind, or switch back with iphone_select_device"
    )
}

pub(crate) fn device_switched_notice(previous: &str, current: &str) -> String {
    ictl_l10n::trf!(
        "注意：当前控制的设备已从 {previous} 变为 {current}。",
        "Note: the controlled device changed from {previous} to {current}."
    )
}

/// Localized preflight refusal message after a 404 session rebuild against an unguarded viewer.
pub fn rebuilt_session_guard_message() -> String {
    ictl_l10n::tr!(
        "远端 MCP 会话已重建（连接过期或旧版控制台已重启），无法确认当前控制的设备未发生变化，操作未执行。请先用 iphone_status、iphone_screenshot 或 iphone_list_elements 查看当前设备后再重试，或用 iphone_select_device 指定设备",
        "Remote MCP session was rebuilt (expired or older viewer restarted) and the controlled device cannot be verified unchanged; action not sent. Inspect the current device with iphone_status, iphone_screenshot or iphone_list_elements first, or select it with iphone_select_device"
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(udid: &str, label: &str) -> BoundDevice {
        BoundDevice { udid: udid.into(), label: label.into() }
    }

    #[test]
    fn known_binding_detects_switch_distinguishes_inherited_and_clears_on_select() {
        let a = dev("PHONE-A", "iPhone (PHONE-A)");
        let b = dev("IPAD-B", "iPad (IPAD-B)");
        let mut binding = DeviceBinding::default();

        // Unbound allows initial action and binds directly.
        assert!(binding.check_known(&a).is_ok());
        binding.bind_known(a.clone());
        assert!(binding.check_known(&dev("phone-a", "iPhone (phone-a)")).is_ok());

        // Silent switch to B is refused without mutating binding.
        let err = binding.check_known(&b).unwrap_err();
        assert!(err.contains(&a.label) && err.contains(&b.label), "{err}");
        assert_eq!(binding, DeviceBinding::Known { device: a.clone(), inherited: false });

        // Observing B returns previous device A and rebinds to B.
        assert_eq!(binding.observe_known(b.clone()), Some(a.clone()));
        assert!(binding.check_known(&b).is_ok());
        assert_eq!(binding.observe_known(b.clone()), None);

        // Clearing via explicit select resets to Unbound and allows seeding inherited memory.
        binding.clear();
        assert_eq!(binding, DeviceBinding::Unbound);
        binding.seed_inherited(a.clone());
        assert_eq!(binding, DeviceBinding::Known { device: a.clone(), inherited: true });
        let inherited_err = binding.check_known(&b).unwrap_err();
        assert_ne!(inherited_err, err);
        assert!(inherited_err.contains(&a.label) && inherited_err.contains(&b.label), "{inherited_err}");
    }

    #[test]
    fn opaque_bridge_binding_guards_unguarded_404_rebuild_and_clears_on_select_or_observe() {
        let mut binding = DeviceBinding::default();

        // Fresh unbound session survives an unguarded rebuild.
        binding.on_session_rebuilt(false, false);
        assert_eq!(binding, DeviceBinding::Unbound);
        assert!(binding.check_tool_call(false, Some("iphone_tap")).is_ok());

        // Action binds opaque state; guarded rebuild leaves it allowed, unguarded rebuild requires re-observation.
        binding.on_tool_succeeded("iphone_tap");
        assert_eq!(binding, DeviceBinding::Opaque);
        binding.on_session_rebuilt(false, true);
        assert_eq!(binding, DeviceBinding::Opaque);
        binding.on_session_rebuilt(false, false);
        assert_eq!(binding, DeviceBinding::NeedsReobserve);
        assert!(binding.check_tool_call(false, Some("iphone_tap")).is_err());
        assert!(binding.check_tool_call(false, Some("iphone_status")).is_ok());
        assert!(binding.check_tool_call(true, Some("iphone_tap")).is_ok());

        // Re-observing restores Opaque and allows actions again.
        binding.on_tool_succeeded("iphone_status");
        assert_eq!(binding, DeviceBinding::Opaque);
        assert!(binding.check_tool_call(false, Some("iphone_tap")).is_ok());

        // Explicit select clears binding so an immediate unguarded rebuild allows the next tap.
        binding.on_tool_succeeded("iphone_select_device");
        assert_eq!(binding, DeviceBinding::Unbound);
        binding.on_session_rebuilt(false, false);
        assert_eq!(binding, DeviceBinding::Unbound);
        assert!(binding.check_tool_call(false, Some("iphone_tap")).is_ok());
    }
}
