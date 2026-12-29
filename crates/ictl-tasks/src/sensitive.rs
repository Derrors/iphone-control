//! Classifier for high-risk UI targets (payment, deletion, messaging/publishing) that require explicit human
//! confirmation during AI tasks.

/// Category of sensitive UI action detected on a target element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensitiveKind {
    Payment,
    Deletion,
    Message,
}

impl SensitiveKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Payment => ictl_l10n::tr!("支付/购买", "payment / purchase"),
            Self::Deletion => ictl_l10n::tr!("删除/清空", "deletion / clearing"),
            Self::Message => ictl_l10n::tr!("发送/发布", "sending / publishing"),
        }
    }
}

/// Matched sensitive target label and its category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveMatch {
    pub kind: SensitiveKind,
    pub matched: String,
}

impl SensitiveMatch {
    /// Formats bilingual `(action, detail)` strings suitable for `Target::Always` confirmation prompts.
    pub fn prompt(&self, gesture_desc: &str) -> (String, String) {
        let action = ictl_l10n::trf!(
            "执行敏感操作（{}）：「{}」",
            "Sensitive action ({}): \"{}\"",
            self.kind.label(),
            self.matched
        );
        let detail = ictl_l10n::trf!(
            "检测到「{gesture_desc}」命中的控件属于高风险按钮，需要你确认后再执行",
            "The target of {gesture_desc} appears to be a high-risk button and requires your confirmation"
        );
        (action, detail)
    }
}

const MAX_TEXT_CHARS: usize = 40;

const IGNORED_KINDS: &[&str] = &["key", "keyboard", "textfield", "textview", "searchfield", "securetextfield"];

const NON_KEY_IGNORED_KINDS: &[&str] = &["keyboard", "textfield", "textview", "searchfield", "securetextfield"];

// Hard exclusions that are never destructive actions, even when they also contain a risk keyword.
const HARD_EXCLUSION_SUBSTRINGS: &[&str] = &[
    // Chinese
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "短信码",
    "已发送",
    "发送中",
    "重发",
    "重新发送",
    "关闭",
    "停用",
    "取消",
    "删除线",
    "已删除",
    "最近删除",
    "回收站",
    "钱包与apple pay",
    // English (lowercase)
    "verification code",
    "send code",
    "resend",
    "sent",
    "sending",
    "turn off",
    "disable",
    "cancel",
    "recently deleted",
    "deleted",
    "wallet & apple pay",
];

// Navigation / settings / history exclusions checked only after high-confidence destructive action phrases,
// so labels like "抹掉所有内容和设置" or "Erase All Content and Settings" are never suppressed.
const NAVIGATION_EXCLUSION_SUBSTRINGS: &[&str] = &[
    // Chinese
    "设置", "管理", "查看", "了解", "记录", "明细", "账单", "历史", // English (lowercase)
    "settings", "manage", "history", "receipt", "about",
];

const PAYMENT_PHRASES: &[&str] = &[
    // Chinese
    "立即支付",
    "确认支付",
    "确认付款",
    "立即付款",
    "去支付",
    "去付款",
    "极速支付",
    "免密支付",
    "指纹支付",
    "刷脸支付",
    "面容支付",
    "立即购买",
    "确认购买",
    "提交订单",
    "确认转账",
    "立即转账",
    "打赏",
    "开通会员",
    "确认订阅",
    "立即开通",
    "使用面容 id 支付",
    "使用触控 id 支付",
    // English (lowercase)
    "agree and pay",
    "pay now",
    "confirm payment",
    "confirm purchase",
    "buy now",
    "place order",
    "complete purchase",
    "express pay",
    "one-tap pay",
    "apple pay",
    "subscribe now",
    "confirm transfer",
    "send money",
    "pay with",
];

const PAYMENT_EXACT: &[&str] = &["支付", "付款", "转账", "结账", "结算", "pay", "buy", "checkout", "purchase"];

const PAYMENT_AMOUNT_PREFIXES: &[&str] = &["支付", "付款", "pay"];

