//! Opaque secret handle syntax validation for `iphone_fill_secret` (`1C`).
//!
//! Secret values never cross the LLM / MCP / task-log / wire boundary: callers pass an opaque handle
//! of the form `env://ICTL_SECRET_<NAME>` and the daemon resolves the value locally from its own
//! environment, fills a verified `SecureTextField`, and scrubs memory and clipboard immediately.

use std::fmt;

use crate::env::SECRET_ENV_PREFIX;

/// Only supported handle scheme in `1C` (strictly lowercase).
pub const SECRET_HANDLE_SCHEME: &str = "env://";

/// Maximum allowed length (in ASCII bytes/characters) of the environment variable name after `env://`,
/// including the `ICTL_SECRET_` prefix.
pub const SECRET_ENV_MAX_NAME_LEN: usize = 128;

/// Replacement stored in task logs / SSE events whenever an `iphone_fill_secret` call passes an invalid `handle`
/// (prevents hallucinated raw passwords from ever landing on disk or in live task streams).
pub const INVALID_SECRET_HANDLE_PLACEHOLDER: &str = "[INVALID_SECRET_HANDLE]";

/// Strict allowlist of non-secret argument keys permitted to remain readable in task logs for `iphone_fill_secret`
/// (`1C`). Every key outside this allowlist (e.g. hallucinated `"password"`, `"secret"`, `"text"`, `"value"`) has its
/// value replaced with `hidden` before persistence or broadcast.
pub const FILL_SECRET_ALLOWED_ARG_KEYS: &[&str] = &[
    "tool",
    "handle",
    "submit",
    "then",
    "then_filter",
    "then_region",
    "then_settle",
    "settle_timeout",
    "expect_text",
    "expect_disappeared",
    "expect_timeout",
    "expect_screen_gen",
];

/// Sanitizes an `iphone_fill_secret` / `fill_secret` JSON argument object in place before logging or SSE broadcast:
/// - Keeps `"handle"` ONLY when it is a string passing [`validate_secret_handle`]; otherwise replaces it with
///   [`INVALID_SECRET_HANDLE_PLACEHOLDER`].
/// - Replaces the value of every key outside [`FILL_SECRET_ALLOWED_ARG_KEYS`] with `hidden`.
pub fn scrub_fill_secret_args(obj: &mut serde_json::Map<String, serde_json::Value>, hidden: &str) {
    if let Some(val) = obj.get_mut("handle") {
        let valid = val.as_str().is_some_and(|h| validate_secret_handle(h).is_ok());
        if !valid {
            *val = serde_json::Value::String(INVALID_SECRET_HANDLE_PLACEHOLDER.to_owned());
        }
    }
    for (k, v) in obj.iter_mut() {
        if !FILL_SECRET_ALLOWED_ARG_KEYS.contains(&k.as_str()) {
            *v = serde_json::Value::String(hidden.to_owned());
        }
    }
}

