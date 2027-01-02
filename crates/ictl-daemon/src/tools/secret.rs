//! Opaque secret handle resolution, volatile memory scrubbing, strict `SecureTextField` verification, and
//! zero-readback secret input for `iphone_fill_secret` (`1C`).

use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

use super::*;

/// Maximum allowed secret length in Unicode scalar values (`char`s).
pub(crate) const MAX_SECRET_VALUE_CHARS: usize = 1024;

#[cfg(test)]
pub(crate) type TestSecretLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Heap string whose full backing capacity (`0..cap`) is volatile-zeroed on [`Drop`].
///
/// Deliberately implements neither `Display` nor `Clone`; `Debug` always prints `ZeroizingString([REDACTED])`.
pub(crate) struct ZeroizingString {
    inner: String,
}

impl ZeroizingString {
    pub(crate) fn new(inner: String) -> Self {
        Self { inner }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.inner
    }
}

impl fmt::Debug for ZeroizingString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingString([REDACTED])")
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        // SAFETY: `Vec<u8>` owns a valid, writable allocation of `cap` bytes starting at `ptr`.
        // Writing `u8` via `ptr::write_volatile` never constructs a `&mut [u8]` over uninitialized spare capacity,
        // and `vec.clear()` resets length to 0 so `self.inner` remains valid UTF-8.
        unsafe {
            let vec = self.inner.as_mut_vec();
            let cap = vec.capacity();
            if cap > 0 {
                let ptr = vec.as_mut_ptr();
                for i in 0..cap {
                    std::ptr::write_volatile(ptr.add(i), 0);
                }
                compiler_fence(Ordering::SeqCst);
            }
            vec.clear();
        }
    }
}

/// Strips every occurrence of `secret` from `err`'s caller-facing message while preserving its
/// [`Delivery`] and [`FailureStage`] classification.
pub(crate) fn redact_secret_from_error(err: Error, secret: &str) -> Error {
    if secret.is_empty() {
        return err;
    }
    let msg = err.to_string();
    if msg.contains(secret) { err.with_message(msg.replace(secret, "[REDACTED]")) } else { err }
}

/// Bilingual refusal returned whenever `IPHONE_CONTROL_ALLOW_SECRET_HANDLES` is not enabled.
pub(crate) fn allow_secret_handles_error() -> Error {
    let var = crate::protocol::env::ALLOW_SECRET_HANDLES;
    Error::preflight(ictl_l10n::trf!(
        "密钥句柄输入默认关闭（未发送）；如需启用，请由人在守护进程配置中设置 {var}=1 并重启服务",
        "Secret handle input is disabled by default (not sent); to enable it, set {var}=1 in the daemon configuration and restart the service"
    ))
}

/// Bilingual [`Response`] refusal for early preflight rejection before confirmation gates.
pub(crate) fn allow_secret_handles_refusal() -> Response {
    allow_secret_handles_error().response()
}

/// Fail-closed refusal when privacy guard is active and the foreground app cannot be identified.
pub(crate) fn unknown_foreground_for_secret_error() -> Error {
    Error::preflight(ictl_l10n::tr!(
        "无法识别当前前台 App，出于隐私与防钓鱼安全限制已拒绝填入密钥；请先查看屏幕或确认前台 App 后重试",
        "Cannot identify the foreground app; refusing to fill secret for privacy and anti-phishing safety — inspect the screen and retry"
    ))
}

/// Live verified `SecureTextField` focus probe result shared by [`Daemon::fill_secret`] and `dry_run`.
pub(crate) struct FocusedSecureField {
    /// Stable field identifier included in the TOCTOU confirmation fingerprint.
    pub(crate) field_id: String,
    /// Optional onscreen logical-point bounds (for `DryRun` preview box annotation).
    pub(crate) rect: Option<ictl_ui::Rect>,
    /// Preflight `AxScreen` captured on Native so controlled paste reuses it without a second AX walk.
    pub(crate) native_before: Option<ictl_device::ax::AxScreen>,
}

/// D31 compile-time witness state carried into [`Daemon::fill_secret`].
pub(crate) enum FillSecretSensitive<'a> {
    Exempt(ictl_tasks::SensitivePermit),
    Check {
        _pending: ictl_tasks::PendingSecretFill<'a>,
        approved: Option<ictl_tasks::ApprovedSensitive<SensitiveFingerprint>>,
    },
}

/// Returns `true` only when iOS explicitly reports `XCUIElementTypeSecureTextField` (`xc_type == 50`).
///
/// Deliberately checks raw `e.xc_type` instead of `ictl_ax::node::kind(e)` so a plain `TextField` promoted by
/// lock-screen `is_passcode_field` heuristics — or an untyped `xc_type == 0` node — is never mistaken for a
/// genuine masked password field.
pub(crate) fn is_genuine_secure_text_field(e: &ictl_ax::Element) -> bool {
    usize::try_from(e.xc_type).ok().and_then(|t| ictl_ax::node::TYPES.get(t).copied()) == Some("SecureTextField")
}