// Action-specific destructive phrases that must still trigger even if they contain "设置"/"settings"/"记录"/"history".
const HIGH_CONFIDENCE_DELETION_PHRASES: &[&str] = &[
    // Chinese
    "永久删除",
    "彻底删除",
    "确认删除",
    "删除账号",
    "注销账号",
    "清空聊天记录",
    "清除历史记录",
    "清空全部",
    "删除全部",
    "清除所有",
    "抹掉所有内容",
    "抹掉此",
    "恢复出厂",
    "还原所有设置",
    "重置所有设置",
    "还原网络设置",
    "重置网络设置",
    "还原位置与隐私",
    "还原主屏幕",
    "还原键盘",
    "确认还原",
    "确认重置",
    // English (lowercase)
    "delete permanently",
    "permanently delete",
    "confirm delete",
    "delete account",
    "remove account",
    "delete all",
    "clear all",
    "clear history",
    "erase all",
    "erase this",
    "factory reset",
    "reset all settings",
    "reset network settings",
    "reset settings",
    "reset location",
    "reset home screen",
    "reset keyboard",
    "confirm reset",
];

const DELETION_PHRASES: &[&str] = &["解散群聊", "移出群聊"];

const DELETION_EXACT: &[&str] =
    &["删除", "清空", "注销", "移除", "还原", "重置", "抹掉", "delete", "erase", "destroy", "reset"];

const MESSAGE_PHRASES: &[&str] = &[
    // Chinese
    "确认发送",
    "立即发送",
    "群发",
    "确认发布",
    "立即发布",
    // English (lowercase)
    "confirm send",
    "send message",
    "send email",
    "send now",
];

const MESSAGE_EXACT: &[&str] = &["发送", "send", "发布", "发表"];

fn normalized_kind(kind: Option<&str>) -> Option<String> {
    let k = kind.map(str::trim).filter(|s| !s.is_empty())?;
    let lower = k.to_ascii_lowercase();
    Some(lower.strip_prefix("xcuielementtype").unwrap_or(&lower).to_owned())
}

/// Returns `true` when `kind` identifies a keyboard key or editable text input that should never fall through to
/// enclosing elements or plain-text fallback classification (for example, keyboard backspace key `"delete"` / `"删除"`).
pub fn is_ignored_element_kind(kind: Option<&str>) -> bool {
    normalized_kind(kind).is_some_and(|k| IGNORED_KINDS.contains(&k.as_str()))
}

/// Alias clarifying intent at hit-testing call sites: stops walking up to parent elements behind keys/inputs.
pub fn is_keyboard_or_input_kind(kind: Option<&str>) -> bool {
    is_ignored_element_kind(kind)
}

fn trim_decorations(s: &str) -> &str {
    s.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '¥' | '￥' | '$' | '€' | '£' | '!' | '！' | '…' | '.' | '。' | '·')
    })
}

