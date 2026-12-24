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
}