fn valid_rect(x: f64, y: f64, w: f64, h: f64) -> Option<ictl_ui::Rect> {
    (x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some(ictl_ui::Rect {
        x,
        y,
        w,
        h,
    })
}

fn parse_wda_rect(raw: &str) -> Option<ictl_ui::Rect> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    valid_rect(v.get("x")?.as_f64()?, v.get("y")?.as_f64()?, v.get("width")?.as_f64()?, v.get("height")?.as_f64()?)
}

/// Strict Native AX validation: requires an active keyboard or cross-process editing sheet (`takes_typing`),
/// exactly one focused/editing text input, and that input to be an enabled, visible, genuine `SecureTextField`.
pub(crate) fn select_native_secure_field(
    screen: &ictl_device::ax::AxScreen,
    tree: &Tree,
) -> crate::error::Result<(String, Option<ictl_ui::Rect>)> {
    if !native::takes_typing(screen, tree) {
        return Err(Error::preflight(ictl_l10n::tr!(
            "屏幕上没有键盘或处于编辑状态的密码框，未填入密钥；请先点按密码框并确认键盘弹出",
            "No keyboard or actively edited password field on screen; secret not filled — tap the password field first and confirm the keyboard is up"
        )));
    }

    let is_candidate_input =
        |e: &&ictl_ax::Element| is_genuine_secure_text_field(e) || ictl_ax::node::is_text_input(ictl_ax::node::kind(e));

    // Prefer `IS_EDITING` (`ictl_ax::node::editing`) when present so web pages (where multiple inputs report
    // `focused == true`) disambiguate cleanly to the single field actually receiving input.
    let editing: Vec<&ictl_ax::Element> = screen
        .app
        .iter()
        .chain(screen.overlays.iter())
        .filter(|e| ictl_ax::node::editing(e))
        .filter(is_candidate_input)
        .collect();
    let candidates: Vec<&ictl_ax::Element> = if !editing.is_empty() {
        editing
    } else {
        screen.app.iter().chain(screen.overlays.iter()).filter(|e| e.focused).filter(is_candidate_input).collect()
    };

    if candidates.is_empty() {
        return Err(Error::preflight(ictl_l10n::tr!(
            "未检测到获得焦点的密码框（SecureTextField），未填入密钥；请先点按密码框使其获得焦点",
            "No focused password field (SecureTextField) detected; secret not filled — tap the password field first"
        )));
    }
    if candidates.len() > 1 {
        return Err(Error::preflight(ictl_l10n::tr!(
            "检测到多个处于焦点状态的输入框，无法唯一确定目标密码框（SecureTextField），未填入密钥",
            "Multiple focused text inputs detected; cannot uniquely verify the target password field (SecureTextField), secret not filled"
        )));
    }

    let target = candidates[0];
    if !is_genuine_secure_text_field(target) {
        let actual_kind = usize::try_from(target.xc_type)
            .ok()
            .and_then(|t| ictl_ax::node::TYPES.get(t).copied())
            .unwrap_or_else(|| ictl_ax::node::kind(target));
        return Err(Error::preflight(ictl_l10n::trf!(
            "当前获得焦点的是 {actual_kind}，不是系统掩码密码框（SecureTextField）；出于防明文回显安全限制已拒绝填入密钥",
            "Focused element is {actual_kind}, not a system-masked password field (SecureTextField); refusing to fill secret to prevent plaintext echo"
        )));
    }
    if !target.enabled || !target.visible {
        return Err(Error::preflight(ictl_l10n::tr!(
            "当前密码框不可编辑或不可见，未填入密钥",
            "Focused password field is disabled or not visible; secret not filled"
        )));
    }

    let field_id = target
        .object
        .map(|o| format!("{}:{}", o.pid, o.id))
        .unwrap_or_else(|| format!("{}:SecureTextField", target.pid()));

    // Prefer screen-placed coordinates from `tree` when a cross-process sheet hosts a single SecureTextField so
    // remote-host offsets are preserved for `DryRun` annotations.
    let app_pid = screen.app.first().map_or(0, ictl_ax::Element::pid);
    let placed_remote = if target.pid() != app_pid {
        let mut secures = tree.elements.iter().filter(|e| e.kind == "SecureTextField");
        match (secures.next(), secures.next()) {
            (Some(only), None) => valid_rect(only.visible.x, only.visible.y, only.visible.w, only.visible.h),
            _ => None,
        }
    } else {
        None
    };
    let rect = placed_remote.or_else(|| target.frame.and_then(|(x, y, w, h)| valid_rect(x, y, w, h)));
    Ok((field_id, rect))
}

fn secret_confirm_prompt(fg: &str, handle: &str) -> (String, String) {
    let fg_label = if fg.trim().is_empty() { ictl_l10n::tr!("未知应用", "unknown app") } else { fg.trim() };
    let action = ictl_l10n::trf!(
        "向 {fg_label} 的密码框填入密钥句柄 {handle}",
        "Fill secret handle {handle} into password field in {fg_label}"
    );
    let detail = ictl_l10n::trf!(
        "AI 请求将宿主机密钥句柄 {handle} 填入当前前台应用（{fg_label}）已获焦的密码框（SecureTextField）。密钥明文不会展示或写入日志；请确认当前前台应用可信，批准仅放行本次。",
        "The agent wants to fill host secret handle {handle} into the focused password field (SecureTextField) in {fg_label}. Plaintext is never shown or logged; verify the foreground app is legitimate — approval allows this single step only."
    );
    (action, detail)
}

