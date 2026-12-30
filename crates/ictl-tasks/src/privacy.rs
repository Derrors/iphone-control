//! Privacy guard policy and compile-time witness gates (`1A`): protects sensitive apps (password managers, 2FA
//! authenticators, wallets, banking, and user-configured bundle IDs/prefixes) from unattended AI access and
//! non-exempt standalone MCP calls.

use tokio::sync::oneshot;

use ictl_protocol::{Request, Response, TouchPhase};

use super::{Target, Task, refuse};

/// Category of a protected application matched by [`PrivacyPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedCategory {
    PasswordManager,
    Authenticator,
    Wallet,
    Banking,
    Custom,
}

impl ProtectedCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::PasswordManager => ictl_l10n::tr!("密码管理器", "password manager"),
            Self::Authenticator => ictl_l10n::tr!("2FA 验证器", "2FA authenticator"),
            Self::Wallet => ictl_l10n::tr!("钱包", "wallet"),
            Self::Banking => ictl_l10n::tr!("银行/支付", "banking / payment"),
            Self::Custom => ictl_l10n::tr!("受保护应用", "protected app"),
        }
    }
}

/// A matched protected application bundle ID and its category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedMatch {
    pub bundle_id: String,
    pub category: ProtectedCategory,
}

impl ProtectedMatch {
    /// Bilingual refusal for non-exempt standalone MCP requests (no active AI task).
    pub fn standalone_refusal(&self) -> String {
        ictl_l10n::trf!(
            "隐私守卫已拦截对受保护应用（{}：{}）的访问。如需临时操作，请在 AI 任务中执行并由人工单次放行；如需永久豁免此 App，请在设置中配置 {}={}；仅在专用测试机上可设 {}=off 关闭隐私守卫",
            "Privacy guard blocked access to a protected app ({}: {}). To operate it once, run inside an AI task and approve the prompt; to exempt this app permanently, set {}={}; on a dedicated test device only, set {}=off to disable the privacy guard",
            self.category.label(),
            self.bundle_id,
            ictl_protocol::env::UNPROTECT_APPS,
            self.bundle_id,
            ictl_protocol::env::PRIVACY_GUARD,
        )
    }

    /// Bilingual `(action, detail)` confirmation prompt for an AI task requesting access to this protected app.
    /// When `scope_note` is `Some`, folds the `--app` out-of-scope notice into the same single confirmation card.
    pub fn task_prompt(
        &self,
        action_zh: &str,
        action_en: &str,
        scope_note: Option<&str>,
        remember_for_task: bool,
    ) -> (String, String) {
        let cat = self.category.label();
        let bid = &self.bundle_id;
        let action = ictl_l10n::trf!("{action_zh}（受保护{cat}）：{bid}", "{action_en} (protected {cat}): {bid}");
        let detail = match (scope_note, remember_for_task) {
            (Some(scope), true) => ictl_l10n::trf!(
                "此应用属于受保护的{cat}（{bid}），且在当前任务范围外。批准后仅在本次任务内有效（不会记住），同时将其加入本次任务范围。{scope}",
                "This app is a protected {cat} ({bid}) and is outside the task's scope. Approving allows it for this task only (not remembered) and adds it to this task's scope. {scope}"
            ),
            (Some(scope), false) => ictl_l10n::trf!(
                "此应用属于受保护的{cat}（{bid}），且在当前任务范围外。批准仅放行这一次操作，不会记住，也不会加入任务范围。{scope}",
                "This app is a protected {cat} ({bid}) and is outside the task's scope. Approving allows this single operation only — not remembered and not added to task scope. {scope}"
            ),
            (None, true) => ictl_l10n::trf!(
                "此应用属于受保护的{cat}（{bid}）。批准后仅在本次任务内有效，不会记住，也不跨任务继承。",
                "This app is a protected {cat} ({bid}). Approving allows it for this task only — not remembered across tasks."
            ),
            (None, false) => ictl_l10n::trf!(
                "此应用属于受保护的{cat}（{bid}）。批准仅放行这一次操作，不会记住。",
                "This app is a protected {cat} ({bid}). Approving allows this single operation only and will not be remembered."
            ),
        };
        (action, detail)
    }
}