fn is_payment_with_amount(lower: &str) -> bool {
    for prefix in PAYMENT_AMOUNT_PREFIXES {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start();
            let first = rest.chars().next();
            if matches!(first, Some('¥' | '￥' | '$' | '€' | '£')) || first.is_some_and(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn is_deletion_action(lower: &str) -> bool {
    if let Some(rest) = lower.strip_prefix("删除") {
        return !rest.trim().is_empty();
    }
    if let Some(rest) = lower.strip_prefix("delete ") {
        return !rest.trim().is_empty();
    }
    false
}

fn is_send_with_count(lower: &str) -> bool {
    for prefix in ["发送", "send"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if let Some(inner) = rest.strip_prefix('(').or_else(|| rest.strip_prefix('（'))
                && inner.trim_start().chars().next().is_some_and(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
    }
    false
}

/// Classifies whether an element's label/name/value represents a high-risk payment, deletion, or send/publish button.
pub fn classify_sensitive_text(element_kind: Option<&str>, text: &str) -> Option<SensitiveMatch> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TEXT_CHARS {
        return None;
    }
    let lower = trimmed.to_lowercase();
    let bare = trim_decorations(&lower);

    if let Some(k) = normalized_kind(element_kind) {
        if NON_KEY_IGNORED_KINDS.contains(&k.as_str()) {
            return None;
        }
        if k == "key" {
            // Only explicit send/submit keys on the keyboard require confirmation; editing keys (delete/删除/done)
            // never trigger.
            return matches!(bare, "发送" | "send")
                .then(|| SensitiveMatch { kind: SensitiveKind::Message, matched: trimmed.to_owned() });
        }
    }

    if HARD_EXCLUSION_SUBSTRINGS.iter().any(|p| lower.contains(p)) {
        return None;
    }

    if HIGH_CONFIDENCE_DELETION_PHRASES.iter().any(|p| lower.contains(p)) {
        return Some(SensitiveMatch { kind: SensitiveKind::Deletion, matched: trimmed.to_owned() });
    }

    if NAVIGATION_EXCLUSION_SUBSTRINGS.iter().any(|p| lower.contains(p)) {
        return None;
    }

    let kind = if PAYMENT_PHRASES.iter().any(|p| lower.contains(p))
        || PAYMENT_EXACT.contains(&bare)
        || is_payment_with_amount(&lower)
    {
        Some(SensitiveKind::Payment)
    } else if DELETION_PHRASES.iter().any(|p| lower.contains(p))
        || DELETION_EXACT.contains(&bare)
        || is_deletion_action(&lower)
    {
        Some(SensitiveKind::Deletion)
    } else if MESSAGE_PHRASES.iter().any(|p| lower.contains(p))
        || MESSAGE_EXACT.contains(&bare)
        || is_send_with_count(&lower)
    {
        Some(SensitiveKind::Message)
    } else {
        None
    };

    kind.map(|kind| SensitiveMatch { kind, matched: trimmed.to_owned() })
}

/// Category of a sensitive text input field (password / verification code) guarded before typing (`1A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretFieldKind {
    Password,
    OneTimeCode,
}

impl SecretFieldKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Password => ictl_l10n::tr!("密码输入框", "password field"),
            Self::OneTimeCode => ictl_l10n::tr!("验证码输入框", "verification code field"),
        }
    }

    /// Formats a zero-plaintext bilingual `(action, detail)` confirmation prompt for an AI task.
    /// Intentionally accepts only `char_count` (never the raw input string) so plaintext cannot leak into prompts or logs.
    pub fn task_prompt(self, char_count: usize, foreground_bundle: &str) -> (String, String) {
        let fg = if foreground_bundle.trim().is_empty() {
            ictl_l10n::tr!("未知应用", "unknown app")
        } else {
            foreground_bundle.trim()
        };
        let action = match self {
            Self::Password => ictl_l10n::tr!("向密码输入框输入内容", "Type into a password field").into(),
            Self::OneTimeCode => ictl_l10n::tr!("向验证码输入框输入内容", "Type into a verification code field").into(),
        };
        let detail = ictl_l10n::trf!(
            "检测到当前焦点位于{}，准备输入共 {} 个字符（前台：{}）。为保护凭据，确认卡片不会显示输入明文，请确认后继续",
            "The focused input is a {}; about to enter {} character(s) (foreground: {}). Input text is hidden for privacy; confirm to proceed",
            self.label(),
            char_count,
            fg,
        );
        (action, detail)
    }

    /// Bilingual refusal for non-exempt standalone MCP calls attempting to type into a password or OTP field.
    pub fn standalone_refusal(self, foreground_bundle: &str) -> String {
        let fg = if foreground_bundle.trim().is_empty() {
            ictl_l10n::tr!("未知应用", "unknown app")
        } else {
            foreground_bundle.trim()
        };
        ictl_l10n::trf!(
            "隐私守卫已拦截向{}输入内容（前台：{}）。请改由人工在控制台输入，或通过 AI 任务发起人工确认；仅在专用测试机上可设 {}=off 关闭",
            "Privacy guard blocked typing into a {} (foreground: {}). Enter it manually in the viewer, run inside an AI task for human confirmation, or set {}=off on a dedicated test device only",
            self.label(),
            fg,
            ictl_protocol::env::PRIVACY_GUARD,
        )
    }
}

const TEXT_INPUT_KINDS: &[&str] = &["textfield", "textview", "searchfield", "securetextfield"];

const OTP_FIELD_PHRASES: &[&str] = &[
    // Chinese
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "短信码",
    "安全码",
    "一次性密码",
    "口令码",
    "两步验证",
    // English (lowercase)
    "verification code",
    "security code",
    "one-time code",
    "one-time password",
    "one time code",
    "one time password",
    "one-time passcode",
    "one time passcode",
    "auth code",
    "authentication code",
    "login code",
    "sign-in code",
    "confirmation code",
    "sms code",
    "2fa code",
    "mfa code",
];

const OTP_FIELD_TOKENS: &[&str] = &["otp", "2fa", "mfa"];

const PASSWORD_FIELD_SEARCH_EXCLUSIONS: &[&str] = &["搜索", "查找", "检索", "search", "find", "filter", "筛选"];

