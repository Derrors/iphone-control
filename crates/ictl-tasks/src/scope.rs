//! Task action confirmation and app-scope checks: what each request touches, whether it stays in scope (or always
//! requires human confirmation in a task, like `UninstallApp`), and user confirmation before execution.

use std::sync::Arc;

use serde_json::json;
use tokio::sync::oneshot;

use ictl_protocol::{Request, Response, TouchPhase};

use super::{
    AdmissionKind, Asked, PrivacyPolicy, ProtectedMatch, SecretFieldKind, Task, TaskPermit, UrlSchemeClass,
    blocked_url_message, cancelled, classify_url_scheme, ended_message, refuse,
};

/// The home screen, the lock screen and notifications: always in a task's scope (getting back from elsewhere)
pub(super) const SPRINGBOARD: &str = "com.apple.springboard";
/// Where http(s) links open
pub(super) const SAFARI: &str = "com.apple.mobilesafari";

/// What a request of a task needs checked before it may run ([`scope_check`])
#[derive(Debug, PartialEq)]
pub enum Check {
    /// Launches this app (a name or a bundle ID, to resolve; scoped tasks only)
    Launch(String),
    /// Opens this URL (blocked schemes hard-denied in all tasks; sensitive schemes confirmed in all tasks;
    /// web/other schemes checked against scope in scoped tasks)
    Url(String),
    /// Acts on whatever app is in front (scoped tasks only)
    Foreground,
    /// Runs script in a web page: always asks for human confirmation in any task (scoped or unscoped) once the target
    /// page and its host app are resolved in `Lane::Web` (`Daemon::web_eval`, D31). Scoped tasks fold any out-of-scope
    /// app notice into that same single prompt rather than asking twice.
    Page,
    /// Always asks in a scoped task, regardless of which apps are whitelisted (`InstallApp`); unscoped tasks are not
    /// blocked here
    AlwaysWhenScoped { action: String, detail: String },
    /// Always asks in any task — scoped or unscoped — because the action is destructive and irreversible
    /// (`UninstallApp`)
    Always { action: String, detail: String },
}

/// What a task's action touches, once looked up
#[derive(Debug, PartialEq)]
pub enum Target {
    Launch(String),
    Url(String),
    /// The foreground app's bundle ID; empty when WDA didn't say
    Foreground(String),
    AlwaysWhenScoped {
        action: String,
        detail: String,
    },
    Always {
        action: String,
        detail: String,
    },
}