/// Built-in default list of protected iOS bundle IDs (high-sensitivity credential managers, 2FA authenticators,
/// wallets, and major banking apps; excludes general-purpose chat apps such as WeChat `com.tencent.xin`).
pub const DEFAULT_PROTECTED_APPS: &[(&str, ProtectedCategory)] = &[
    // Apple system wallet & passwords
    ("com.apple.Passbook", ProtectedCategory::Wallet),
    ("com.apple.Passwords", ProtectedCategory::PasswordManager),
    // Password managers
    ("com.1password.1password", ProtectedCategory::PasswordManager),
    ("com.agilebits.onepassword-ios", ProtectedCategory::PasswordManager),
    ("com.8bit.bitwarden", ProtectedCategory::PasswordManager),
    ("com.keepassium.ios", ProtectedCategory::PasswordManager),
    ("com.strongboxsafe.strongbox", ProtectedCategory::PasswordManager),
    ("com.dashlane.dashlanephonefinal", ProtectedCategory::PasswordManager),
    ("com.lastpass.ilastpass", ProtectedCategory::PasswordManager),
    ("com.enpass.Enpass", ProtectedCategory::PasswordManager),
    ("com.nordpass.ios", ProtectedCategory::PasswordManager),
    ("com.protonmail.pass", ProtectedCategory::PasswordManager),
    // 2FA authenticators
    ("com.google.Authenticator", ProtectedCategory::Authenticator),
    ("com.microsoft.azureauthenticator", ProtectedCategory::Authenticator),
    ("com.authy.authy", ProtectedCategory::Authenticator),
    ("com.duosecurity.DuoMobile", ProtectedCategory::Authenticator),
    ("com.okta.okta-verify", ProtectedCategory::Authenticator),
    ("com.yubico.Authenticator", ProtectedCategory::Authenticator),
    // Major wallets & banking apps (WeChat intentionally omitted)
    ("com.alipay.iphoneclient", ProtectedCategory::Banking),
    ("com.unionpay.chsp", ProtectedCategory::Banking),
    ("com.icbc.iphoneclient", ProtectedCategory::Banking),
    ("com.ccb.ccbmobilebank", ProtectedCategory::Banking),
    ("com.bankcomm.Bankcomm", ProtectedCategory::Banking),
    ("com.cmbchina.MPBBank", ProtectedCategory::Banking),
    ("com.abchina.ebank", ProtectedCategory::Banking),
    ("com.boc.BOCMBCI", ProtectedCategory::Banking),
    ("com.psbc.mobilebank", ProtectedCategory::Banking),
    ("com.paypal.PPClient", ProtectedCategory::Banking),
    ("com.venmo.Touch", ProtectedCategory::Banking),
    ("com.squareup.cash", ProtectedCategory::Banking),
    ("com.revolut.revolut", ProtectedCategory::Banking),
    ("com.transferwise.Transferwise", ProtectedCategory::Banking),
    ("com.chase", ProtectedCategory::Banking),
    ("com.bankofamerica.BofA", ProtectedCategory::Banking),
    ("com.wf.wellsfargomobile", ProtectedCategory::Banking),
    ("com.citi.citimobile", ProtectedCategory::Banking),
    ("com.hsbc.hsbcus", ProtectedCategory::Banking),
    ("com.coinbase.wallet", ProtectedCategory::Wallet),
    ("io.metamask.MetaMask", ProtectedCategory::Wallet),
    ("com.sixdays.trust", ProtectedCategory::Wallet),
];

/// Built-in core system process names associated with default protected credential/wallet apps.
/// Used to filter `AppLogs` and `CrashReports` even when the device app cache is empty or for helper daemons.
pub const CORE_PROTECTED_PROCESSES: &[(&str, &str)] = &[
    ("Passbook", "com.apple.Passbook"),
    ("PassbookUIService", "com.apple.Passbook"),
    ("Passwords", "com.apple.Passwords"),
    ("CredentialProvider", "com.apple.Passwords"),
    ("AuthenticationServicesAgent", "com.apple.Passwords"),
];