fn fill_success_message(handle: &str, submit: bool) -> String {
    if submit {
        ictl_l10n::trf!(
            "已向密码框填入密钥句柄 {handle}，并按了回车",
            "Filled secret handle {handle} into password field and pressed Return"
        )
    } else {
        ictl_l10n::trf!("已向密码框填入密钥句柄 {handle}", "Filled secret handle {handle} into password field")
    }
}

impl Daemon {
    /// Resolves `var_name` from the daemon's environment (or unit-test hook) into a [`ZeroizingString`].
    ///
    /// Never includes any secret characters or length in error messages.
    pub(crate) fn lookup_secret(&self, handle: &str, var_name: &str) -> crate::error::Result<ZeroizingString> {
        #[cfg(test)]
        let raw = {
            let hook = self.test_secret_lookup.lock().unwrap_or_else(|p| p.into_inner()).clone();
            match hook {
                Some(f) => f(var_name),
                None => std::env::var(var_name).ok(),
            }
        };
        #[cfg(not(test))]
        let raw = std::env::var(var_name).ok();

        let Some(raw) = raw else {
            return Err(Error::preflight(ictl_l10n::trf!(
                "守护进程环境中未配置密钥句柄 {handle}（未发送）",
                "Secret handle {handle} is not set in the daemon environment (not sent)"
            )));
        };
        // Wrap immediately so even invalid values (empty, NUL, oversized) are volatile-zeroed on drop.
        let secret = ZeroizingString::new(raw);
        if secret.as_str().is_empty() {
            return Err(Error::preflight(ictl_l10n::trf!(
                "密钥句柄 {handle} 对应的环境变量为空（未发送）",
                "Secret handle {handle} resolved to an empty value (not sent)"
            )));
        }
        if secret.as_str().contains('\0') {
            return Err(Error::preflight(ictl_l10n::trf!(
                "密钥句柄 {handle} 对应的值包含非法空字节（未发送）",
                "Secret handle {handle} contains a forbidden NUL byte (not sent)"
            )));
        }
        if secret.as_str().chars().count() > MAX_SECRET_VALUE_CHARS {
            return Err(Error::preflight(ictl_l10n::trf!(
                "密钥句柄 {handle} 对应的值超过最大长度限制（{MAX_SECRET_VALUE_CHARS} 字符，未发送）",
                "Secret handle {handle} exceeds maximum length ({MAX_SECRET_VALUE_CHARS} chars, not sent)"
            )));
        }
        Ok(secret)
    }