/// What a request does to task confirmation and app scope. Pressing buttons and quitting apps aren't checked: they are
/// how an agent gets back after the user said no. Every variant is listed (no `_`), so a new request type has to be
/// decided here
pub fn scope_check(req: &Request) -> Option<Check> {
    match req {
        Request::LaunchApp { app } => Some(Check::Launch(app.clone())),
        Request::OpenUrl { url } => Some(Check::Url(url.clone())),
        Request::Tap { .. }
        | Request::TapSequence { .. }
        | Request::ScrollCollect(_)
        | Request::TapElement { .. }
        | Request::LongPress { .. }
        | Request::Swipe { .. }
        | Request::Pinch { .. }
        | Request::TypeText { .. }
        | Request::ReplaceText { .. }
        | Request::FillSecret { .. }
        // refused before this, in `Tasks::admit`: here only in case that ever changes
        | Request::Keys { .. }
        | Request::Touch { phase: TouchPhase::Down | TouchPhase::Move, .. } => Some(Check::Foreground),
        Request::WebEval { .. } => Some(Check::Page),
        Request::InstallApp { path } => Some(Check::AlwaysWhenScoped {
            action: ictl_l10n::tr!("安装 App", "Install an app").into(),
            detail: path.clone(),
        }),
        Request::UninstallApp { app } => Some(Check::Always {
            action: ictl_l10n::tr!("卸载 App（连同它的数据）", "Uninstall an app (with its data)").into(),
            detail: app.clone(),
        }),
        Request::AfcPush { remote_path, .. } => Some(Check::Always {
            action: ictl_l10n::tr!("向设备写入文件（AFC）", "Push file to device (AFC)").into(),
            detail: remote_path.clone(),
        }),
        Request::AfcPull { remote_path, .. } => {
            if ictl_protocol::is_sensitive_afc_pull_path(remote_path) {
                Some(Check::Always {
                    action: ictl_l10n::tr!("从设备相册拉取文件（AFC）", "Pull photo/album file from device (AFC)")
                        .into(),
                    detail: remote_path.clone(),
                })
            } else {
                Some(Check::AlwaysWhenScoped {
                    action: ictl_l10n::tr!("从设备拉取文件（AFC）", "Pull file from device (AFC)").into(),
                    detail: remote_path.clone(),
                })
            }
        }
        Request::Touch { phase: TouchPhase::Prepare | TouchPhase::Up, .. }
        | Request::PressButton { .. }
        | Request::TerminateApp { .. }
        | Request::SelectDevice { .. }
        | Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::Screenshot { .. }
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::ListApps { .. }
        | Request::Settle { .. }
        | Request::AlertCheck
        | Request::ForegroundApp { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::WaitAuth { .. }
        | Request::Daemon
        | Request::Doctor
        | Request::Resign { .. }
        | Request::UnlockReset
        | Request::UnlockResetDevice { .. }
        | Request::SetupStep { .. }
        | Request::WdaForward { .. }
        | Request::PinCurrent { .. }
        | Request::WifiList
        | Request::Wifi { .. }
        | Request::ListDevices { .. }
        | Request::AppLogs { .. }
        | Request::CrashReports { .. }
        | Request::WebTargets
        | Request::Annotate(_)
        | Request::AnnotationEvents
        | Request::TaskOpen { .. }
        | Request::TaskEvents { .. }
        | Request::TaskList
        | Request::TaskControl { .. }
        | Request::TaskAgent
        | Request::TaskCheck
        | Request::TaskStep { .. }
        | Request::TaskStepDone { .. }
        | Request::TaskConfirm { .. }
        | Request::TaskNote { .. }
        | Request::TaskFinish { .. } => None,
    }
}

fn in_scope(scope: &[String], bundle: &str) -> bool {
    bundle.eq_ignore_ascii_case(SPRINGBOARD) || scope.iter().any(|s| s.eq_ignore_ascii_case(bundle))
}

/// `None` when `target` needs no confirmation under `scope` (`Target::Always` and `ConfirmInTask` URLs ask even when
/// `scope` is empty); otherwise what to ask the user `(action, detail)` and the app that approving lets the task into
/// for the rest of it.
pub(super) fn out_of_scope(scope: &[String], target: &Target) -> Option<(String, String, Option<String>)> {
    if let Target::Always { action, detail } = target {
        return Some((action.clone(), detail.clone(), None));
    }
    let within = || ictl_l10n::trf!("任务范围：{}", "Task scope: {}", scope.join(", "));
    if let Target::Url(u) = target
        && let UrlSchemeClass::ConfirmInTask(scheme) = classify_url_scheme(u)
    {
        let action = ictl_l10n::trf!("打开敏感链接（{scheme}:）：{u}", "Open a sensitive link ({scheme}:): {u}");
        let detail = if scope.is_empty() {
            ictl_l10n::tr!(
                "此类链接可能触发拨号、短信、通话、邮件或系统设置跳转；批准仅放行本次。",
                "Links with this scheme can trigger calls, messages, FaceTime, email, or system Settings navigation; approving allows this step only."
            )
            .into()
        } else {
            ictl_l10n::trf!(
                "此类链接可能触发拨号、短信、通话、邮件或系统设置跳转；批准仅放行本次，不会加入任务范围。{}",
                "Links with this scheme can trigger calls, messages, FaceTime, email, or system Settings navigation; approving allows this step only and won't widen the task's scope. {}",
                within()
            )
        };
        return Some((action, detail, None));
    }
    if scope.is_empty() {
        return None;
    }
    match target {
        Target::Launch(b) if !in_scope(scope, b) => Some((
            ictl_l10n::trf!("打开任务范围以外的 App：{b}", "Open an app outside the task's scope: {b}"),
            within(),
            Some(b.clone()),
        )),
        Target::Foreground(b) if b.is_empty() => Some((
            ictl_l10n::tr!("在不知道是哪个 App 的界面上操作", "Act on a screen whose app is unknown").into(),
            within(),
            None,
        )),
        Target::Foreground(b) if !in_scope(scope, b) => Some((
            ictl_l10n::trf!("在任务范围以外的 App 里操作：{b}", "Act in an app outside the task's scope: {b}"),
            within(),
            Some(b.clone()),
        )),
        Target::Url(u) => match classify_url_scheme(u) {
            UrlSchemeClass::Web if in_scope(scope, SAFARI) => None,
            UrlSchemeClass::Web => Some((
                ictl_l10n::trf!("在 Safari 里打开链接：{u}", "Open a link in Safari: {u}"),
                within(),
                Some(SAFARI.into()),
            )),
            UrlSchemeClass::ConfirmInTask(_) => unreachable!("handled above"),
            // An app's own scheme…: which app it opens, and what it starts there, isn't known
            UrlSchemeClass::Other(_) | UrlSchemeClass::Blocked { .. } => Some((
                ictl_l10n::trf!("打开链接：{u}", "Open the link {u}"),
                ictl_l10n::trf!(
                    "不知道它会打开哪个 App、在那里做什么。{}",
                    "Which app it opens, and what it does there, isn't known. {}",
                    within()
                ),
                None,
            )),
        },
        Target::AlwaysWhenScoped { action, detail } => Some((action.clone(), detail.clone(), None)),
        Target::Always { .. } => unreachable!("handled above"),
        Target::Launch(_) | Target::Foreground(_) => None,
    }
}

impl Task {
    /// Whether the task is limited to some apps
    pub fn scoped(&self) -> bool {
        !self.lock().scope.is_empty()
    }

    /// Snapshot of the bundle IDs currently in this task's app scope (empty when unscoped).
    pub fn scope(&self) -> Vec<String> {
        self.lock().scope.clone()
    }

    /// The privacy guard policy attached to this task.
    pub fn privacy_policy(&self) -> &PrivacyPolicy {
        &self.privacy_policy
    }

    /// Whether `bundle_id` has been explicitly approved for protected-app access in this task's lifetime
    /// (in-memory only; never persisted across tasks or daemon restarts).
    pub fn is_protected_approved(&self, bundle_id: &str) -> bool {
        self.lock().protected_approved.iter().any(|b| b.eq_ignore_ascii_case(bundle_id))
    }

    /// Records `bundle_id` as approved for protected-app access in this task's lifetime only (never widens `scope`,
    /// never persisted to disk). Restricted to `pub(crate)` so only confirmed witness gates can update it.
    pub(crate) fn approve_protected(&self, bundle_id: &str) {
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut st = self.lock();
        if !st.protected_approved.iter().any(|b| b.eq_ignore_ascii_case(trimmed)) {
            st.protected_approved.push(trimmed.to_ascii_lowercase());
        }
    }

    fn unapproved_protected(&self, st: &crate::TaskState, bundle_id: &str) -> Option<ProtectedMatch> {
        let matched = self.privacy_policy.match_bundle(bundle_id)?;
        if st.protected_approved.iter().any(|b| b.eq_ignore_ascii_case(&matched.bundle_id)) {
            None
        } else {
            Some(matched)
        }
    }

    /// Whether `target` is within the scope now, without asking anyone.
    /// Blocked/obfuscated URL schemes are never within scope, whether or not `--app` is set.
    pub fn within_scope(&self, target: &Target) -> bool {
        if let Target::Url(u) = target
            && matches!(classify_url_scheme(u), UrlSchemeClass::Blocked { .. })
        {
            return false;
        }
        out_of_scope(&self.lock().scope, target).is_none()
    }

    /// Before an action of a task: allowed actions go on; out-of-scope actions (for scoped tasks), unapproved
    /// protected apps (`1A`), and always-confirm destructive actions (`Target::Always`, sensitive URLs, even for
    /// unscoped tasks) wait for the user. When a scoped action also targets an unapproved protected app, both notices
    /// merge into ONE confirmation prompt and approval updates both `scope` and `protected_approved` atomically.
    ///
    /// Restricted to `pub(crate)` (`A6-a`) so downstream callers must obtain a verified [`TaskPermit`] /
    /// [`PageEvalPermit`] / [`SensitivePermit`] / [`crate::PrivacyPermit`] through the compile-time witness gates
    /// rather than calling this raw.
    pub(crate) async fn check_scope(
        &self,
        target: &Target,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<bool, Response> {
        // Defense-in-depth: never prompt for or admit a blocked/obfuscated URL scheme even if called directly.
        if let Target::Url(u) = target
            && let UrlSchemeClass::Blocked { scheme, malformed } = classify_url_scheme(u)
        {
            return Err(refuse(&blocked_url_message(&scheme, malformed)));
        }
        let ask = {
            let st = self.lock();
            let scope_str = st.scope.join(", ");
            let scope_ask = out_of_scope(&st.scope, target);
            let prot_match = match target {
                Target::Launch(b) | Target::Foreground(b) if !b.is_empty() => self.unapproved_protected(&st, b),
                _ => None,
            };
            match (scope_ask, prot_match) {
                (None, None) => None,
                (Some((action, detail, adds_scope)), None) => Some((action, detail, adds_scope, None, scope_str)),
                (None, Some(pm)) => {
                    let (verb_zh, verb_en) = match target {
                        Target::Launch(_) => ("打开受保护应用", "Open a protected app"),
                        _ => ("在受保护应用里操作", "Act in a protected app"),
                    };
                    let (action, detail) = pm.task_prompt(verb_zh, verb_en, None, true);
                    Some((action, detail, None, Some(pm.bundle_id), scope_str))
                }
                (Some((_, _, adds_scope)), Some(pm)) => {
                    let within = ictl_l10n::trf!("任务范围：{scope_str}", "Task scope: {scope_str}");
                    let (verb_zh, verb_en) = match target {
                        Target::Launch(_) => {
                            ("打开任务范围以外的受保护应用", "Open a protected app outside task scope")
                        }
                        _ => ("在任务范围以外的受保护应用里操作", "Act in a protected app outside task scope"),
                    };
                    let (action, detail) = pm.task_prompt(verb_zh, verb_en, Some(&within), true);
                    Some((action, detail, adds_scope, Some(pm.bundle_id), scope_str))
                }
            }
        };
        let Some((action, detail, adds_scope, adds_protected, scope)) = ask else { return Ok(false) };
        let action_gate = scope.is_empty()
            || adds_protected.is_some()
            || matches!(target, Target::Always { .. } | Target::AlwaysWhenScoped { .. })
            || matches!(target, Target::Url(u) if matches!(classify_url_scheme(u), UrlSchemeClass::ConfirmInTask(_)));
        self.confirm_scope_prompt(&action, &detail, adds_scope, adds_protected, &scope, action_gate, step, gone).await
    }

    /// URL-specific scope + privacy check used by [`UrlGate::confirm`].
    ///
    /// Returns `(waited, one_shot_protected_bundle)`:
    /// - For `ConfirmInTask` sensitive URLs targeting a protected app, folds the protected category into the single
    ///   confirmation card and returns `Some(bundle_id)` as a single-request one-shot approval without mutating
    ///   `task.scope` or `task.protected_approved`.
    /// - For normal URLs (`Web`/`Other`) resolving to an unapproved protected app, merges scope + privacy into one
    ///   prompt and atomically updates `protected_approved` (and `scope` if applicable) on approval.
    pub(crate) async fn check_url_scope(
        &self,
        url: &str,
        resolved_bundle: Option<&str>,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(bool, Option<String>), Response> {
        let class = classify_url_scheme(url);
        if let UrlSchemeClass::Blocked { scheme, malformed } = class {
            return Err(refuse(&blocked_url_message(&scheme, malformed)));
        }
        let target = Target::Url(url.to_owned());
        let candidate_bundle = resolved_bundle
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| matches!(class, UrlSchemeClass::Web).then_some(SAFARI));

        let ask = {
            let st = self.lock();
            let scope_str = st.scope.join(", ");
            let scope_ask = out_of_scope(&st.scope, &target);
            let prot_match = candidate_bundle.and_then(|b| self.unapproved_protected(&st, b));
            match (class, scope_ask, prot_match) {
                (UrlSchemeClass::ConfirmInTask(_), Some((action, mut detail, _)), Some(pm)) => {
                    let note = ictl_l10n::trf!(
                        " 目标应用 {} 属于受保护的{}。",
                        " Target app {} is a protected {}.",
                        pm.bundle_id,
                        pm.category.label()
                    );
                    detail.push_str(&note);
                    Some((action, detail, None, None, Some(pm.bundle_id), scope_str, true))
                }
                (UrlSchemeClass::ConfirmInTask(_), Some((action, detail, _)), None) => {
                    Some((action, detail, None, None, None, scope_str, true))
                }
                (UrlSchemeClass::ConfirmInTask(_), None, _) => unreachable!("ConfirmInTask always prompts"),
                (_, None, None) => None,
                (_, Some((action, detail, adds_scope)), None) => {
                    Some((action, detail, adds_scope, None, None, scope_str, false))
                }
                (_, None, Some(pm)) => {
                    let action = ictl_l10n::trf!(
                        "打开受保护应用（{}：{}）的链接：{url}",
                        "Open link in protected app ({}: {}): {url}",
                        pm.category.label(),
                        pm.bundle_id
                    );
                    let detail = ictl_l10n::trf!(
                        "此链接会打开受保护的{}（{}）。批准后仅在本次任务内有效，不会记住，也不跨任务继承。",
                        "This link opens a protected {} ({}). Approving allows it for this task only — not remembered across tasks.",
                        pm.category.label(),
                        pm.bundle_id
                    );
                    Some((action, detail, None, Some(pm.bundle_id), None, scope_str, true))
                }
                (_, Some((_, _, adds_scope)), Some(pm)) => {
                    let within = ictl_l10n::trf!("任务范围：{scope_str}", "Task scope: {scope_str}");
                    let action = ictl_l10n::trf!(
                        "打开受保护应用（{}：{}，且在任务范围外）的链接：{url}",
                        "Open link in protected app ({}: {}, outside task scope): {url}",
                        pm.category.label(),
                        pm.bundle_id
                    );
                    let detail = if adds_scope.is_some() {
                        ictl_l10n::trf!(
                            "此链接会打开受保护的{}（{}），且在当前任务范围外。批准后仅在本次任务内有效（不会记住），同时将其加入本次任务范围。{within}",
                            "This link opens a protected {} ({}) outside the task's scope. Approving allows it for this task only (not remembered) and adds it to this task's scope. {within}",
                            pm.category.label(),
                            pm.bundle_id
                        )
                    } else {
                        ictl_l10n::trf!(
                            "此链接会打开受保护的{}（{}），且在当前任务范围外。批准后仅在本次任务内有效（不会记住），不会将其加入任务范围。{within}",
                            "This link opens a protected {} ({}) outside the task's scope. Approving allows it for this task only (not remembered) and won't widen the task's scope. {within}",
                            pm.category.label(),
                            pm.bundle_id
                        )
                    };
                    Some((action, detail, adds_scope, Some(pm.bundle_id), None, scope_str, true))
                }
            }
        };

        let Some((action, detail, adds_scope, adds_protected, one_shot, scope, action_gate)) = ask else {
            return Ok((false, None));
        };
        let asked = self
            .confirm_scope_prompt(&action, &detail, adds_scope, adds_protected, &scope, action_gate, step, gone)
            .await?;
        Ok((asked, one_shot))
    }

    #[allow(clippy::too_many_arguments)]
    async fn confirm_scope_prompt(
        &self,
        action: &str,
        detail: &str,
        adds_scope: Option<String>,
        adds_protected: Option<String>,
        scope: &str,
        action_gate: bool,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<bool, Response> {
        match self.ask_user(action, detail, step, gone).await {
            Asked::Approved => {
                if adds_scope.is_some() || adds_protected.is_some() {
                    let mut st = self.lock();
                    if let Some(a) = adds_scope
                        && !in_scope(&st.scope, &a)
                    {
                        st.scope.push(a.clone());
                        // the task's apps as they are now: history, replay and restart recovery all read it here
                        let apps = st.scope.clone();
                        self.emit(&mut st, "scope", json!({"apps": apps, "added": a}));
                    }
                    if let Some(p) = adds_protected {
                        let trimmed = p.trim();
                        if !trimmed.is_empty() && !st.protected_approved.iter().any(|b| b.eq_ignore_ascii_case(trimmed))
                        {
                            st.protected_approved.push(trimmed.to_ascii_lowercase());
                        }
                    }
                }
                Ok(true)
            }
            Asked::Rejected => Err({
                if let Some(s) = step {
                    self.lock().declined.push(s);
                }
                let msg = if action_gate {
                    ictl_l10n::trf!(
                        "用户不同意执行（{action}），这一步没有执行。不要再尝试这一步，改用其他办法继续，或结束任务并说明原因",
                        "The user didn't allow this action ({action}); this step wasn't done. Don't retry it — continue another way, or finish the task and say why"
                    )
                } else {
                    ictl_l10n::trf!(
                        "用户不同意超出任务范围（{action}），这一步没有执行。回到任务范围内的 App（{scope}）再继续，做不到就结束任务并说明原因",
                        "The user didn't allow going outside the task's scope ({action}); this step wasn't done. Go back to an app within the scope ({scope}) and carry on there, or if you can't, finish and say why"
                    )
                };
                refuse(&msg)
            }),
            Asked::TimedOut(secs) => Err({
                if let Some(s) = step {
                    self.lock().declined.push(s);
                }
                let msg = if action_gate {
                    ictl_l10n::trf!(
                        "确认超时（{secs} 秒无人回复），已自动拒绝执行（{action}），这一步没有执行。不要自动重试，向用户说明原因或改用其他办法继续",
                        "Confirmation timed out after {secs} s with no answer; automatically denied ({action}), and this step wasn't done. Don't retry automatically — explain to the user or continue another way"
                    )
                } else {
                    ictl_l10n::trf!(
                        "确认超时（{secs} 秒无人回复），已自动拒绝超出任务范围（{action}），这一步没有执行。不要自动重试，回到任务范围内的 App（{scope}）继续，做不到就结束任务并说明原因",
                        "Confirmation timed out after {secs} s with no answer; going outside the task's scope ({action}) was automatically denied, and this step wasn't done. Don't retry automatically — return to an app within the scope ({scope}), or finish and say why"
                    )
                };
                refuse(&msg)
            }),
            Asked::Ended => Err(refuse(ended_message())),
            Asked::Gone => Err(cancelled()),
            Asked::Said(r) => Err(r),
        }
    }
}

/// Which execution-time sensitive-target check a request requires in `Lane::Device` (`A6-a`, `1A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensitiveCheck {
    /// Coordinate-based touch/gesture (`Tap`, `LongPress`, `Touch::Down`, `Swipe`, `TapSequence`): inspected against
    /// the live element tree before entering `Daemon::dispatch`.
    Coordinates,
    /// Named element lookup (`TapElement`): inspected inside `Daemon::tap_element` once the live target element is
    /// resolved.
    NamedElement,
    /// Text input (`TypeText`, `ReplaceText`): inspected against the live focused field (`SecureTextField` /
    /// `OneTimeCode` / password field) before typing when privacy guard is enabled (`1A`).
    TextInput,
    /// Opaque secret fill (`FillSecret`): requires zero-plaintext human confirmation inside an AI task when privacy
    /// guard is enabled (`1C`).
    SecretFill,
}

/// Classifies whether a request requires an execution-time sensitive-button or password/OTP input check (`A6-a`, `1A`).
/// Every [`Request`] variant is listed explicitly (no `_`), so any new touch/tap/typing request must be classified here.
pub fn sensitive_check(req: &Request) -> Option<SensitiveCheck> {
    match req {
        Request::Tap { .. }
        | Request::LongPress { .. }
        | Request::Touch { phase: TouchPhase::Down, .. }
        | Request::Swipe { .. }
        | Request::Pinch { .. }
        | Request::TapSequence { .. } => Some(SensitiveCheck::Coordinates),
        Request::TapElement { .. } => Some(SensitiveCheck::NamedElement),
        Request::TypeText { .. } | Request::ReplaceText { .. } => Some(SensitiveCheck::TextInput),
        Request::FillSecret { .. } => Some(SensitiveCheck::SecretFill),
        Request::Touch { phase: TouchPhase::Prepare | TouchPhase::Move | TouchPhase::Up, .. }
        | Request::Keys { .. }
        | Request::PressButton { .. }
        | Request::LaunchApp { .. }
        | Request::TerminateApp { .. }
        | Request::OpenUrl { .. }
        | Request::InstallApp { .. }
        | Request::UninstallApp { .. }
        | Request::AfcPull { .. }
        | Request::AfcPush { .. }
        | Request::ScrollCollect(_)
        | Request::SelectDevice { .. }
        | Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::Screenshot { .. }
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::ListApps { .. }
        | Request::Settle { .. }
        | Request::AlertCheck
        | Request::ForegroundApp { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::WaitAuth { .. }
        | Request::Daemon
        | Request::Doctor
        | Request::Resign { .. }
        | Request::UnlockReset
        | Request::UnlockResetDevice { .. }
        | Request::SetupStep { .. }
        | Request::WdaForward { .. }
        | Request::PinCurrent { .. }
        | Request::WifiList
        | Request::Wifi { .. }
        | Request::ListDevices { .. }
        | Request::AppLogs { .. }
        | Request::CrashReports { .. }
        | Request::WebTargets
        | Request::WebEval { .. }
        | Request::Annotate(_)
        | Request::AnnotationEvents
        | Request::TaskOpen { .. }
        | Request::TaskEvents { .. }
        | Request::TaskList
        | Request::TaskControl { .. }
        | Request::TaskAgent
        | Request::TaskCheck
        | Request::TaskStep { .. }
        | Request::TaskStepDone { .. }
        | Request::TaskConfirm { .. }
        | Request::TaskNote { .. }
        | Request::TaskFinish { .. } => None,
    }
}

/// Borrowed queue-recheck token accepted by [`crate::Tasks::still`], obtainable only from a verified [`TaskPermit`]
/// or a [`PendingPageEvalGate`] — never from an unresolved [`PendingAdmission`] (`A6-a`).
///
/// ```compile_fail,E0451
/// use ictl_tasks::TaskQueueCheck;
/// let _ = TaskQueueCheck { kind: panic!() };
/// ```
#[derive(Clone, Copy)]
pub struct TaskQueueCheck<'a> {
    kind: &'a AdmissionKind,
}

impl<'a> TaskQueueCheck<'a> {
    pub(crate) fn new(kind: &'a AdmissionKind) -> Self {
        Self { kind }
    }

    pub(crate) fn kind(self) -> &'a AdmissionKind {
        self.kind
    }

    /// Live progressive safety control mode of the underlying task, or `ControlMode::Drive` for non-task / supervisor
    /// calls. Consulted after acquiring locks so dynamic mode downgrades while queued or paused are never bypassed.
    pub fn actor_mode(self) -> ictl_protocol::ControlMode {
        match self.kind {
            AdmissionKind::Actor(t) => t.mode(),
            AdmissionKind::Free | AdmissionKind::Supervisor => ictl_protocol::ControlMode::Drive,
        }
    }
}

/// Unresolved admission token returned by [`crate::Tasks::admit`] (`A6-a`).
///
/// Cannot be used to execute a request or call [`crate::Tasks::still`] until consumed via [`Self::next_gate`] and any
/// required [`GateStep`] confirmation succeeds inside `ictl-tasks`, yielding a verified [`TaskPermit`] (or
/// [`PendingPageEvalGate`] for AI-task `Request::WebEval`).
///
/// ```compile_fail,E0308
/// use ictl_tasks::{PendingAdmission, Tasks};
/// fn skip_gate(tasks: &Tasks, pending: PendingAdmission, req: &ictl_protocol::Request) {
///     let _ = tasks.still(pending, req);
/// }
/// ```
#[must_use = "must advance PendingAdmission via next_gate() to obtain a verified TaskPermit witness"]
pub struct PendingAdmission {
    kind: AdmissionKind,
    check: Option<Check>,
}

impl PendingAdmission {
    pub(crate) fn new(kind: AdmissionKind, req: &Request) -> Self {
        let check = match &kind {
            AdmissionKind::Actor(_) => scope_check(req),
            AdmissionKind::Free | AdmissionKind::Supervisor => None,
        };
        Self { kind, check }
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> &AdmissionKind {
        &self.kind
    }

    /// Control mode of the active task executing this request, or `ControlMode::Drive` for non-task / supervisor calls.
    pub fn actor_mode(&self) -> ictl_protocol::ControlMode {
        match &self.kind {
            AdmissionKind::Actor(t) => t.mode(),
            AdmissionKind::Free | AdmissionKind::Supervisor => ictl_protocol::ControlMode::Drive,
        }
    }

    /// Consumes this pending admission into a zero-side-effect [`DryRunPermit`] for `dry_run` rehearsals.
    ///
    /// A [`DryRunPermit`] cannot be converted into a [`TaskPermit`], [`PageEvalPermit`], or [`SensitivePermit`],
    /// structurally preventing `dry_run` paths from entering mutating execution lanes.
    pub fn into_dry_run(self) -> DryRunPermit {
        DryRunPermit { kind: self.kind }
    }

    /// Consumes this pending token and returns either an immediately verified [`TaskPermit`] (for non-task, exempt, or
    /// unscoped non-unconditional requests), an immediate hard refusal (`GateStep::Refused`, e.g. blocked/obfuscated
    /// URL schemes), or the mandatory confirmation obligation that must complete before a [`TaskPermit`] or
    /// [`PageEvalPermit`] witness is minted.
    pub fn next_gate(self) -> GateStep {
        let AdmissionKind::Actor(task) = self.kind else {
            return GateStep::Admitted(TaskPermit::new(self.kind, false));
        };
        let Some(check) = self.check else {
            return GateStep::Admitted(TaskPermit::new(AdmissionKind::Actor(task), false));
        };
        match check {
            Check::Always { action, detail } => {
                let action = if let Some(pm) = task.privacy_policy.match_bundle(&detail) {
                    ictl_l10n::trf!("{action}（受保护{}）", "{action} (protected {})", pm.category.label())
                } else {
                    action
                };
                GateStep::Confirm(ScopeGate::Always(AlwaysGate { task, target: Target::Always { action, detail } }))
            }
            Check::Page => GateStep::DeferPageEval(PendingPageEvalGate { kind: AdmissionKind::Actor(task) }),
            Check::Url(url) => match classify_url_scheme(&url) {
                UrlSchemeClass::Blocked { scheme, malformed } => {
                    GateStep::Refused(refuse(&blocked_url_message(&scheme, malformed)))
                }
                UrlSchemeClass::ConfirmInTask(_) => GateStep::Confirm(ScopeGate::Url(UrlGate { task, url })),
                UrlSchemeClass::Web | UrlSchemeClass::Other(_) => {
                    if task.scoped() {
                        GateStep::Confirm(ScopeGate::Url(UrlGate { task, url }))
                    } else {
                        GateStep::Admitted(TaskPermit::new(AdmissionKind::Actor(task), false))
                    }
                }
            },
            _ if !task.scoped() => GateStep::Admitted(TaskPermit::new(AdmissionKind::Actor(task), false)),
            Check::AlwaysWhenScoped { action, detail } => GateStep::Confirm(ScopeGate::AlwaysWhenScoped(AlwaysGate {
                task,
                target: Target::AlwaysWhenScoped { action, detail },
            })),
            Check::Launch(app) => GateStep::Confirm(ScopeGate::Launch(LaunchGate { task, app })),
            Check::Foreground => GateStep::Confirm(ScopeGate::Foreground(ForegroundGate { task })),
        }
    }
}

/// Zero-side-effect admission witness for `dry_run` rehearsals (`2E`).
///
/// Permits queue re-checking (`queue_check`) and read-only privacy inspection (`privacy_gate`) while making it
/// structurally impossible to obtain a [`TaskPermit`], [`PageEvalPermit`], or [`SensitivePermit`] for mutating lanes.
pub struct DryRunPermit {
    kind: AdmissionKind,
}

impl DryRunPermit {
    /// The active task rehearsing this request, or `None` for non-task / supervisor callers.
    pub fn actor(&self) -> Option<&Arc<Task>> {
        match &self.kind {
            AdmissionKind::Actor(t) => Some(t),
            AdmissionKind::Free | AdmissionKind::Supervisor => None,
        }
    }

    /// Whether no task restricts this request (`Free`).
    pub fn is_free(&self) -> bool {
        matches!(self.kind, AdmissionKind::Free)
    }

    /// Whether this request belongs to the active AI task (`Actor`).
    pub fn is_actor(&self) -> bool {
        matches!(self.kind, AdmissionKind::Actor(_))
    }

    /// Whether a human supervisor is acting (`Supervisor`).
    pub fn is_supervisor(&self) -> bool {
        matches!(self.kind, AdmissionKind::Supervisor)
    }

    /// Borrows a [`TaskQueueCheck`] for [`crate::Tasks::still`] / `lock_admitted_timed`.
    pub fn queue_check(&self) -> TaskQueueCheck<'_> {
        TaskQueueCheck::new(&self.kind)
    }

    /// Evaluates [`crate::PrivacyPolicy`] for read-only rehearsal inspection (never mutating `protected_approved`).
    pub fn privacy_gate<'a>(
        &'a self,
        req: &Request,
        policy: &'a PrivacyPolicy,
        exempt_caller: bool,
    ) -> crate::PrivacyGate<'a> {
        if !policy.enabled {
            return crate::PrivacyGate::Exempt(crate::PrivacyPermit::mint());
        }
        let task = match &self.kind {
            AdmissionKind::Supervisor => return crate::PrivacyGate::Exempt(crate::PrivacyPermit::mint()),
            AdmissionKind::Free if exempt_caller => return crate::PrivacyGate::Exempt(crate::PrivacyPermit::mint()),
            AdmissionKind::Free => None,
            AdmissionKind::Actor(task) => Some(task.as_ref()),
        };
        match crate::privacy_check(req) {
            None => crate::PrivacyGate::Exempt(crate::PrivacyPermit::mint()),
            Some(check) => crate::PrivacyGate::Check { check, pending: crate::PendingPrivacy::new(policy, task, None) },
        }
    }
}