/// Fallback display-name aliases for default protected apps used to mask SpringBoard notification banners and
/// App Switcher cards when an app isn't yet in the cached app list or appears under a localized system title.
pub const CORE_PROTECTED_ALIASES: &[(&str, &str)] = &[
    ("Apple 钱包", "com.apple.Passbook"),
    ("Apple Wallet", "com.apple.Passbook"),
    ("钱包", "com.apple.Passbook"),
    ("Wallet", "com.apple.Passbook"),
    ("密码", "com.apple.Passwords"),
    ("Passwords", "com.apple.Passwords"),
    ("1Password", "com.1password.1password"),
    ("Bitwarden", "com.8bit.bitwarden"),
    ("KeePassium", "com.keepassium.ios"),
    ("Strongbox", "com.strongboxsafe.strongbox"),
    ("Dashlane", "com.dashlane.dashlanephonefinal"),
    ("LastPass", "com.lastpass.ilastpass"),
    ("Enpass", "com.enpass.Enpass"),
    ("NordPass", "com.nordpass.ios"),
    ("Proton Pass", "com.protonmail.pass"),
    ("Authenticator", "com.google.Authenticator"),
    ("Google Authenticator", "com.google.Authenticator"),
    ("Microsoft Authenticator", "com.microsoft.azureauthenticator"),
    ("Authy", "com.authy.authy"),
    ("Duo Mobile", "com.duosecurity.DuoMobile"),
    ("Okta Verify", "com.okta.okta-verify"),
    ("Yubico Authenticator", "com.yubico.Authenticator"),
    ("支付宝", "com.alipay.iphoneclient"),
    ("Alipay", "com.alipay.iphoneclient"),
    ("云闪付", "com.unionpay.chsp"),
    ("PayPal", "com.paypal.PPClient"),
    ("Venmo", "com.venmo.Touch"),
    ("Cash App", "com.squareup.cash"),
    ("Revolut", "com.revolut.revolut"),
    ("Wise", "com.transferwise.Transferwise"),
    ("Chase", "com.chase"),
    ("MetaMask", "io.metamask.MetaMask"),
    ("Trust Wallet", "com.sixdays.trust"),
    ("Coinbase Wallet", "com.coinbase.wallet"),
];

/// Privacy guard policy parsed from `PRIVACY_GUARD`, `PROTECTED_APPS`, and `UNPROTECT_APPS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyPolicy {
    pub enabled: bool,
    extra_exact: Vec<String>,
    extra_prefixes: Vec<String>,
    exempt_exact: Vec<String>,
}

impl Default for PrivacyPolicy {
    fn default() -> Self {
        Self { enabled: true, extra_exact: Vec::new(), extra_prefixes: Vec::new(), exempt_exact: Vec::new() }
    }
}

impl PrivacyPolicy {
    /// Returns a policy with the privacy guard disabled.
    pub fn disabled() -> Self {
        Self { enabled: false, ..Self::default() }
    }

    /// Parses privacy policy settings from raw environment variable values.
    ///
    /// - `guard`: enabled by default; `0`/`false`/`no`/`off` disables.
    /// - `protected`: comma-separated bundle IDs or trailing `.*` prefixes (case-insensitive).
    /// - `unprotect`: comma-separated exact bundle IDs only; any entry containing `*` is rejected with a warning.
    pub fn from_raw(guard: Option<&str>, protected: Option<&str>, unprotect: Option<&str>) -> Self {
        let enabled = !guard
            .map(str::trim)
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"));

        let mut extra_exact = Vec::new();
        let mut extra_prefixes = Vec::new();
        if let Some(raw) = protected {
            for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let lower = entry.to_ascii_lowercase();
                if let Some(prefix_base) = lower.strip_suffix(".*") {
                    if prefix_base.is_empty() || prefix_base.contains('*') {
                        tracing::warn!(
                            "{}",
                            ictl_l10n::log_trf!(
                                "忽略无效的 {} 通配条目：{entry:?}",
                                "Ignoring invalid {} wildcard entry: {entry:?}",
                                ictl_protocol::env::PROTECTED_APPS,
                            )
                        );
                        continue;
                    }
                    let prefix = format!("{prefix_base}.");
                    if !extra_prefixes.contains(&prefix) {
                        extra_prefixes.push(prefix);
                    }
                } else if lower.contains('*') {
                    tracing::warn!(
                        "{}",
                        ictl_l10n::log_trf!(
                            "忽略无效的 {} 通配条目（仅支持末尾 .* 前缀）：{entry:?}",
                            "Ignoring invalid {} wildcard entry (only trailing .* prefixes are supported): {entry:?}",
                            ictl_protocol::env::PROTECTED_APPS,
                        )
                    );
                } else if !extra_exact.contains(&lower) {
                    extra_exact.push(lower);
                }
            }
        }

