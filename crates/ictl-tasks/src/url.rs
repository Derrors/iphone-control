//! URL scheme normalization and pre-execution safety classification (`1B`).
//!
//! Enforced both at daemon preflight (`check_request` and `Daemon::open_url`, covering all callers) and inside
//! `ictl-tasks` (`PendingAdmission::next_gate`, `out_of_scope`, `Task::check_scope`) so dangerous or obfuscated
//! schemes are hard-denied without unlocking the phone or showing a confirmation card, while high-risk system and
//! communication schemes unconditionally require a single-shot human confirmation in any AI task.

/// Hard-denied schemes across ALL callers (AI tasks, standalone MCP, CLI, viewer).
///
/// Note: App Store links use `itms-apps` / `itms-appss` and are intentionally NOT in this list.
const BLOCKED_SCHEMES: &[&str] =
    &["javascript", "data", "file", "blob", "vbscript", "shortcuts", "workflow", "itms-services"];

/// High-risk system/communication schemes that require unconditional single-shot human confirmation in ANY AI task
/// (whether or not `--app` is set); approving them never widens the task's `--app` scope.
const CONFIRM_IN_TASK_SCHEMES: &[&str] =
    &["tel", "telprompt", "sms", "facetime", "facetime-audio", "mailto", "prefs", "app-prefs"];

/// Maximum sanitized character length included in a malformed-scheme refusal message.
const MAX_SANITIZED_SCHEME_CHARS: usize = 64;

/// Classification of a URL's scheme for pre-execution safety gating (`1B`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlSchemeClass {
    /// Hard-denied across ALL callers (AI tasks, standalone MCP, CLI, viewer).
    /// Includes malformed/obfuscated schemes containing ASCII control characters, whitespace, or non-RFC-3986
    /// characters before `:`.
    Blocked { scheme: String, malformed: bool },
    /// High-risk system/communication schemes requiring unconditional single-shot human confirmation inside ANY AI
    /// task (scoped or unscoped); approval NEVER widens task `--app` scope.
    ConfirmInTask(String),
    /// `http` / `https` (maps to `com.apple.mobilesafari` in scoped tasks).
    Web,
    /// Ordinary app custom schemes (e.g. `weixin://`, `maps://`, `itms-apps://`), or empty / scheme-less strings
    /// handed to the existing URL validation error path.
    Other(String),
}

/// Formats a malformed scheme prefix into printable ASCII only and bounds its length so raw control sequences
/// (e.g. `\r`, `\n`, ANSI escapes) cannot inject into logs or terminals.
fn sanitize_malformed_scheme(prefix: &str) -> String {
    let mut out = String::new();
    let mut chars_written = 0usize;
    let mut truncated = false;
    for ch in prefix.chars() {
        let piece = if ch.is_ascii_graphic() {
            ch.to_string()
        } else if ch.is_ascii() {
            format!("\\x{:02x}", ch as u32)
        } else {
            ch.escape_unicode().to_string()
        };
        let piece_len = piece.chars().count();
        if chars_written + piece_len > MAX_SANITIZED_SCHEME_CHARS {
            truncated = true;
            break;
        }
        out.push_str(&piece);
        chars_written += piece_len;
    }
    if truncated {
        out.push_str("...");
    }
    out
}

/// Classifies `raw` strictly by its scheme prefix before the first `:`.
///
/// Anti-obfuscation contract:
/// - Empty or whitespace-only strings return `Other("")` so existing empty-URL error paths run unchanged.
/// - Only leading/trailing ASCII spaces (`' '`) are stripped before locating `:` — NEVER `str::trim()`, which would
///   silently strip leading `\t`/`\n`/`\r` or Unicode whitespace (e.g. `"\tjavascript:1"`, `"\nhttps://example.com"`).
/// - Strings without `:` return `Other("")` so existing invalid-URL error paths (`native_app_for_url` / WDA) stay
///   intact.
/// - Any scheme prefix that is empty, contains ASCII control characters (`<= 0x1F || == 0x7F`), whitespace, or
///   otherwise violates RFC 3986 (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`) returns
///   `Blocked { malformed: true, .. }`.
pub fn classify_url_scheme(raw: &str) -> UrlSchemeClass {
    if raw.trim().is_empty() {
        return UrlSchemeClass::Other(String::new());
    }
    let trimmed = raw.trim_matches(' ');
    let Some((prefix, _)) = trimmed.split_once(':') else {
        return UrlSchemeClass::Other(String::new());
    };
    let bytes = prefix.as_bytes();
    let valid_rfc3986 = !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    if !valid_rfc3986 {
        return UrlSchemeClass::Blocked { scheme: sanitize_malformed_scheme(prefix), malformed: true };
    }
    let scheme = prefix.to_ascii_lowercase();
    if BLOCKED_SCHEMES.contains(&scheme.as_str()) {
        UrlSchemeClass::Blocked { scheme, malformed: false }
    } else if CONFIRM_IN_TASK_SCHEMES.contains(&scheme.as_str()) {
        UrlSchemeClass::ConfirmInTask(scheme)
    } else if scheme == "http" || scheme == "https" {
        UrlSchemeClass::Web
    } else {
        UrlSchemeClass::Other(scheme)
    }
}

/// Bilingual caller-facing refusal text for a [`UrlSchemeClass::Blocked`] verdict.
pub fn blocked_url_message(scheme: &str, malformed: bool) -> String {
    if malformed {
        if scheme.is_empty() {
            ictl_l10n::tr!(
                "拒绝打开链接：URL 协议头格式非法或包含混淆字符（已拦截，未发送）",
                "Refused to open URL: malformed or obfuscated URL scheme (blocked before sending)"
            )
            .into()
        } else {
            ictl_l10n::trf!(
                "拒绝打开链接：URL 协议头格式非法或包含混淆字符（{scheme}），已拦截，未发送",
                "Refused to open URL: malformed or obfuscated URL scheme ({scheme}); blocked before sending"
            )
        }
    } else {
        ictl_l10n::trf!(
            "拒绝打开危险协议链接（{scheme}:）：该协议已被安全策略禁止（已拦截，未发送）",
            "Refused to open dangerous URL scheme ({scheme}:): blocked by safety policy before sending"
        )
    }
}