/// Next mandatory step required to convert a [`PendingAdmission`] into a verified execution witness (`A6-a`).
#[must_use = "must complete GateStep to obtain a verified execution witness"]
pub enum GateStep {
    /// Request needs no pre-execution scope/destructive confirmation; already minted as a verified [`TaskPermit`].
    Admitted(TaskPermit),
    /// Request is hard-denied preflight without showing a confirmation prompt (e.g. dangerous/obfuscated URL scheme).
    Refused(Response),
    /// Request must complete [`ScopeGate`] confirmation before a [`TaskPermit`] witness is minted.
    Confirm(ScopeGate),
    /// `Request::WebEval` inside an AI task (`D31`): NEVER mints a regular [`TaskPermit`]; must resolve page identity
    /// in `Lane::Web`, confirm via [`PendingPageEvalGate::confirm`], and verify via [`ApprovedPageEval::verify`] to
    /// obtain a single-use [`PageEvalPermit`].
    DeferPageEval(PendingPageEvalGate),
}

/// Typed pre-execution confirmation obligation inside [`GateStep::Confirm`].
///
/// Each variant carries the exact check class computed from [`scope_check`], preventing a caller from substituting a
/// different [`Target`] (e.g. passing an in-scope app for an `UninstallApp` request).
#[must_use = "must confirm ScopeGate to obtain a verified TaskPermit witness"]
pub enum ScopeGate {
    /// Unconditional destructive confirmation (`UninstallApp`), required in both scoped and unscoped tasks.
    Always(AlwaysGate),
    /// Scoped unconditional confirmation (`InstallApp`), required whenever the task has an app scope.
    AlwaysWhenScoped(AlwaysGate),
    /// URL navigation confirmation (`OpenUrl`): sensitive schemes in any task, or scope-checked URLs in scoped tasks.
    Url(UrlGate),
    /// Scoped app launch confirmation (`LaunchApp`): resolve [`LaunchGate::app`] to a bundle ID, then confirm.
    Launch(LaunchGate),
    /// Scoped foreground action confirmation (`Tap`, `Swipe`, `TypeText`, etc.): read the frontmost bundle ID, then
    /// confirm.
    Foreground(ForegroundGate),
}