fn collect_nonempty_json_strings(v: &serde_json::Value, depth: usize, out: &mut Vec<String>) {
    if depth > 16 {
        return;
    }
    match v {
        serde_json::Value::String(s) if !s.is_empty() => out.push(s.clone()),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_nonempty_json_strings(item, depth + 1, out);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                collect_nonempty_json_strings(val, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Collects any potentially leaked raw secret strings from an `iphone_fill_secret` argument map (invalid non-empty
/// `"handle"` values plus string values stored under unknown keys outside [`FILL_SECRET_ALLOWED_ARG_KEYS`]) so
/// `TaskStepDone` summaries also scrub them out.
pub fn collect_fill_secret_leaks(obj: &serde_json::Map<String, serde_json::Value>, out: &mut Vec<String>) {
    if let Some(val) = obj.get("handle") {
        match val {
            serde_json::Value::String(h) => {
                if !h.is_empty() && validate_secret_handle(h).is_err() {
                    out.push(h.clone());
                    if let Some((_, rest)) = h.split_once("://")
                        && !rest.is_empty()
                        && !rest.starts_with(SECRET_ENV_PREFIX)
                    {
                        out.push(rest.to_owned());
                    }
                }
            }
            other => collect_nonempty_json_strings(other, 1, out),
        }
    }
    for (k, v) in obj {
        if !FILL_SECRET_ALLOWED_ARG_KEYS.contains(&k.as_str()) {
            collect_nonempty_json_strings(v, 1, out);
        }
    }
}

/// Why a secret handle string was rejected by [`validate_secret_handle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretHandleError {
    /// Empty, contains leading/trailing whitespace, or contains any control character.
    EmptyOrControlChars,
    /// Uses a missing or unsupported scheme (for example `keychain://`, `file://`, `ENV://`, or a bare variable name).
    UnsupportedScheme { scheme: Option<String> },
    /// Variable name does not start with `ICTL_SECRET_`.
    MissingPrefix,
    /// Variable name has no suffix after `ICTL_SECRET_` (i.e. bare `env://ICTL_SECRET_`).
    EmptySuffix,
    /// Variable name exceeds [`SECRET_ENV_MAX_NAME_LEN`] characters.
    TooLong,
    /// Variable name contains characters outside `[A-Z0-9_]` (including lowercase letters, hyphens, spaces, or non-ASCII).
    InvalidCharacters,
}

impl fmt::Display for SecretHandleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let example = format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}<NAME>");
        match self {
            Self::EmptyOrControlChars => f.write_str(&ictl_l10n::trf!(
                "密钥句柄不能为空，且不能包含首尾空白或控制字符；请使用 {example} 格式",
                "Secret handle must be non-empty with no leading/trailing whitespace or control characters; use {example}"
            )),
            Self::UnsupportedScheme { scheme: Some(scheme) } => f.write_str(&ictl_l10n::trf!(
                "暂不支持密钥句柄协议 `{scheme}://`，当前仅支持 {example}（前缀必须为精确小写 env://）",
                "Secret handle scheme `{scheme}://` is not supported yet; only {example} is supported (exact lowercase env:// prefix required)"
            )),
            Self::UnsupportedScheme { scheme: None } => f.write_str(&ictl_l10n::trf!(
                "密钥句柄格式无效，当前仅支持 {example}",
                "Invalid secret handle format; only {example} is supported"
            )),
            Self::MissingPrefix => f.write_str(&ictl_l10n::trf!(
                "出于安全限制，密钥句柄仅允许读取以 {SECRET_ENV_PREFIX} 开头的环境变量（格式：{example}）",
                "For security, secret handles may only reference environment variables prefixed with {SECRET_ENV_PREFIX} (format: {example})"
            )),
            Self::EmptySuffix => f.write_str(&ictl_l10n::trf!(
                "密钥句柄缺少变量后缀名称，请使用 {example}",
                "Secret handle is missing the variable name suffix; use {example}"
            )),
            Self::TooLong => f.write_str(&ictl_l10n::trf!(
                "密钥句柄环境变量名不能超过 {SECRET_ENV_MAX_NAME_LEN} 个字符",
                "Secret handle environment variable name must be at most {SECRET_ENV_MAX_NAME_LEN} characters"
            )),
            Self::InvalidCharacters => f.write_str(&ictl_l10n::trf!(
                "密钥句柄环境变量名只能包含大写字母、数字和下划线（[A-Z0-9_]），请使用 {example}",
                "Secret handle environment variable name may only contain uppercase ASCII letters, digits, and underscores ([A-Z0-9_]); use {example}"
            )),
        }
    }
}

impl std::error::Error for SecretHandleError {}

