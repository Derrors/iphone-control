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
}