/// Move-only witness obligation for an unconditional (`Always`) or scoped-unconditional (`AlwaysWhenScoped`) action.
#[must_use]
pub struct AlwaysGate {
    task: Arc<Task>,
    target: Target,
}

impl AlwaysGate {
    /// Waits for human approval and mints a verified [`TaskPermit`] witness only on approval.
    pub async fn confirm(
        self,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(TaskPermit, bool), Response> {
        let asked = self.task.check_scope(&self.target, step, gone).await?;
        Ok((TaskPermit::new(AdmissionKind::Actor(self.task), false), asked))
    }
}

/// Move-only witness obligation for `OpenUrl` inside a task.
#[must_use]
pub struct UrlGate {
    task: Arc<Task>,
    url: String,
}

impl UrlGate {
    /// The owning AI task for pre-confirmation system guards (e.g., `call_guard` pausing the task on incoming call).
    pub fn task(&self) -> &Task {
        &self.task
    }

    /// The URL requested by `Request::OpenUrl`, so the caller can resolve its target app bundle via `app_for_url`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Checks the URL (and its resolved target bundle ID, if known) against the task's scope and privacy policy
    /// (asking the user once if needed) and mints a verified [`TaskPermit`].
    pub async fn confirm(
        self,
        resolved_bundle_id: Option<String>,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(TaskPermit, bool), Response> {
        let (asked, one_shot) = self.task.check_url_scope(&self.url, resolved_bundle_id.as_deref(), step, gone).await?;
        Ok((TaskPermit::new_with_one_shot(AdmissionKind::Actor(self.task), false, one_shot), asked))
    }
}

/// Move-only witness obligation for `LaunchApp` inside a scoped task.
#[must_use]
pub struct LaunchGate {
    task: Arc<Task>,
    app: String,
}

impl LaunchGate {
    /// The owning AI task for pre-confirmation system guards (e.g., `call_guard` pausing the task on incoming call).
    pub fn task(&self) -> &Task {
        &self.task
    }