    /// Force-scrubs any pending secret clipboard restore and drops `g.dev.pending_paste` unconditionally.
    pub(crate) async fn scrub_secret_pasteboard(&self, g: &mut Inner) {
        #[cfg(test)]
        self.test_secret_scrub_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pending = g.dev.pending_paste.take().map(|(_, p)| p);
        let Some(device) = g.conn.device().cloned() else { return };
        let r = match self.ensure_tunnel(g, &device).await {
            Ok(t) => Box::pin(t.scrub_pasteboard(pending)).await,
            Err(e) => ClipboardRestore::Failed(e.to_string()),
        };
        match r {
            ClipboardRestore::Restored => tracing::info!(
                "{}",
                ictl_l10n::log_tr!(
                    "密钥粘贴后的设备剪贴板已清理并还原",
                    "Device pasteboard scrubbed and restored after secret fill"
                )
            ),
            ClipboardRestore::ChangedMeanwhile => tracing::info!(
                "{}",
                ictl_l10n::log_tr!(
                    "密钥粘贴后剪贴板已被更新，未覆盖新内容",
                    "Pasteboard changed after secret fill; leaving newer contents untouched"
                )
            ),
            ClipboardRestore::Failed(e) => tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "密钥粘贴后清理设备剪贴板失败：{e}",
                    "Scrubbing the device pasteboard after secret fill failed: {e}"
                )
            ),
        }
    }

    /// Live-verifies that the currently focused, enabled input is a genuine `SecureTextField`.
    ///
    /// Never honors `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` and never allows blind `Route::Hid` / `Route::Unavailable`.
    pub(crate) async fn probe_live_secure_field(
        &self,
        g: &mut Inner,
        want_rect: bool,
    ) -> crate::error::Result<FocusedSecureField> {
        match self.route(g) {
            Route::Native => {
                let before = self.ax_snapshot(g, self.ax_wait(), false).await.map_err(Error::preflight)?;
                let tree = self.snapshot_tree(g, &before).await.map_err(Error::preflight)?;
                let (field_id, rect) = select_native_secure_field(&before, &tree)?;
                Ok(FocusedSecureField { field_id, rect, native_before: Some(before) })
            }
            Route::Wda { client: w, .. } => {
                match w.keyboard_shown().await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(Error::preflight(ictl_l10n::tr!(
                            "屏幕上没有键盘（没有密码框获得焦点），未填入密钥；请先点按密码框并确认键盘弹出",
                            "No keyboard on screen (no password field has focus); secret not filled — tap the password field first and confirm the keyboard is up"
                        )));
                    }
                    Err(e) => return Err(Error::preflight(e)),
                }
                let field = match w.focused_field().await {
                    Ok(Some(f)) => f,
                    Ok(None) => {
                        return Err(Error::preflight(ictl_l10n::tr!(
                            "未检测到获得焦点的密码框（SecureTextField），未填入密钥；请先点按密码框使其获得焦点",
                            "No focused password field (SecureTextField) detected; secret not filled — tap the password field first"
                        )));
                    }
                    Err(e) => return Err(Error::preflight(e)),
                };
                if !field.kind.eq_ignore_ascii_case("SecureTextField")
                    && !field.kind.eq_ignore_ascii_case("XCUIElementTypeSecureTextField")
                {
                    return Err(Error::preflight(ictl_l10n::trf!(
                        "当前获得焦点的是 {}，不是系统掩码密码框（SecureTextField）；出于防明文回显安全限制已拒绝填入密钥",
                        "Focused element is {}, not a system-masked password field (SecureTextField); refusing to fill secret to prevent plaintext echo",
                        field.kind
                    )));
                }
                if let Ok(enabled) = w.attribute(&field.id, "enabled").await
                    && matches!(enabled.trim().to_ascii_lowercase().as_str(), "false" | "0")
                {
                    return Err(Error::preflight(ictl_l10n::tr!(
                        "当前密码框不可编辑，未填入密钥",
                        "Focused password field is disabled; secret not filled"
                    )));
                }
                let rect = if want_rect {
                    w.attribute(&field.id, "rect").await.ok().and_then(|raw| parse_wda_rect(&raw))
                } else {
                    None
                };
                Ok(FocusedSecureField { field_id: field.id, rect, native_before: None })
            }
            Route::Hid | Route::Unavailable => Err(Error::preflight(ictl_l10n::tr!(
                "当前设备没有可用的无障碍或 WDA 焦点校验通道，iphone_fill_secret 禁止盲输，未填入密钥",
                "No live accessibility or WDA focus verification route is available; iphone_fill_secret forbids blind input, secret not filled"
            ))),
        }
    }

    /// Executes `Request::FillSecret` with full opt-in, handle validation, unlock-direct-into-password defense,
    /// live `SecureTextField` verification, D31 zero-plaintext confirmation + TOCTOU re-verification, and
    /// zero-readback / zero-residual delivery (`1C`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fill_secret(
        &self,
        g: &mut Inner,
        handle: &str,
        submit: bool,
        privacy: PrivacyCtx<'_>,
        sensitive: FillSecretSensitive<'_>,
        outcome: &mut crate::protocol::Outcome,
        ask_out: &mut Option<SensitiveAsk>,
    ) -> crate::error::Result<String> {
        if !self.cfg.allow_secret_handles {
            return Err(allow_secret_handles_error());
        }
        let var_name = crate::protocol::validate_secret_handle(handle).map_err(Error::preflight)?;
        // Validate presence/format early and immediately scrub from memory before unlock or confirmation waits.
        drop(self.lookup_secret(handle, var_name)?);

        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        Box::pin(self.check_foreground_after_unlock(g, privacy.active, privacy.approved_task)).await?;

        let field = Box::pin(self.probe_live_secure_field(g, false)).await?;
        let fg = Box::pin(self.front_app_for_privacy(g)).await;

        // Fail closed when privacy guard is active and foreground app identity is unknown (cannot prove the frontmost
        // app is unprotected and cannot anchor anti-phishing human confirmation to a concrete app identity).
        if privacy.active && self.cfg.privacy_policy.enabled && fg.trim().is_empty() {
            return Err(unknown_foreground_for_secret_error());
        }

        // Post-unlock direct-into-password guard (never bypassed by `skip_keyboard_check`).
        if g.dev.unlocked.is_some()
            && privacy.active
            && self.cfg.privacy_policy.enabled
            && privacy.approved_task.is_some()
        {
            let fg_label = if fg.trim().is_empty() { ictl_l10n::tr!("未知应用", "unknown app") } else { fg.trim() };
            return Err(Error::preflight(ictl_l10n::trf!(
                "解锁后焦点直接位于密码框（前台：{fg_label}），未填入密钥；请重试本次调用以发起零明文人工确认",
                "Unlocked directly into a password field (foreground: {fg_label}); secret not filled — retry to request zero-plaintext human confirmation"
            )));
        }

        let permit = match sensitive {
            FillSecretSensitive::Exempt(permit) => permit,
            FillSecretSensitive::Check { _pending: _, approved } => {
                let fingerprint = SensitiveFingerprint {
                    fingerprint: format!("fill_secret:{}:{handle}:{}", fg.trim().to_ascii_lowercase(), field.field_id),
                };
                match approved {
                    Some(approved) => match approved.verify(&fingerprint) {
                        Ok(permit) => permit,
                        Err(_) => {
                            return Err(Error::preflight(ictl_l10n::tr!(
                                "人工确认期间前台应用或焦点密码框已变化，密钥未填入；请先查看屏幕再重试",
                                "Foreground app or focused password field changed while awaiting confirmation; secret not filled — inspect the screen before retrying"
                            )));
                        }
                    },
                    None => {
                        let (action, detail) = secret_confirm_prompt(&fg, handle);
                        *ask_out = Some(SensitiveAsk { action, detail, fingerprint });
                        return Ok(String::new());
                    }
                }
            }
        };

        // Re-check opt-in right before reading and sending the secret.
        if !self.cfg.allow_secret_handles {
            return Err(allow_secret_handles_error());
        }
        let secret = self.lookup_secret(handle, var_name)?;
        outcome.field_verified = Some(false);

        match self.route(g) {
            Route::Native => {
                let Some(before) = field.native_before else {
                    return Err(Error::preflight(ictl_l10n::tr!(
                        "未能获取原生密码框快照，未填入密钥",
                        "Missing native password-field snapshot; secret not filled"
                    )));
                };
                Box::pin(self.native_fill_secret_paste(g, secret.as_str(), &before, submit, permit)).await?;
            }
            Route::Wda { client: w, .. } => {
                let _permit = permit;
                w.keys(secret.as_str())
                    .await
                    .map_err(|e| redact_secret_from_error(Error::wda_input(e), secret.as_str()))?;
                if submit {
                    w.keys("\n").await.map_err(|e| {
                        let err = Error::action(
                            Delivery::Sent,
                            FailureStage::Send,
                            ictl_l10n::trf!(
                                "密钥已填入，按回车失败：{e}",
                                "Secret filled, pressing Return failed: {e}"
                            ),
                        );
                        redact_secret_from_error(err, secret.as_str())
                    })?;
                }
            }
            Route::Hid | Route::Unavailable => {
                return Err(Error::preflight(ictl_l10n::tr!(
                    "当前设备没有可用的无障碍或 WDA 焦点校验通道，iphone_fill_secret 禁止盲输，未填入密钥",
                    "No live accessibility or WDA focus verification route is available; iphone_fill_secret forbids blind input, secret not filled"
                )));
            }
        }
        drop(secret);
        Ok(fill_success_message(handle, submit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ictl_ax::tree::trait_bit;
    use ictl_ax::{Element, ObjectRef};
    use ictl_device::ax::AxScreen;

    #[allow(clippy::too_many_arguments)]
    fn ax_el(
        pid: i64,
        id: u64,
        xc_type: i64,
        label: &str,
        value: &str,
        focused: bool,
        editing: bool,
        enabled: bool,
    ) -> Element {
        let mut traits = 0u64;
        if editing {
            traits |= trait_bit::IS_EDITING;
        }
        if !enabled {
            traits |= trait_bit::NOT_ENABLED;
        }
        Element {
            object: Some(ObjectRef { pid, id, is_app: id == 1 }),
            parent: (id != 1).then_some(0),
            label: label.into(),
            value: value.into(),
            frame: Some((20.0, 200.0, 350.0, 44.0)),
            xc_type,
            traits,
            is_element: true,
            enabled,
            focused,
            visible: true,
            ..Default::default()
        }
    }

    fn keyboard_el(pid: i64, id: u64) -> Element {
        Element {
            object: Some(ObjectRef { pid, id, is_app: false }),
            parent: Some(0),
            frame: Some((0.0, 600.0, 430.0, 300.0)),
            xc_type: 19, // Keyboard
            is_element: true,
            enabled: true,
            visible: true,
            ..Default::default()
        }
    }

    fn make_screen(app: Vec<Element>) -> (AxScreen, Tree) {
        let pid = app.first().map_or(10, Element::pid);
        let src = ictl_ax::node::to_node(&app, &[], 430.0, 932.0, &std::collections::HashSet::new(), false);
        let tree = Tree::of(&src, ictl_ui::ScreenSize { width: 430.0, height: 932.0 });
        let screen = AxScreen {
            app,
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: pid,
            springboard_front: false,
            at: Instant::now(),
        };
        (screen, tree)
    }

    #[test]
    fn zeroizing_string_redacts_debug_and_zeros_backing_capacity() {
        let secret = "P@ssw0rd_Zeroize_Test_987654321!";
        let mut z = ZeroizingString::new(secret.to_owned());
        assert_eq!(z.as_str(), secret);
        let dbg = format!("{z:?}");
        assert_eq!(dbg, "ZeroizingString([REDACTED])");
        assert!(!dbg.contains(secret));

        // Inspect capacity bytes right after manual zeroing helper logic (mirrors Drop).
        let cap = z.inner.capacity();
        assert!(cap >= secret.len());
        let ptr = z.inner.as_ptr();
        unsafe {
            let vec = z.inner.as_mut_vec();
            for i in 0..cap {
                std::ptr::write_volatile(vec.as_mut_ptr().add(i), 0);
            }
            compiler_fence(Ordering::SeqCst);
            vec.clear();
        }
        for i in 0..cap {
            assert_eq!(unsafe { std::ptr::read_volatile(ptr.add(i)) }, 0, "byte {i} not zeroized");
        }
        drop(z);

        let err = Error::action(
            Delivery::Unknown,
            FailureStage::Reply,
            format!("transport blew up sending {secret} to phone"),
        );
        let safe = redact_secret_from_error(err, secret);
        let msg = safe.to_string();
        assert!(!msg.contains(secret), "{msg}");
        assert!(msg.contains("[REDACTED]"), "{msg}");
        let resp = safe.response();
        assert_eq!(resp.failure_stage(), Some(FailureStage::Reply));
    }

    #[test]
    fn select_native_secure_field_enforces_genuine_xc_type_and_cross_process_sheets() {
        let app_root = ax_el(10, 1, 2, "App", "", false, false, true);

        // 1. Genuine enabled SecureTextField (xc_type = 50) with keyboard passes.
        let (s_ok, t_ok) = make_screen(vec![
            app_root.clone(),
            ax_el(10, 77, 50, "Password", "", true, true, true),
            keyboard_el(10, 99),
        ]);
        let (fid, rect) = select_native_secure_field(&s_ok, &t_ok).expect("genuine SecureTextField should pass");
        assert_eq!(fid, "10:77");
        assert!(rect.is_some());

        // 2. Cross-process sheet (#502/#503): SecureTextField from another pid with IS_EDITING passes even if
        //    keyboard elements only live in SpringBoard.
        let (s_sheet, t_sheet) =
            make_screen(vec![app_root.clone(), ax_el(55, 88, 50, "Password", "", true, true, true)]);
        let (fid_sheet, _) =
            select_native_secure_field(&s_sheet, &t_sheet).expect("cross-process sheet SecureTextField should pass");
        assert_eq!(fid_sheet, "55:88");

        // 3. Plain TextField (xc_type = 49) labeled "密码" MUST be rejected.
        let (s_plain, t_plain) =
            make_screen(vec![app_root.clone(), ax_el(10, 78, 49, "密码", "", true, true, true), keyboard_el(10, 99)]);
        let err = select_native_secure_field(&s_plain, &t_plain).unwrap_err();
        assert!(err.to_string().contains("TextField"), "{err}");

        // 4. Plain TextField promoted by `is_passcode_field` heuristic (xc_type = 49, value "0 of 6 values entered")
        //    MUST still be rejected because raw `xc_type != 50`.
        let (s_promo, t_promo) = make_screen(vec![
            app_root.clone(),
            ax_el(10, 79, 49, "Passcode field", "0 of 6 values entered", true, true, true),
            keyboard_el(10, 99),
        ]);
        assert_eq!(ictl_ax::node::kind(&s_promo.app[1]), "SecureTextField");
        assert!(select_native_secure_field(&s_promo, &t_promo).is_err());

        // 5. Disabled SecureTextField rejected.
        let (s_dis, t_dis) = make_screen(vec![
            app_root.clone(),
            ax_el(10, 80, 50, "Password", "", true, true, false),
            keyboard_el(10, 99),
        ]);
        assert!(select_native_secure_field(&s_dis, &t_dis).is_err());

        // 6. Safari disambiguation: unfocused-editing TextField + actively editing SecureTextField picks the editing one.
        let (s_web, t_web) = make_screen(vec![
            app_root.clone(),
            ax_el(10, 81, 49, "Email", "", true, false, true),
            ax_el(10, 82, 50, "Password", "", true, true, true),
            keyboard_el(10, 99),
        ]);
        let (fid_web, _) = select_native_secure_field(&s_web, &t_web).expect("IS_EDITING disambiguates web form");
        assert_eq!(fid_web, "10:82");

        // 7. No keyboard and same-pid field -> rejected.
        let (s_nokb, t_nokb) = make_screen(vec![app_root.clone(), ax_el(10, 83, 50, "Password", "", true, true, true)]);
        assert!(select_native_secure_field(&s_nokb, &t_nokb).is_err());

        // 8. Ambiguous multi-focus (kills M15):
        //    8a) Two focused inputs with NO `IS_EDITING` (e.g. two SecureTextFields) -> refused.
        let (s_multi_focus, t_multi_focus) = make_screen(vec![
            app_root.clone(),
            ax_el(10, 84, 50, "Password", "", true, false, true),
            ax_el(10, 85, 50, "Confirm Password", "", true, false, true),
            keyboard_el(10, 99),
        ]);
        let err_mf = select_native_secure_field(&s_multi_focus, &t_multi_focus).unwrap_err();
        let mf_msg = err_mf.to_string();
        assert!(
            mf_msg.contains("Multiple focused") || mf_msg.contains("多个处于焦点"),
            "expected multi-focus ambiguity error, got: {mf_msg}"
        );
        assert_eq!(err_mf.response().failure_stage(), Some(FailureStage::Preflight));

        //    8b) Two inputs BOTH actively `IS_EDITING` -> refused.
        let (s_multi_edit, t_multi_edit) = make_screen(vec![
            app_root,
            ax_el(10, 86, 50, "Password", "", true, true, true),
            ax_el(10, 87, 50, "Confirm Password", "", true, true, true),
            keyboard_el(10, 99),
        ]);
        let err_me = select_native_secure_field(&s_multi_edit, &t_multi_edit).unwrap_err();
        let me_msg = err_me.to_string();
        assert!(
            me_msg.contains("Multiple focused") || me_msg.contains("多个处于焦点"),
            "expected multi-editing ambiguity error, got: {me_msg}"
        );
        assert_eq!(err_me.response().failure_stage(), Some(FailureStage::Preflight));
    }

    #[tokio::test]
    async fn run_native_fill_secret_paste_always_scrubs_and_redacts_errors() {
        struct MockOps {
            now: Instant,
            scrubs: usize,
            taps: Vec<(f64, f64)>,
            prompt_once: bool,
            fail_send_with_secret: Option<String>,
            overlays_incomplete: bool,
            shutdown_after_sleeps: Option<usize>,
            sleeps: usize,
            prompt_checks: usize,
        }

        impl native::NativePasteOps for MockOps {
            async fn restore_pasteboard(&mut self) {
                self.scrubs += 1;
            }
            async fn send_paste(&mut self, _text: &str) -> crate::error::Result<()> {
                if let Some(msg) = self.fail_send_with_secret.take() {
                    return Err(Error::action(Delivery::Unknown, FailureStage::Send, msg));
                }
                Ok(())
            }
            async fn paste_prompt(
                &mut self,
                _before: &AxScreen,
            ) -> std::result::Result<native::PastePromptCheck, native::AxRetryErr> {
                self.prompt_checks += 1;
                let allow = self.prompt_once.then_some((200.0, 400.0));
                Ok(native::PastePromptCheck { allow, checked: true, overlays_complete: !self.overlays_incomplete })
            }
            async fn snapshot_screen(
                &mut self,
                _overlays: bool,
            ) -> crate::error::Result<std::result::Result<(AxScreen, Tree), native::AxRetryErr>> {
                let (mut s, t) = make_screen(vec![ax_el(10, 1, 2, "App", "", false, false, true)]);
                s.overlays_complete = !self.overlays_incomplete;
                Ok(Ok((s, t)))
            }
            async fn unstick_ax(&mut self, _renewed: &mut bool, _err: &native::AxRetryErr) -> bool {
                false
            }
            async fn tap_prompt(&mut self, x: f64, y: f64) -> crate::error::Result<()> {
                self.prompt_once = false;
                self.taps.push((x, y));
                Ok(())
            }
            fn now(&self) -> Instant {
                self.now
            }
            async fn sleep(&mut self, dur: Duration) {
                self.sleeps += 1;
                self.now += dur;
            }
            fn shutting_down(&self) -> bool {
                self.shutdown_after_sleeps.is_some_and(|n| self.sleeps >= n)
            }
        }

        let (before, _) = make_screen(vec![ax_el(10, 1, 2, "App", "", false, false, true)]);
        let secret = "UltraSecretNative#42";

        // 1. Prompt appears -> tapped -> settled -> scrubbed cleanly.
        let mut ops = MockOps {
            now: Instant::now(),
            scrubs: 0,
            taps: Vec::new(),
            prompt_once: true,
            fail_send_with_secret: None,
            overlays_incomplete: false,
            shutdown_after_sleeps: None,
            sleeps: 0,
            prompt_checks: 0,
        };
        native::run_native_fill_secret_paste(secret, &before, &mut ops).await.unwrap();
        assert_eq!(ops.taps, vec![(200.0, 400.0)]);
        assert_eq!(ops.scrubs, 2, "initial clear + mandatory post-paste scrub");

        // 2. Overlays unreadable -> returns Readback error AND still scrubs clipboard.
        let mut ops_unreadable = MockOps {
            now: Instant::now(),
            scrubs: 0,
            taps: Vec::new(),
            prompt_once: false,
            fail_send_with_secret: None,
            overlays_incomplete: true,
            shutdown_after_sleeps: None,
            sleeps: 0,
            prompt_checks: 0,
        };
        let err = native::run_native_fill_secret_paste(secret, &before, &mut ops_unreadable).await.unwrap_err();
        assert_eq!(err.response().failure_stage(), Some(FailureStage::Readback));
        assert_eq!(ops_unreadable.scrubs, 2, "must still scrub on OverlaysUnreadable");

        // 3. send_paste error containing secret is redacted.
        let mut ops_err = MockOps {
            now: Instant::now(),
            scrubs: 0,
            taps: Vec::new(),
            prompt_once: false,
            fail_send_with_secret: Some(format!("paste failed while writing {secret}")),
            overlays_incomplete: false,
            shutdown_after_sleeps: None,
            sleeps: 0,
            prompt_checks: 0,
        };
        let err = native::run_native_fill_secret_paste(secret, &before, &mut ops_err).await.unwrap_err();
        assert!(!err.to_string().contains(secret), "secret leaked in native error: {err}");
        assert!(err.to_string().contains("[REDACTED]"), "{err}");

        // 4. Shutdown mid-wait (SIGTERM) aborts polling immediately (well before PASTE_WAIT) and still scrubs clipboard.
        let started = Instant::now();
        let mut ops_shutdown = MockOps {
            now: started,
            scrubs: 0,
            taps: Vec::new(),
            prompt_once: false,
            fail_send_with_secret: None,
            overlays_incomplete: false,
            shutdown_after_sleeps: Some(1),
            sleeps: 0,
            prompt_checks: 0,
        };
        let err = native::run_native_fill_secret_paste(secret, &before, &mut ops_shutdown).await.unwrap_err();
        assert_eq!(err.response().failure_stage(), Some(FailureStage::Readback));
        assert_eq!(ops_shutdown.scrubs, 2, "must scrub clipboard immediately on shutdown abort");
        assert_eq!(ops_shutdown.prompt_checks, 1, "must stop polling immediately once shutting_down becomes true");
        assert!(
            ops_shutdown.now.saturating_duration_since(started) < Duration::from_secs(1),
            "must abort well before 5 s PASTE_WAIT: {:?}",
            ops_shutdown.now.saturating_duration_since(started)
        );
    }

    /// The phone's clipboard is not wiped to make room for a secret that may not go out: only an earlier paste's
    /// pending restore is put back before the send, and the cleanup that empties it runs after the send.
    #[tokio::test]
    async fn native_secret_fill_keeps_the_users_clipboard_until_the_secret_went_out() {
        struct ClipboardOps {
            now: Instant,
            clipboard: Option<String>,
            taken_by_send: Vec<Option<String>>,
            events: Vec<&'static str>,
            prompt_once: bool,
            fail_send: bool,
            secret_pending: bool,
        }

        impl native::NativePasteOps for ClipboardOps {
            async fn restore_pasteboard(&mut self) {
                self.events.push("restore");
            }
            async fn scrub_pasteboard(&mut self) {
                self.events.push("scrub");
                if self.secret_pending {
                    self.clipboard = None;
                    self.secret_pending = false;
                }
            }
            async fn send_paste(&mut self, text: &str) -> crate::error::Result<()> {
                self.events.push("send");
                self.taken_by_send.push(self.clipboard.clone());
                if self.fail_send {
                    return Err(Error::action(Delivery::NotSent, FailureStage::Send, "paste not written"));
                }
                self.clipboard = Some(text.to_owned());
                self.secret_pending = true;
                Ok(())
            }
            async fn paste_prompt(
                &mut self,
                _before: &AxScreen,
            ) -> std::result::Result<native::PastePromptCheck, native::AxRetryErr> {
                let allow = self.prompt_once.then_some((200.0, 400.0));
                Ok(native::PastePromptCheck { allow, checked: true, overlays_complete: true })
            }
            async fn snapshot_screen(
                &mut self,
                _overlays: bool,
            ) -> crate::error::Result<std::result::Result<(AxScreen, Tree), native::AxRetryErr>> {
                Ok(Ok(make_screen(vec![ax_el(10, 1, 2, "App", "", false, false, true)])))
            }
            async fn unstick_ax(&mut self, _renewed: &mut bool, _err: &native::AxRetryErr) -> bool {
                false
            }
            async fn tap_prompt(&mut self, _x: f64, _y: f64) -> crate::error::Result<()> {
                self.prompt_once = false;
                Ok(())
            }
            fn now(&self) -> Instant {
                self.now
            }
            async fn sleep(&mut self, dur: Duration) {
                self.now += dur;
            }
        }

        let (before, _) = make_screen(vec![ax_el(10, 1, 2, "App", "", false, false, true)]);
        let secret = "UltraSecretNative#42";
        let note = Some("note the user copied".to_owned());

        // 1. Success: the send still finds the note on the clipboard, which is scrubbed only afterwards.
        let mut ops = ClipboardOps {
            now: Instant::now(),
            clipboard: note.clone(),
            taken_by_send: Vec::new(),
            events: Vec::new(),
            prompt_once: true,
            fail_send: false,
            secret_pending: false,
        };
        native::run_native_fill_secret_paste(secret, &before, &mut ops).await.unwrap();
        assert_eq!(ops.taken_by_send, vec![note.clone()], "the pre-paste cleanup must not empty the clipboard");
        assert_eq!(ops.events, vec!["restore", "send", "scrub"], "only a pending restore is put back before the send");
        assert!(ops.clipboard.is_none(), "the secret must be scrubbed off the clipboard after the paste");

        // 2. The send fails before anything is written: the user's copy is untouched.
        let mut failed = ClipboardOps {
            now: Instant::now(),
            clipboard: note.clone(),
            taken_by_send: Vec::new(),
            events: Vec::new(),
            prompt_once: false,
            fail_send: true,
            secret_pending: false,
        };
        let err = native::run_native_fill_secret_paste(secret, &before, &mut failed).await.unwrap_err();
        assert_eq!(err.response().failure_stage(), Some(FailureStage::Send));
        assert_eq!(failed.taken_by_send, vec![note.clone()], "a fill that fails before the send must not empty it");
        assert_eq!(failed.events, vec!["restore", "send"], "no scrub when the secret never went out");
        assert_eq!(failed.clipboard, note, "the clipboard must still hold what the user copied");
    }
}