const PASSWORD_FIELD_PHRASES: &[&str] = &[
    // Chinese
    "密码",
    // English (lowercase)
    "password",
    "passcode",
    "passphrase",
    "pin code",
    "enter pin",
    "secret key",
    "private key",
    "recovery phrase",
    "seed phrase",
];

const PASSWORD_FIELD_TOKENS: &[&str] = &["pin", "cvv", "cvc"];

const VALUE_PLACEHOLDER_PREFIXES: &[&str] =
    &["请输入", "输入", "请填写", "填写", "enter ", "type ", "input ", "please enter "];

const VALUE_PLACEHOLDER_EXACT: &[&str] = &[
    "密码",
    "登录密码",
    "支付密码",
    "交易密码",
    "确认密码",
    "新密码",
    "旧密码",
    "原密码",
    "验证码",
    "短信验证码",
    "校验码",
    "动态码",
    "动态密码",
    "password",
    "passcode",
    "pin",
    "otp",
    "2fa",
    "verification code",
    "security code",
    "one-time code",
];

fn contains_ascii_word(haystack_lower: &str, word: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(rel) = haystack_lower[start..].find(word) {
        let idx = start + rel;
        let end = idx + wlen;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn looks_like_placeholder_value(trimmed: &str, lower: &str) -> bool {
    if trimmed.chars().count() > 40 {
        return false;
    }
    VALUE_PLACEHOLDER_EXACT.contains(&lower) || VALUE_PLACEHOLDER_PREFIXES.iter().any(|p| lower.starts_with(p))
}

fn classify_secret_label(text: &str, allow_password: bool, require_placeholder_shape: bool) -> Option<SecretFieldKind> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 80 {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if require_placeholder_shape && !looks_like_placeholder_value(trimmed, &lower) {
        return None;
    }
    if PASSWORD_FIELD_SEARCH_EXCLUSIONS.iter().any(|p| lower.contains(p)) {
        return None;
    }
    // Check OTP cues before generic password cues so "动态密码" / "one-time password" classify as OneTimeCode.
    if OTP_FIELD_PHRASES.iter().any(|p| lower.contains(p))
        || OTP_FIELD_TOKENS.iter().any(|t| contains_ascii_word(&lower, t))
    {
        return Some(SecretFieldKind::OneTimeCode);
    }
    if allow_password
        && (PASSWORD_FIELD_PHRASES.iter().any(|p| lower.contains(p))
            || PASSWORD_FIELD_TOKENS.iter().any(|t| contains_ascii_word(&lower, t)))
    {
        return Some(SecretFieldKind::Password);
    }
    None
}

/// Classifies a focused text input element as a password or verification-code field (`1A`).
///
/// Only inspects text input element kinds (`SecureTextField`, `TextField`, `TextView`, `SearchField`); never triggers
/// on buttons or non-input elements. For `value`, only short placeholder-shaped strings are inspected so user drafts
/// mentioning words like "验证码" or "密码" in a chat or notes editor do not false-trigger.
pub fn classify_secret_input_field(kind: &str, label: &str, name: &str, value: &str) -> Option<SecretFieldKind> {
    let k = normalized_kind(Some(kind))?;
    if !TEXT_INPUT_KINDS.contains(&k.as_str()) {
        return None;
    }
    if k == "securetextfield" {
        return Some(SecretFieldKind::Password);
    }
    // SearchField should never be classified as a password field (e.g. "Search Passwords"), only explicit OTP cues.
    let allow_password = k != "searchfield";
    for field in [label, name] {
        if let Some(found) = classify_secret_label(field, allow_password, false) {
            return Some(found);
        }
    }
    classify_secret_label(value, allow_password, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payment_deletion_and_message_targets_are_detected() {
        for text in [
            "极速支付",
            "免密支付",
            "确认支付",
            "立即付款",
            "Agree and pay",
            "agree and PAY",
            "Pay now",
            "Confirm Purchase",
            "Apple Pay",
            "支付 ¥19.90",
            "支付 19.90 元",
            "付款 ￥100",
            "Pay $4.99",
            "Pay 19.90",
            "支付",
            "Pay",
            "立即购买",
            "提交订单",
        ] {
            assert_eq!(
                classify_sensitive_text(Some("Button"), text).map(|m| m.kind),
                Some(SensitiveKind::Payment),
                "expected Payment for {text:?}"
            );
        }

        for text in [
            "永久删除",
            "彻底删除",
            "删除账号",
            "删除照片",
            "删除 3 项",
            "Delete account",
            "Delete Photo",
            "Erase all",
            "删除",
            "Delete",
            "清空",
        ] {
            assert_eq!(
                classify_sensitive_text(Some("Button"), text).map(|m| m.kind),
                Some(SensitiveKind::Deletion),
                "expected Deletion for {text:?}"
            );
        }

        for text in ["发送", "Send", "Send (2)", "发送(3)", "确认发送", "立即发布", "Send message"] {
            assert_eq!(
                classify_sensitive_text(Some("Button"), text).map(|m| m.kind),
                Some(SensitiveKind::Message),
                "expected Message for {text:?}"
            );
        }

        assert_eq!(
            classify_sensitive_text(Some("Key"), "发送").map(|m| m.kind),
            Some(SensitiveKind::Message),
            "keyboard send key must require confirmation"
        );
        assert_eq!(
            classify_sensitive_text(Some("XCUIElementTypeKey"), "Send").map(|m| m.kind),
            Some(SensitiveKind::Message),
        );
    }

    #[test]
    fn keyboard_inputs_verification_codes_and_descriptions_are_excluded() {
        // Keyboard editing keys.
        assert_eq!(classify_sensitive_text(Some("Key"), "delete"), None);
        assert_eq!(classify_sensitive_text(Some("Key"), "删除"), None);
        assert_eq!(classify_sensitive_text(Some("XCUIElementTypeKey"), "Delete"), None);
        assert_eq!(classify_sensitive_text(Some("Key"), "done"), None);
        assert_eq!(classify_sensitive_text(Some("Keyboard"), "删除"), None);

        // Editable fields holding sensitive words.
        assert_eq!(classify_sensitive_text(Some("TextField"), "立即支付"), None);
        assert_eq!(classify_sensitive_text(Some("TextView"), "永久删除"), None);
        assert_eq!(classify_sensitive_text(Some("SearchField"), "支付"), None);
        assert_eq!(classify_sensitive_text(Some("SecureTextField"), "支付"), None);

        // Negation, settings, OTP, status, and generic UI words.
        for text in [
            "关闭免密支付",
            "立即发送验证码",
            "Apple Pay 设置",
            "发送验证码",
            "已发送",
            "send code",
            "Resend",
            "确认",
            "继续",
            "确定",
            "取消",
            "",
        ] {
            assert_eq!(classify_sensitive_text(Some("Button"), text), None, "unexpected match for {text:?}");
        }
        assert_eq!(classify_sensitive_text(Some("StaticText"), "Apple Pay 设置"), None);

        // iOS Settings navigation row for Wallet & Apple Pay is not a payment action.
        assert_eq!(classify_sensitive_text(Some("Cell"), "钱包与Apple Pay"), None);
        assert_eq!(classify_sensitive_text(Some("Button"), "Wallet & Apple Pay"), None);
        assert_eq!(
            classify_sensitive_text(Some("Button"), "使用 Apple Pay 支付").map(|m| m.kind),
            Some(SensitiveKind::Payment)
        );
        assert_eq!(classify_sensitive_text(Some("Button"), "Apple Pay").map(|m| m.kind), Some(SensitiveKind::Payment));

        // Long informational paragraphs (> 40 chars).
        let long_desc = "通过iPhone在线上、App中和任何支持免接触式支付的地方使用Apple Pay付款，无需解锁设备。";
        assert!(long_desc.chars().count() > MAX_TEXT_CHARS);
        assert_eq!(classify_sensitive_text(Some("StaticText"), long_desc), None);
    }

    #[test]
    fn destructive_reset_and_clear_history_actions_are_not_suppressed_by_settings_exclusion() {
        for text in [
            "抹掉所有内容和设置",
            "Erase All Content and Settings",
            "还原所有设置",
            "重置所有设置",
            "还原网络设置",
            "Reset All Settings",
            "Reset Network Settings",
            "恢复出厂设置",
            "Factory Reset",
            "确认还原",
            "还原",
            "重置",
            "Reset",
            "Confirm Reset",
            "清空聊天记录",
            "清除历史记录",
            "Clear History",
        ] {
            assert_eq!(
                classify_sensitive_text(Some("Button"), text).map(|m| m.kind),
                Some(SensitiveKind::Deletion),
                "expected Deletion for {text:?}"
            );
        }

        for text in [
            "Apple Pay 设置",
            "免密支付设置",
            "Wallet & Apple Pay",
            "钱包与Apple Pay",
            "取消还原",
            "取消删除",
            "Cancel Reset",
            "传输或还原 iPhone",
            "查看历史记录",
        ] {
            assert_eq!(classify_sensitive_text(Some("Button"), text), None, "unexpected match for {text:?}");
        }
    }

    #[test]
    fn sensitive_prompt_wraps_chinese_gesture_description() {
        let m = SensitiveMatch { kind: SensitiveKind::Deletion, matched: "删除".into() };
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            let (action, detail) = m.prompt("点击 (195, 432)");
            assert!(action.contains("删除/清空") && action.contains("「删除」"), "{action}");
            assert!(detail.contains("检测到「点击 (195, 432)」命中的控件"), "{detail}");
        });
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            let (action, detail) = m.prompt("tapping (195, 432)");
            assert!(action.contains("deletion / clearing") && action.contains("\"删除\""), "{action}");
            assert!(detail.contains("The target of tapping (195, 432)"), "{detail}");
        });
    }

    #[test]
    fn secret_input_field_classifier_detects_password_and_otp_without_false_positives() {
        // SecureTextField always classifies as Password regardless of label/name/value
        assert_eq!(classify_secret_input_field("SecureTextField", "", "", ""), Some(SecretFieldKind::Password));
        assert_eq!(
            classify_secret_input_field("XCUIElementTypeSecureTextField", "PIN", "", ""),
            Some(SecretFieldKind::Password)
        );
        // Plain TextField with password cues
        assert_eq!(classify_secret_input_field("TextField", "密码", "", ""), Some(SecretFieldKind::Password));
        assert_eq!(classify_secret_input_field("TextField", "", "Enter password", ""), Some(SecretFieldKind::Password));
        assert_eq!(classify_secret_input_field("TextField", "", "", "请输入密码"), Some(SecretFieldKind::Password));
        assert_eq!(classify_secret_input_field("TextField", "CVV", "", ""), Some(SecretFieldKind::Password));
        // Plain TextField/TextView/SearchField with OTP cues (OTP wins over generic password for "动态密码")
        assert_eq!(classify_secret_input_field("TextField", "验证码", "", ""), Some(SecretFieldKind::OneTimeCode));
        assert_eq!(
            classify_secret_input_field("TextField", "短信动态密码", "", ""),
            Some(SecretFieldKind::OneTimeCode)
        );
        assert_eq!(
            classify_secret_input_field("TextField", "One-Time Password", "", ""),
            Some(SecretFieldKind::OneTimeCode)
        );
        assert_eq!(
            classify_secret_input_field("TextField", "Verification Code", "", ""),
            Some(SecretFieldKind::OneTimeCode)
        );
        assert_eq!(classify_secret_input_field("TextField", "", "OTP", ""), Some(SecretFieldKind::OneTimeCode));
        assert_eq!(
            classify_secret_input_field("TextField", "", "", "请输入验证码"),
            Some(SecretFieldKind::OneTimeCode)
        );

        // Non-input elements never trigger
        assert_eq!(classify_secret_input_field("Button", "密码", "Password", "验证码"), None);
        assert_eq!(classify_secret_input_field("StaticText", "请输入密码", "", ""), None);

        // Search bars and normal chat/note drafts must NOT false-trigger
        assert_eq!(classify_secret_input_field("SearchField", "密码", "", ""), None);
        assert_eq!(classify_secret_input_field("SearchField", "Password", "", ""), None);
        assert_eq!(classify_secret_input_field("SearchField", "搜索密码", "", ""), None);
        assert_eq!(classify_secret_input_field("SearchField", "Search Passwords", "", ""), None);
        assert_eq!(classify_secret_input_field("TextField", "hotpot order", "", ""), None);
        assert_eq!(classify_secret_input_field("TextField", "Shopping list", "", ""), None);
        assert_eq!(classify_secret_input_field("TextView", "消息", "", "请问你收到验证码了吗？"), None);
        assert_eq!(classify_secret_input_field("TextView", "备忘录", "", "今天的密码管理器评测"), None);

        // Zero-plaintext prompt signature check
        let (action, detail) = SecretFieldKind::Password.task_prompt(12, "com.example.app");
        assert!(action.contains("密码") || action.contains("password"), "{action}");
        assert!(detail.contains("12") && detail.contains("com.example.app"), "{detail}");
    }
}