/// Validates an opaque secret handle and returns the referenced environment variable name (`ICTL_SECRET_<NAME>`).
///
/// Rules (all fail-closed):
/// - Rejects empty strings, leading/trailing whitespace, or any control character (`c.is_control()`).
/// - Requires exact lowercase `"env://"` scheme prefix (rejects `keychain://`, `file://`, `ENV://`, etc.).
/// - Extracted `<VAR>` must start with [`SECRET_ENV_PREFIX`] (`ICTL_SECRET_`), have at least 1 suffix character,
///   have length `<= SECRET_ENV_MAX_NAME_LEN` (128), and contain only `[A-Z0-9_]`.
pub fn validate_secret_handle(handle: &str) -> Result<&str, SecretHandleError> {
    if handle.is_empty() || handle != handle.trim() || handle.chars().any(char::is_control) {
        return Err(SecretHandleError::EmptyOrControlChars);
    }
    let Some(var_name) = handle.strip_prefix(SECRET_HANDLE_SCHEME) else {
        let scheme = handle
            .split_once("://")
            .map(|(s, _)| s)
            .filter(|s| {
                !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            })
            .map(str::to_owned);
        return Err(SecretHandleError::UnsupportedScheme { scheme });
    };
    if !var_name.starts_with(SECRET_ENV_PREFIX) {
        return Err(SecretHandleError::MissingPrefix);
    }
    let suffix = &var_name[SECRET_ENV_PREFIX.len()..];
    if suffix.is_empty() {
        return Err(SecretHandleError::EmptySuffix);
    }
    if var_name.len() > SECRET_ENV_MAX_NAME_LEN {
        return Err(SecretHandleError::TooLong);
    }
    if !var_name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
        return Err(SecretHandleError::InvalidCharacters);
    }
    Ok(var_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_secret_handle_accepts_valid_names_and_rejects_escape_attempts() {
        let valid_var = format!("{SECRET_ENV_PREFIX}LOGIN_PASS_2");
        let valid_handle = format!("{SECRET_HANDLE_SCHEME}{valid_var}");
        assert_eq!(validate_secret_handle(&valid_handle), Ok(valid_var.as_str()));

        // Exact boundary: 1 suffix char and max 128 total chars.
        let one_char_var = format!("{SECRET_ENV_PREFIX}A");
        assert_eq!(validate_secret_handle(&format!("{SECRET_HANDLE_SCHEME}{one_char_var}")), Ok(one_char_var.as_str()));
        let max_suffix = "X".repeat(SECRET_ENV_MAX_NAME_LEN - SECRET_ENV_PREFIX.len());
        let max_var = format!("{SECRET_ENV_PREFIX}{max_suffix}");
        assert_eq!(max_var.len(), SECRET_ENV_MAX_NAME_LEN);
        assert_eq!(validate_secret_handle(&format!("{SECRET_HANDLE_SCHEME}{max_var}")), Ok(max_var.as_str()));

        // 129 chars rejected.
        let too_long = format!("{SECRET_HANDLE_SCHEME}{max_var}Y");
        assert_eq!(validate_secret_handle(&too_long), Err(SecretHandleError::TooLong));

        // Empty / whitespace / control chars rejected.
        for bad in [
            "",
            " ",
            &format!(" {valid_handle}"),
            &format!("{valid_handle} "),
            &format!("{valid_handle}\n"),
            &format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}A\0B"),
            &format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}A\tB"),
        ] {
            assert_eq!(validate_secret_handle(bad), Err(SecretHandleError::EmptyOrControlChars), "input={bad:?}");
        }

        // Unsupported schemes (including uppercase ENV://, keychain://, file://, bare var name).
        assert_eq!(
            validate_secret_handle("keychain://my-login"),
            Err(SecretHandleError::UnsupportedScheme { scheme: Some("keychain".into()) })
        );
        assert_eq!(
            validate_secret_handle("file:///etc/passwd"),
            Err(SecretHandleError::UnsupportedScheme { scheme: Some("file".into()) })
        );
        assert_eq!(
            validate_secret_handle(&format!("ENV://{valid_var}")),
            Err(SecretHandleError::UnsupportedScheme { scheme: Some("ENV".into()) })
        );
        assert_eq!(validate_secret_handle(&valid_var), Err(SecretHandleError::UnsupportedScheme { scheme: None }));

        // Missing ICTL_SECRET_ prefix (arbitrary env exfiltration attempts).
        for arbitrary in
            ["env://IPHONE_CONTROL_VIEWER_TOKEN", "env://AWS_SECRET_ACCESS_KEY", "env://HOME", "env://ictl_secret_DEMO"]
        {
            assert_eq!(validate_secret_handle(arbitrary), Err(SecretHandleError::MissingPrefix), "input={arbitrary:?}");
        }

        // Bare prefix with empty suffix.
        assert_eq!(
            validate_secret_handle(&format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}")),
            Err(SecretHandleError::EmptySuffix)
        );

        // Invalid characters after valid prefix.
        for bad_chars in [
            format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}lower"),
            format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}BAD-DASH"),
            format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}BAD SPACE"),
            format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}BAD.DOT"),
            format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}密码"),
        ] {
            assert_eq!(
                validate_secret_handle(&bad_chars),
                Err(SecretHandleError::InvalidCharacters),
                "input={bad_chars:?}"
            );
        }
    }

    #[test]
    fn scrub_fill_secret_args_and_collect_leaks_hide_invalid_handles_and_unknown_keys() {
        let valid_handle = format!("{SECRET_HANDLE_SCHEME}{SECRET_ENV_PREFIX}DEMO");
        let mut ok_obj = serde_json::json!({
            "tool": "iphone_fill_secret",
            "handle": valid_handle,
            "submit": true,
            "then": "elements",
            "expect_text": "Welcome",
            "expect_screen_gen": 5
        })
        .as_object()
        .unwrap()
        .clone();
        let mut ok_leaks = Vec::new();
        collect_fill_secret_leaks(&ok_obj, &mut ok_leaks);
        assert!(ok_leaks.is_empty(), "valid args must have no leaks: {ok_leaks:?}");
        let orig = ok_obj.clone();
        scrub_fill_secret_args(&mut ok_obj, "••••••");
        assert_eq!(ok_obj, orig, "valid allowlisted args must remain intact");

        // Hallucinated raw password in handle + unknown extra keys (`password`, `text`, nested `extra`).
        let mut bad_obj = serde_json::json!({
            "handle": "env://MyRawPassword123!",
            "password": "ExtraRawPassword456!",
            "text": "AlsoSecret789!",
            "extra": {"nested": "NestedSecret000!"},
            "submit": false
        })
        .as_object()
        .unwrap()
        .clone();
        let mut leaks = Vec::new();
        collect_fill_secret_leaks(&bad_obj, &mut leaks);
        assert!(leaks.contains(&"env://MyRawPassword123!".to_owned()), "{leaks:?}");
        assert!(leaks.contains(&"MyRawPassword123!".to_owned()), "{leaks:?}");
        assert!(leaks.contains(&"ExtraRawPassword456!".to_owned()), "{leaks:?}");
        assert!(leaks.contains(&"AlsoSecret789!".to_owned()), "{leaks:?}");
        assert!(leaks.contains(&"NestedSecret000!".to_owned()), "{leaks:?}");

        scrub_fill_secret_args(&mut bad_obj, "••••••");
        assert_eq!(bad_obj["handle"], INVALID_SECRET_HANDLE_PLACEHOLDER);
        assert_eq!(bad_obj["password"], "••••••");
        assert_eq!(bad_obj["text"], "••••••");
        assert_eq!(bad_obj["extra"], "••••••");
        assert_eq!(bad_obj["submit"], false);

        // Non-string handle (e.g. number or object) is also replaced.
        let mut non_str = serde_json::json!({"handle": 999888, "secret": 1234}).as_object().unwrap().clone();
        scrub_fill_secret_args(&mut non_str, "••••••");
        assert_eq!(non_str["handle"], INVALID_SECRET_HANDLE_PLACEHOLDER);
        assert_eq!(non_str["secret"], "••••••");
    }
}