    /// The app name or bundle ID requested by `Request::LaunchApp`, to resolve under the device lock before confirming.
    pub fn app(&self) -> &str {
        &self.app
    }

    /// Checks `resolved_bundle_id` against the task's scope (asking the user if outside scope) and mints [`TaskPermit`].
    pub async fn confirm(
        self,
        resolved_bundle_id: String,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(TaskPermit, bool), Response> {
        let asked = self.task.check_scope(&Target::Launch(resolved_bundle_id), step, gone).await?;
        Ok((TaskPermit::new(AdmissionKind::Actor(self.task), false), asked))
    }
}

/// Move-only witness obligation for foreground actions inside a scoped task.
#[must_use]
pub struct ForegroundGate {
    task: Arc<Task>,
}

impl ForegroundGate {
    /// The owning AI task for pre-confirmation system guards (e.g., `call_guard` pausing the task on incoming call).
    pub fn task(&self) -> &Task {
        &self.task
    }

    /// Checks `foreground_bundle_id` (empty string when unknown) against the task's scope and mints [`TaskPermit`],
    /// automatically recording `unknown_foreground_approved` inside the sealed witness when the user approved an
    /// unidentified screen.
    pub async fn confirm(
        self,
        foreground_bundle_id: String,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(TaskPermit, bool), Response> {
        let is_unknown = foreground_bundle_id.is_empty();
        let asked = self.task.check_scope(&Target::Foreground(foreground_bundle_id), step, gone).await?;
        Ok((TaskPermit::new(AdmissionKind::Actor(self.task), asked && is_unknown), asked))
    }
}

/// Sealed witness token for `Request::WebEval` inside an AI task (`D31` + `A6-a`).
///
/// Deliberately NEVER converts into a regular [`TaskPermit`], so an unconfirmed AI-task `Check::Page` request cannot
/// be passed into `Lane::Device`, `Lane::Apart`, `Lane::Install`, `Lane::Resign`, `Lane::Doctor`, or `WebTargets`.
/// It can only borrow [`TaskQueueCheck`] for queue/lock re-checks and mint an [`ApprovedPageEval`] via
/// [`Self::confirm`], which round 2 must exchange for a single-use [`PageEvalPermit`] via [`ApprovedPageEval::verify`].
///
/// ```compile_fail,E0308
/// use ictl_tasks::{PendingPageEvalGate, TaskPermit};
/// fn regular_lane(_permit: &TaskPermit) {}
/// fn misroute(page_gate: PendingPageEvalGate) {
///     regular_lane(&page_gate);
/// }
/// ```
#[must_use]
pub struct PendingPageEvalGate {
    kind: AdmissionKind,
}

impl PendingPageEvalGate {
    /// The active AI task executing this `WebEval` request (for step accounting).
    pub fn actor(&self) -> &Arc<Task> {
        let AdmissionKind::Actor(task) = &self.kind else {
            unreachable!("PendingPageEvalGate is only constructed for AdmissionKind::Actor")
        };
        task
    }