        let mut exempt_exact = Vec::new();
        if let Some(raw) = unprotect {
            for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let lower = entry.to_ascii_lowercase();
                if lower.contains('*') {
                    tracing::warn!(
                        "{}",
                        ictl_l10n::log_trf!(
                            "拒绝 {} 中的通配符条目（只允许精确 Bundle ID）：{entry:?}",
                            "Refusing wildcard entry in {} (exact bundle IDs only): {entry:?}",
                            ictl_protocol::env::UNPROTECT_APPS,
                        )
                    );
                    continue;
                }
                if !exempt_exact.contains(&lower) {
                    exempt_exact.push(lower);
                }
            }
        }

        Self { enabled, extra_exact, extra_prefixes, exempt_exact }
    }

    /// Checks whether `bundle_id` is protected under this policy.
    ///
    /// Precedence: `!enabled` -> `None`; exact match in `UNPROTECT_APPS` -> `None`; match in
    /// `DEFAULT_PROTECTED_APPS`, `PROTECTED_APPS` exact entries, or `PROTECTED_APPS` `.*` prefixes -> `Some`.
    pub fn match_bundle(&self, bundle_id: &str) -> Option<ProtectedMatch> {
        if !self.enabled {
            return None;
        }
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if self.exempt_exact.iter().any(|e| e == &lower) {
            return None;
        }
        if let Some((_, category)) = DEFAULT_PROTECTED_APPS.iter().find(|(b, _)| b.eq_ignore_ascii_case(trimmed)) {
            return Some(ProtectedMatch { bundle_id: trimmed.to_owned(), category: *category });
        }
        if self.extra_exact.iter().any(|e| e == &lower) || self.extra_prefixes.iter().any(|p| lower.starts_with(p)) {
            return Some(ProtectedMatch { bundle_id: trimmed.to_owned(), category: ProtectedCategory::Custom });
        }
        None
    }

    /// Checks whether `process_name` matches a built-in core protected system process whose owning bundle ID is
    /// currently protected under this policy.
    pub fn match_core_process(&self, process_name: &str) -> Option<ProtectedMatch> {
        if !self.enabled {
            return None;
        }
        let trimmed = process_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        CORE_PROTECTED_PROCESSES
            .iter()
            .find(|(proc_name, _)| proc_name.eq_ignore_ascii_case(trimmed))
            .and_then(|(_, bid)| self.match_bundle(bid))
    }

    /// Returns all active (non-exempted) built-in core protected system process names paired with their owning
    /// [`ProtectedMatch`].
    pub fn active_core_processes(&self) -> Vec<(&'static str, ProtectedMatch)> {
        if !self.enabled {
            return Vec::new();
        }
        CORE_PROTECTED_PROCESSES
            .iter()
            .filter_map(|(proc_name, bid)| self.match_bundle(bid).map(|m| (*proc_name, m)))
            .collect()
    }

    /// Returns all active (non-exempted) built-in display-name aliases paired with their owning [`ProtectedMatch`].
    pub fn active_core_aliases(&self) -> Vec<(&'static str, ProtectedMatch)> {
        if !self.enabled {
            return Vec::new();
        }
        CORE_PROTECTED_ALIASES.iter().filter_map(|(alias, bid)| self.match_bundle(bid).map(|m| (*alias, m))).collect()
    }
}

/// Which privacy check a request requires before executing (`1A`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyCheck {
    /// Target app known before execution (`LaunchApp`).
    Launch(String),
    /// Target URL resolved to an app bundle via `app_for_url` before execution (`OpenUrl`).
    Url(String),
    /// Target app to uninstall (`UninstallApp`).
    Uninstall(String),
    /// Reads or acts on the current foreground app (`Screenshot`, `ListElements`, `ElementAt`, `ScrollCollect`,
    /// `Settle`, `WaitFor`, `WaitForDisappearance`, `AlertCheck`, `Tap`, `TapElement`, `TapSequence`, `LongPress`,
    /// `Swipe`, `Touch(Down|Move)`, `TypeText`, `ReplaceText`, `Keys`).
    Foreground,
    /// Web Inspector (`WebTargets`, `WebEval`) — checks each page's `host_bundle`.
    Web,
    /// `ListApps` — filters protected apps out for non-exempt callers.
    AppList,
    /// `AppLogs` & `CrashReports` — blocks querying protected processes/reports, filters entries, and OTP-redacts text.
    Logs,
}

/// Exhaustive privacy classification over every [`Request`] variant (no `_` wildcard).
///
/// Escape hatches (`PressButton`, `TerminateApp`, `Touch::Up`/`Prepare`, `Status`, `ForegroundApp`, `Doctor`,
/// `ListDevices`, `SelectDevice`, `Daemon`, `Task*`, etc.) return `None` so an agent can always back out of a
/// protected app or inspect daemon status.
pub fn privacy_check(req: &Request) -> Option<PrivacyCheck> {
    match req {
        Request::LaunchApp { app } => Some(PrivacyCheck::Launch(app.clone())),
        Request::OpenUrl { url } => Some(PrivacyCheck::Url(url.clone())),
        Request::UninstallApp { app } => Some(PrivacyCheck::Uninstall(app.clone())),
        Request::Screenshot { .. }
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::ScrollCollect(_)
        | Request::Settle { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::AlertCheck
        | Request::Tap { .. }
        | Request::TapElement { .. }
        | Request::TapSequence { .. }
        | Request::LongPress { .. }
        | Request::Swipe { .. }
        | Request::Pinch { .. }
        | Request::Touch { phase: TouchPhase::Down | TouchPhase::Move, .. }
        | Request::TypeText { .. }
        | Request::ReplaceText { .. }
        | Request::FillSecret { .. }
        | Request::Keys { .. } => Some(PrivacyCheck::Foreground),
        Request::WebTargets | Request::WebEval { .. } => Some(PrivacyCheck::Web),
        Request::ListApps { .. } => Some(PrivacyCheck::AppList),
        Request::AppLogs { .. } | Request::CrashReports { .. } => Some(PrivacyCheck::Logs),
        Request::Touch { phase: TouchPhase::Prepare | TouchPhase::Up, .. }
        | Request::PressButton { .. }
        | Request::TerminateApp { .. }
        | Request::InstallApp { .. }
        | Request::AfcPull { .. }
        | Request::AfcPush { .. }
        | Request::SelectDevice { .. }
        | Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::ForegroundApp { .. }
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
        // `WaitAuth` must be allowed to start while a protected app, `CoreAuthUI`, or password field is on screen;
        // internal polling in `Lane::WaitAuth` still enforces `privacy_active` isolation on unapproved protected apps.
        | Request::WaitAuth { .. }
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

/// Outcome of evaluating a target bundle ID against [`PendingPrivacy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyDecision {
    /// Target is not protected or is already approved for the active AI task.
    Allow,
    /// Target is protected and belongs to an AI task that has not approved it yet: must confirm with the user.
    Confirm(ProtectedMatch),
    /// Target is protected and caller is a non-exempt standalone MCP client: must hard-deny.
    Deny(ProtectedMatch),
}

/// Single-use, non-cloneable witness proving a request cleared [`PrivacyPolicy`] checks (`1A`).
///
/// ```compile_fail,E0451
/// use ictl_tasks::PrivacyPermit;
/// let _ = PrivacyPermit { _sealed: () };
/// ```
///
/// ```compile_fail,E0599
/// use ictl_tasks::PrivacyPermit;
/// fn duplicate(p: PrivacyPermit) {
///     let _ = p.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct PrivacyPermit {
    _sealed: (),
}

impl PrivacyPermit {
    pub(crate) fn mint() -> Self {
        Self { _sealed: () }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_permit() -> Self {
        Self::mint()
    }
}

/// Sealed proof that the user approved accessing one specific protected target `Id` (`1A`).
///
/// Round 2 must re-check the live target under the device lock and call [`Self::verify`] to confirm it has not drifted
/// before exchanging it for a single-use [`PrivacyPermit`].
///
/// ```compile_fail,E0451
/// use ictl_tasks::ApprovedPrivacy;
/// let _ = ApprovedPrivacy { expected: String::new() };
/// ```
#[derive(Debug)]
#[must_use]
pub struct ApprovedPrivacy<Id> {
    expected: Id,
}

impl<Id: Eq> ApprovedPrivacy<Id> {
    /// Verifies that the live target `current` still matches the approved target, minting a single-use
    /// [`PrivacyPermit`] on match or returning `Err(self)` on drift so the caller re-checks.
    pub fn verify(self, current: &Id) -> Result<PrivacyPermit, Self> {
        if self.expected == *current { Ok(PrivacyPermit::mint()) } else { Err(self) }
    }
}

/// Execution-time privacy check handle for a restricted request (`1A`).
#[must_use]
pub struct PendingPrivacy<'a> {
    policy: &'a PrivacyPolicy,
    task: Option<&'a Task>,
    one_shot_approved_bundle: Option<&'a str>,
}

impl<'a> PendingPrivacy<'a> {
    pub(crate) fn new(
        policy: &'a PrivacyPolicy,
        task: Option<&'a Task>,
        one_shot_approved_bundle: Option<&'a str>,
    ) -> Self {
        Self { policy, task, one_shot_approved_bundle }
    }

    /// The active [`PrivacyPolicy`].
    pub fn policy(&self) -> &'a PrivacyPolicy {
        self.policy
    }

    /// Whether this restricted request belongs to an active AI task (`Actor`) rather than standalone MCP (`Free`).
    pub fn is_actor(&self) -> bool {
        self.task.is_some()
    }

    /// Whether `bundle_id` is already approved for this request (either in the active task's in-memory
    /// `protected_approved` list or via a single-request one-shot approval).
    pub fn is_approved(&self, bundle_id: &str) -> bool {
        self.one_shot_approved_bundle.is_some_and(|b| b.eq_ignore_ascii_case(bundle_id))
            || self.task.is_some_and(|t| t.is_protected_approved(bundle_id))
    }

    /// Evaluates `bundle_id` against the policy and caller type.
    pub fn check_bundle(&self, bundle_id: &str) -> PrivacyDecision {
        let Some(matched) = self.policy.match_bundle(bundle_id) else {
            return PrivacyDecision::Allow;
        };
        if self.is_approved(&matched.bundle_id) {
            return PrivacyDecision::Allow;
        }
        if self.task.is_some() { PrivacyDecision::Confirm(matched) } else { PrivacyDecision::Deny(matched) }
    }

    /// Evaluates a matched protected app (for example resolved from a core process name or display alias).
    pub fn check_match(&self, matched: ProtectedMatch) -> PrivacyDecision {
        if self.is_approved(&matched.bundle_id) {
            return PrivacyDecision::Allow;
        }
        if self.task.is_some() { PrivacyDecision::Confirm(matched) } else { PrivacyDecision::Deny(matched) }
    }

    /// Mints a [`PrivacyPermit`] once the caller verified the target is allowed (unprotected, already approved for
    /// this task, or filtered in place for `AppList`/`Logs`/`Web`).
    pub fn allow_clean(self) -> PrivacyPermit {
        PrivacyPermit::mint()
    }

    /// Consumes this pending handle and returns the bilingual standalone hard-denial refusal.
    pub fn deny_standalone(self, matched: &ProtectedMatch) -> Response {
        refuse(&matched.standalone_refusal())
    }

    /// Asks the user to approve accessing `matched` inside an AI task.
    ///
    /// - When `remember_for_task` is `true` (foreground reads/actions, app launch, URL navigation), approval adds
    ///   `matched.bundle_id` to the task's in-memory `protected_approved` list ONLY — it NEVER widens `task.scope`.
    /// - When `remember_for_task` is `false` (one-shot sensitive reads such as `CrashReports` / `AppLogs`), approval
    ///   authorizes only the single operation without updating `protected_approved` or `task.scope`.
    #[allow(clippy::too_many_arguments)]
    pub async fn confirm_in_task<Id: Eq>(
        self,
        matched: &ProtectedMatch,
        expected_id: Id,
        action_zh: &str,
        action_en: &str,
        remember_for_task: bool,
        step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<ApprovedPrivacy<Id>, Response> {
        let Some(task) = self.task else {
            return Err(refuse(&matched.standalone_refusal()));
        };
        let (action, detail) = matched.task_prompt(action_zh, action_en, None, remember_for_task);
        task.check_scope(&Target::Always { action, detail }, step, gone).await?;
        if remember_for_task {
            task.approve_protected(&matched.bundle_id);
        }
        Ok(ApprovedPrivacy { expected: expected_id })
    }
}

/// Execution-time privacy gate decision derived from a verified [`crate::TaskPermit`] (`1A`).
#[must_use]
pub enum PrivacyGate<'a> {
    /// Guard disabled, caller exempt (`Supervisor`, or `Free && (watched || effective_background)`), or request is an
    /// exempt escape hatch: carries a direct [`PrivacyPermit`].
    Exempt(PrivacyPermit),
    /// Request must pass `check` through `pending` before minting a [`PrivacyPermit`].
    Check { check: PrivacyCheck, pending: PendingPrivacy<'a> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_protects_credentials_wallets_banking_and_excludes_wechat() {
        let policy = PrivacyPolicy::default();
        assert!(policy.enabled);
        for (bid, expected_cat) in [
            ("com.apple.Passbook", ProtectedCategory::Wallet),
            ("COM.APPLE.PASSWORDS", ProtectedCategory::PasswordManager),
            ("com.1password.1password", ProtectedCategory::PasswordManager),
            ("com.8bit.bitwarden", ProtectedCategory::PasswordManager),
            ("com.google.Authenticator", ProtectedCategory::Authenticator),
            ("com.alipay.iphoneclient", ProtectedCategory::Banking),
            ("com.cmbchina.MPBBank", ProtectedCategory::Banking),
            ("io.metamask.MetaMask", ProtectedCategory::Wallet),
        ] {
            let m = policy.match_bundle(bid).unwrap_or_else(|| panic!("expected {bid} to match"));
            assert_eq!(m.category, expected_cat, "{bid}");
        }
        for allowed in ["com.tencent.xin", "com.apple.Preferences", "com.apple.springboard", "com.apple.mobilesafari"] {
            assert!(policy.match_bundle(allowed).is_none(), "expected {allowed} not to be protected");
        }
    }

    #[test]
    fn custom_exact_prefix_exempt_and_wildcard_rejection() {
        let policy = PrivacyPolicy::from_raw(
            None,
            Some("com.mybank.*, com.corp.vault, *, *.bad"),
            Some("com.alipay.iphoneclient, *, com.apple.*, com.mybank.public"),
        );
        assert!(policy.enabled);
        // Exact & prefix additions
        assert_eq!(policy.match_bundle("com.mybank.mobile").map(|m| m.category), Some(ProtectedCategory::Custom));
        assert_eq!(policy.match_bundle("COM.CORP.VAULT").map(|m| m.category), Some(ProtectedCategory::Custom));
        // Prefix boundary: `com.mybank.*` must NOT match `com.mybanker.app`
        assert!(policy.match_bundle("com.mybanker.app").is_none());
        // Exact exemptions override both default and custom prefix
        assert!(policy.match_bundle("com.alipay.iphoneclient").is_none());
        assert!(policy.match_bundle("com.mybank.public").is_none());
        // Wildcard exemptions (`*`, `com.apple.*`) were rejected so defaults remain protected
        assert!(policy.match_bundle("com.apple.Passbook").is_some());
        assert!(policy.match_bundle("com.apple.Passwords").is_some());
        assert!(policy.match_bundle("com.1password.1password").is_some());
    }

    #[test]
    fn privacy_guard_off_disables_all_matches() {
        for off in ["0", "false", "FALSE", "no", "off", " OFF "] {
            let policy = PrivacyPolicy::from_raw(Some(off), Some("com.mybank.*"), None);
            assert!(!policy.enabled, "{off:?}");
            assert!(policy.match_bundle("com.apple.Passbook").is_none());
            assert!(policy.match_bundle("com.mybank.app").is_none());
            assert!(policy.match_core_process("Passbook").is_none());
            assert!(policy.active_core_processes().is_empty());
            assert!(policy.active_core_aliases().is_empty());
        }
        for on in ["", "1", "true", "yes", "on"] {
            let policy = PrivacyPolicy::from_raw(Some(on), None, None);
            assert!(policy.enabled, "{on:?}");
            assert!(policy.match_bundle("com.apple.Passbook").is_some());
        }
    }

    #[test]
    fn core_processes_and_aliases_respect_unprotect_apps() {
        let default_policy = PrivacyPolicy::default();
        assert_eq!(
            default_policy.match_core_process("PassbookUIService").map(|m| m.bundle_id),
            Some("com.apple.Passbook".into())
        );
        assert!(default_policy.active_core_aliases().iter().any(|(a, _)| *a == "支付宝"));

        let exempt = PrivacyPolicy::from_raw(None, None, Some("com.apple.Passbook,com.alipay.iphoneclient"));
        assert!(exempt.match_core_process("PassbookUIService").is_none());
        assert!(exempt.match_core_process("Passbook").is_none());
        assert!(exempt.match_core_process("Passwords").is_some());
        assert!(!exempt.active_core_aliases().iter().any(|(a, _)| *a == "支付宝"));
        assert!(exempt.active_core_aliases().iter().any(|(a, _)| *a == "1Password"));
    }
}