    /// Task metadata for formatting the confirmation prompt (scope check, app labels).
    pub fn task(&self) -> &Task {
        self.actor()
    }

    /// Borrows a [`TaskQueueCheck`] for `Tasks::still` / `lock_admitted` / `preflight_task_check` in `Lane::Web`
    /// without ever exposing a [`TaskPermit`].
    pub fn queue_check(&self) -> TaskQueueCheck<'_> {
        TaskQueueCheck::new(&self.kind)
    }

    /// Asks the user to approve evaluating JavaScript on `expected_identity` and returns a sealed
    /// [`ApprovedPageEval`] only on approval; round 2 must still call [`ApprovedPageEval::verify`] to mint a
    /// [`PageEvalPermit`].
    pub async fn confirm<Id: Eq>(
        &self,
        expected_identity: Id,
        action: String,
        detail: String,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<ApprovedPageEval<Id>, Response> {
        let target = Target::Always { action, detail };
        self.task().check_scope(&target, step, gone).await?;
        Ok(ApprovedPageEval { expected: expected_identity })
    }
}

/// Single-use, non-cloneable witness proving a specific `Request::WebEval` is authorized to execute JavaScript
/// (`D31` + `A6-a`).
///
/// ```compile_fail,E0451
/// use ictl_tasks::PageEvalPermit;
/// let _ = PageEvalPermit { _sealed: () };
/// ```
///
/// ```compile_fail,E0599
/// use ictl_tasks::PageEvalPermit;
/// fn duplicate(p: PageEvalPermit) {
///     let _ = p.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct PageEvalPermit {
    _sealed: (),
}

impl PageEvalPermit {
    pub(crate) fn mint() -> Self {
        Self { _sealed: () }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_permit() -> Self {
        Self::mint()
    }
}

/// Sealed proof that the user approved one specific `WebEval` target identity `Id` (`D31` + `A6-a`).
///
/// Cannot be used to execute JavaScript directly: the caller MUST re-pick the live page on round 2 and call
/// [`Self::verify`] to confirm `current == expected`, which exchanges this proof for a single-use [`PageEvalPermit`].
///
/// ```compile_fail,E0451
/// use ictl_tasks::ApprovedPageEval;
/// let _ = ApprovedPageEval { expected: 1u64 };
/// ```
#[derive(Debug)]
#[must_use]
pub struct ApprovedPageEval<Id> {
    expected: Id,
}

impl<Id: Eq> ApprovedPageEval<Id> {
    /// Verifies that the re-picked live page identity `current` still matches the approved identity, minting a
    /// single-use [`PageEvalPermit`] on match or returning the original `expected` identity on drift for diagnostics.
    pub fn verify(self, current: &Id) -> Result<PageEvalPermit, Id> {
        if self.expected == *current { Ok(PageEvalPermit::mint()) } else { Err(self.expected) }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_approved(expected: Id) -> Self {
        Self { expected }
    }
}

/// Single-use, non-cloneable witness proving an action in `Lane::Device` cleared sensitive-button checks (`A6-a`).
///
/// ```compile_fail,E0451
/// use ictl_tasks::SensitivePermit;
/// let _ = SensitivePermit { _sealed: () };
/// ```
///
/// ```compile_fail,E0599
/// use ictl_tasks::SensitivePermit;
/// fn duplicate(p: SensitivePermit) {
///     let _ = p.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct SensitivePermit {
    _sealed: (),
}

impl SensitivePermit {
    pub(crate) fn mint() -> Self {
        Self { _sealed: () }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_permit() -> Self {
        Self::mint()
    }
}

/// Sealed proof that the user approved one specific flagged sensitive target fingerprint `Id` (`A6-a`).
///
/// Round 2 must re-inspect the live screen and call [`Self::verify`] to confirm the target has not drifted before
/// exchanging it for a single-use [`SensitivePermit`].
///
/// ```compile_fail,E0451
/// use ictl_tasks::ApprovedSensitive;
/// let _ = ApprovedSensitive { expected: "tap" };
/// ```
#[derive(Debug)]
#[must_use]
pub struct ApprovedSensitive<Id> {
    expected: Id,
}

impl<Id: Eq> ApprovedSensitive<Id> {
    /// Verifies that the live sensitive target fingerprint `current` matches the approved fingerprint, minting a
    /// single-use [`SensitivePermit`] on match or returning `Err(self)` on drift so the caller re-confirms.
    pub fn verify(self, current: &Id) -> Result<SensitivePermit, Self> {
        if self.expected == *current { Ok(SensitivePermit::mint()) } else { Err(self) }
    }
}

/// Execution-time sensitive-button check handle for a guarded AI task (`A6-a`).
#[must_use]
pub struct PendingSensitive<'a> {
    task: &'a Task,
}

impl<'a> PendingSensitive<'a> {
    pub(crate) fn new(task: &'a Task) -> Self {
        Self { task }
    }

    /// Mints a [`SensitivePermit`] once live element-tree inspection confirmed no sensitive target was hit (or the
    /// device/route cannot be checked and downstream returns its normal error).
    pub fn allow_clean(self) -> SensitivePermit {
        SensitivePermit::mint()
    }

    /// Asks the user to approve the flagged sensitive target `expected_fingerprint` and mints [`ApprovedSensitive`]
    /// only on approval; round 2 must call [`ApprovedSensitive::verify`] to exchange it for a [`SensitivePermit`].
    pub async fn confirm<Id: Eq>(
        self,
        expected_fingerprint: Id,
        action: String,
        detail: String,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<ApprovedSensitive<Id>, Response> {
        let target = Target::Always { action, detail };
        self.task.check_scope(&target, step, gone).await?;
        Ok(ApprovedSensitive { expected: expected_fingerprint })
    }
}

/// Execution-time guard handle for non-exempt standalone MCP `TypeText`/`ReplaceText` requests (`1A`).
///
/// Forces the caller to inspect the live focused input field before minting a [`SensitivePermit`]: if the field
/// classifies as a password or verification-code input, the caller refuses via [`Self::deny`]; otherwise it mints
/// [`SensitivePermit`] via [`Self::allow_clean`].
///
/// ```compile_fail,E0451
/// use ictl_tasks::StandaloneTextInputGuard;
/// let _ = StandaloneTextInputGuard { _sealed: () };
/// ```
///
/// ```compile_fail,E0599
/// use ictl_tasks::StandaloneTextInputGuard;
/// fn duplicate(g: StandaloneTextInputGuard) {
///     let _ = g.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct StandaloneTextInputGuard {
    _sealed: (),
}

impl StandaloneTextInputGuard {
    pub(crate) fn new() -> Self {
        Self { _sealed: () }
    }

    /// Mints a [`SensitivePermit`] once focused-field inspection confirmed the field is not a password/OTP input.
    pub fn allow_clean(self) -> SensitivePermit {
        SensitivePermit::mint()
    }

    /// Consumes this guard and returns the bilingual standalone hard-denial refusal for a password/OTP field.
    pub fn deny(self, kind: SecretFieldKind, foreground_bundle: &str) -> Response {
        refuse(&kind.standalone_refusal(foreground_bundle))
    }
}

/// Execution-time confirmation handle for `Request::FillSecret` inside an AI task (`1C`).
///
/// Deliberately omits `allow_clean()`: when `privacy_guard` is active inside an AI task, `iphone_fill_secret`
/// MUST obtain explicit zero-plaintext human confirmation (bound to foreground app, handle, and live
/// `SecureTextField` identity) before minting an [`ApprovedSensitive`] proof that round 2 verifies into a
/// [`SensitivePermit`].
///
/// ```compile_fail,E0451
/// use ictl_tasks::PendingSecretFill;
/// let _ = PendingSecretFill { task: panic!() };
/// ```
///
/// ```compile_fail,E0599
/// use ictl_tasks::PendingSecretFill;
/// fn duplicate(p: PendingSecretFill<'_>) {
///     let _ = p.clone();
/// }
/// ```
#[must_use]
pub struct PendingSecretFill<'a> {
    task: &'a Task,
}

impl<'a> PendingSecretFill<'a> {
    pub(crate) fn new(task: &'a Task) -> Self {
        Self { task }
    }

    /// Asks the user for zero-plaintext confirmation bound to `expected_fingerprint` and mints
    /// [`ApprovedSensitive`] only on approval; round 2 must re-check the live screen and call
    /// [`ApprovedSensitive::verify`] to exchange it for a single-use [`SensitivePermit`].
    pub async fn confirm<Id: Eq>(
        self,
        expected_fingerprint: Id,
        action: String,
        detail: String,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<ApprovedSensitive<Id>, Response> {
        let target = Target::Always { action, detail };
        self.task.check_scope(&target, step, gone).await?;
        Ok(ApprovedSensitive { expected: expected_fingerprint })
    }
}

/// Execution-time sensitive-target gate decision for `Lane::Device` derived from a verified [`TaskPermit`] (`A6-a`, `1A`).
#[must_use]
pub enum SensitiveGate<'a> {
    /// Exempt caller (`Supervisor`, watched/background `Free`), disabled guard, or a non-guarded request: carries a
    /// direct [`SensitivePermit`].
    Exempt(SensitivePermit),
    /// Coordinate-based touch/gesture inside a guarded AI task: check live element tree before `Daemon::dispatch`.
    CheckCoordinates(PendingSensitive<'a>),
    /// Named-element tap inside a guarded AI task: check resolved live element inside `Daemon::tap_element`.
    CheckNamedElement(PendingSensitive<'a>),
    /// Text input (`TypeText` / `ReplaceText`) inside an AI task with privacy guard enabled: inspect the focused
    /// field and ask for zero-plaintext human confirmation if `SecretFieldKind` matches.
    CheckTextInput(PendingSensitive<'a>),
    /// Text input (`TypeText` / `ReplaceText`) from a non-exempt standalone MCP client with privacy guard enabled:
    /// inspect the focused field and hard-deny if `SecretFieldKind` matches.
    BlockTextInput(StandaloneTextInputGuard),
    /// Opaque secret fill (`FillSecret`) inside an AI task with privacy guard enabled: always requires zero-plaintext
    /// human confirmation bound to foreground app, handle, and live `SecureTextField` before filling (`1C`).
    CheckSecretFill(PendingSecretFill<'a>),
}
