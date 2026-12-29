//! Unified text redaction for `doctor`, `diagnose`, UI/log outputs, and task reports (`1A` + `2B`).
//!
//! Keeps `ictl-ui` free of `serde_json` and higher-layer dependencies (D24):
//! - [`redact_otp`] / [`contains_otp_context`]: context-gated OTP redaction (`1A`).
//! - [`redact_report`]: `doctor` report redaction (UDIDs, non-loopback IPs, URL credentials/queries/fragments,
//!   emails, host home usernames) preserving loopback addresses, iOS versions, and port numbers.
//! - [`redact_diagnostics`]: strict idempotent redaction for diagnostic archives and exported reports, composing
//!   [`redact_report`], credential/token/key scrubbers, and [`redact_otp`].

mod otp;
mod report;

use std::sync::LazyLock;

use regex::Regex;

pub use otp::{OTP_PLACEHOLDER, RedactedText, contains_otp_context, redact_otp};
pub use report::redact_report;

/// `Authorization: Bearer <token>` (case-insensitive); captures header prefix + token body.
static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(Authorization\s*:\s*Bearer\s+)([^\s"'\\,;}\]]+)"#).expect("valid bearer regex")
});

/// Telegram Bot API token (`<8..12 digits>:<30..64 urlsafe base64 chars>`).
static TG_BOT_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{8,12}:[A-Za-z0-9_-]{30,64}").expect("valid telegram bot token regex"));

/// Well-known API key prefixes (`sk-...`, `ghp_...`, `gho_...`, `github_pat_...`).
static API_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|gho_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})")
        .expect("valid api key regex")
});

/// Sensitive key-value header (`token`, `password`, `passcode`, `api_key`, `apikey`, `secret`, `bark_key`), supporting
/// plain (`k=v`), quoted (`k="v"` / `k='v'`), JSON (`"token": "v"`), and escaped JSON (`\"password\":\"v\"`).
static KV_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[^A-Za-z0-9])(?:token|password|passcode|api_key|apikey|secret|bark_key)(?:\\"|["'])?[ \t]*[:=][ \t]*"#)
        .expect("valid kv secret key regex")
});

/// Redacts sensitive identifiers, network addresses, URL credentials/queries, emails, home paths, auth tokens,
/// API keys, key-value secrets, and context-gated OTPs from diagnostic logs and reports.
///
/// Returns `(redacted_text, redaction_count)`. Strictly idempotent: running `redact_diagnostics` a second time on its
/// own output returns `(same_text, 0)`.
pub fn redact_diagnostics(input: &str) -> (String, usize) {
    let (step1, mut count) = report::redact_report_counted(input);
    let (step2, n) = redact_bearer(&step1);
    count += n;
    let (step3, n) = redact_hex64(&step2);
    count += n;
    let (step4, n) = redact_telegram_tokens(&step3);
    count += n;
    let (step5, n) = redact_api_keys(&step4);
    count += n;
    let (step6, n) = redact_kv_secrets(&step5);
    count += n;
    let otp = redact_otp(&step6);
    count += otp.redacted_count;
    (otp.text, count)
}

fn redact_bearer(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut count = 0usize;
    for cap in BEARER_RE.captures_iter(input) {
        let full = cap.get(0).expect("full match");
        let prefix = cap.get(1).expect("prefix");
        let val = cap.get(2).expect("token");
        let v = val.as_str();
        if v.eq_ignore_ascii_case("<token>") || v.eq_ignore_ascii_case("<redacted>") {
            continue;
        }
        out.push_str(&input[last..full.start()]);
        out.push_str(prefix.as_str());
        out.push_str("<token>");
        last = full.end();
        count += 1;
    }
    if count == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[last..]);
    (out, count)
}

fn is_hex64_boundary(ch: Option<char>) -> bool {
    !ch.is_some_and(|c| c.is_ascii_alphanumeric())
}

fn redact_hex64(input: &str) -> (String, usize) {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut count = 0usize;
    while i < bytes.len() {
        let prev = input[..i].chars().next_back();
        if is_hex64_boundary(prev)
            && i + 64 <= bytes.len()
            && bytes[i..i + 64].iter().all(|b| b.is_ascii_hexdigit())
            && is_hex64_boundary(input[i + 64..].chars().next())
        {
            out.push_str("<token>");
            i += 64;
            count += 1;
            continue;
        }
        let ch = input[i..].chars().next().expect("i < bytes.len()");
        out.push(ch);
        i += ch.len_utf8();
    }
    if count == 0 { (input.to_owned(), 0) } else { (out, count) }
}

fn redact_telegram_tokens(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut count = 0usize;
    for m in TG_BOT_TOKEN_RE.find_iter(input) {
        let prev = input[..m.start()].chars().next_back();
        let next = input[m.end()..].chars().next();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric())
            || next.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            continue;
        }
        out.push_str(&input[last..m.start()]);
        out.push_str("<tg-token>");
        last = m.end();
        count += 1;
    }
    if count == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[last..]);
    (out, count)
}

fn redact_api_keys(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut count = 0usize;
    for m in API_KEY_RE.find_iter(input) {
        let prev = input[..m.start()].chars().next_back();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        out.push_str(&input[last..m.start()]);
        out.push_str("<api-key>");
        last = m.end();
        count += 1;
    }
    if count == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[last..]);
    (out, count)
}

fn is_kv_bare_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b'}' | b']' | b')' | b'\\')
}

fn is_kv_sentinel(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == OTP_PLACEHOLDER {
        return true;
    }
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
        && !inner.is_empty()
        && !inner.contains(['<', '>'])
    {
        return true;
    }
    if trimmed.chars().all(|c| c == '•' || c == '*') {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "true" | "false" | "null" | "none" | "0" | "1" | "on" | "off" | "yes" | "no"
    )
}

/// Parses one secret value starting at `rest` (immediately after `key[:=]`), returning
/// `(inner_start_offset, inner_end_offset, advance_end_offset)` relative to `rest`.
/// Preserves outer quotes (`"`, `'`, or JSON-escaped `\"`) so JSON structure stays valid.
fn scan_kv_value(rest: &str) -> Option<(usize, usize, usize)> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // 1. Escaped JSON string value: `\"...\"`
    if rest.starts_with(r#"\""#) {
        let mut i = 2usize;
        while i < bytes.len() {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                return None;
            }
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'"' {
                    return Some((2, i, i + 2));
                }
                i += 2;
                continue;
            }
            i += 1;
        }
        return None;
    }
    // 2. Double-quoted value: `"..."`
    if bytes[0] == b'"' {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                return None;
            }
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return Some((1, i, i + 1));
            }
            i += 1;
        }
        return None;
    }
    // 3. Single-quoted value: `'...'`
    if bytes[0] == b'\'' {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                return None;
            }
            if bytes[i] == b'\'' {
                return Some((1, i, i + 1));
            }
            i += 1;
        }
        return None;
    }
    // 4. Placeholder token like `<set (12 chars)>`, `<redacted>`, or `[OTP_REDACTED]`, only when cleanly terminated
    //    (followed by EOF, whitespace, or a structural delimiter) so `token=<abc>real_secret` falls through to branch 5.
    if rest.starts_with(OTP_PLACEHOLDER) {
        let end = OTP_PLACEHOLDER.len();
        if bytes.get(end).is_none_or(|&b| is_kv_bare_stop(b)) {
            return Some((0, end, end));
        }
        let mut i = end;
        while i < bytes.len() && !is_kv_bare_stop(bytes[i]) {
            i += 1;
        }
        return Some((0, i, i));
    }
    if bytes[0] == b'<'
        && let Some(close) = rest.find('>')
        && close > 1
        && !rest[1..close].contains(['\n', '\r', '<', '>'])
        && bytes.get(close + 1).is_none_or(|&b| is_kv_bare_stop(b))
    {
        return Some((0, close + 1, close + 1));
    }
    // 5. Bare value up to whitespace or structural delimiter.
    let mut i = 0usize;
    while i < bytes.len() && !is_kv_bare_stop(bytes[i]) {
        i += 1;
    }
    if i == 0 { None } else { Some((0, i, i)) }
}

fn redact_kv_secrets(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut count = 0usize;
    let mut search_from = 0usize;

    while let Some(m) = KV_KEY_RE.find_at(input, search_from) {
        let val_start = m.end();
        let Some((inner_s, inner_e, advance)) = scan_kv_value(&input[val_start..]) else {
            search_from = val_start;
            continue;
        };
        let abs_s = val_start + inner_s;
        let abs_e = val_start + inner_e;
        let raw_val = &input[abs_s..abs_e];
        if !is_kv_sentinel(raw_val) {
            out.push_str(&input[cursor..abs_s]);
            out.push_str("<redacted>");
            cursor = abs_e;
            count += 1;
        }
        search_from = val_start + advance;
    }

    if count == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[cursor..]);
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_diagnostics_scrubs_tokens_keys_kv_and_otps_while_keeping_diagnostics() {
        let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let tg = "123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij";
        let sample = format!(
            "\
Connected 00008130-001A2B3C4D5E6F78 at 192.168.1.42 (loopback 127.0.0.1:8200, [::1]:62078, iOS 27.3)
Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig
viewer_session={hex64}
tg={tg}
openai=sk-proj-abcdefghijklmnopqrstuvwxyz123456
gh=ghp_1234567890abcdefghij1234567890
gho=gho_1234567890abcdefghij1234567890
ghpat=github_pat_1234567890abcdefghij1234567890
plain password=hunter2 passcode: 482910 secret='my secret' bark_key=\"bk-123\"
json {{\"token\": \"tok_xyz\", \"has_token\": true, \"passcode\": false, \"api_key\": null, \"empty\": \"\"}}
escaped {{\\\"password\\\":\\\"supersecret\\\",\\\"token\\\":\\\"abc999\\\"}}
config TG_BOT_TOKEN=<set (46 chars)> BARK_KEY=<set (12 chars)>
sms 您的验证码是 739201，5分钟内有效
url https://alice:secret@host.example.com/v1?token=abc#frag
email alice@example.com path /Users/alice/.config/iphone-control/env"
        );

        let (out, count) = redact_diagnostics(&sample);
        assert!(count > 0, "{out}");
        assert!(!out.contains("00008130-001A2B3C4D5E6F78"), "{out}");
        assert!(out.contains("0000…6F78"), "{out}");
        assert!(out.contains("127.0.0.1:8200") && out.contains("[::1]:62078") && out.contains("iOS 27.3"), "{out}");
        assert!(out.contains("Authorization: Bearer <token>"), "{out}");
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"), "{out}");
        assert!(out.contains("viewer_session=<token>") && !out.contains(hex64), "{out}");
        assert!(out.contains("tg=<tg-token>") && !out.contains(tg), "{out}");
        assert!(out.contains("openai=<api-key>"), "{out}");
        assert!(out.contains("gh=<api-key>"), "{out}");
        assert!(out.contains("gho=<api-key>"), "{out}");
        assert!(out.contains("ghpat=<api-key>"), "{out}");
        assert!(out.contains("password=<redacted>") && !out.contains("hunter2"), "{out}");
        assert!(out.contains("passcode: <redacted>") && !out.contains("482910"), "{out}");
        assert!(out.contains("secret='<redacted>'") && !out.contains("my secret"), "{out}");
        assert!(out.contains("bark_key=\"<redacted>\"") && !out.contains("bk-123"), "{out}");
        assert!(
            out.contains(
                r#"{"token": "<redacted>", "has_token": true, "passcode": false, "api_key": null, "empty": ""}"#
            ),
            "{out}"
        );
        assert!(out.contains(r#"{\"password\":\"<redacted>\",\"token\":\"<redacted>\"}"#), "{out}");
        assert!(out.contains("TG_BOT_TOKEN=<set (46 chars)> BARK_KEY=<set (12 chars)>"), "{out}");
        assert!(out.contains("您的验证码是 [OTP_REDACTED]，5分钟内有效") && !out.contains("739201"), "{out}");
        assert!(out.contains("https://<redacted>@host.example.com/v1?<redacted>"), "{out}");
        assert!(out.contains("email <email> path ~/.config/iphone-control/env"), "{out}");

        // Strict idempotency: second run makes zero changes and preserves exact text.
        let (out2, count2) = redact_diagnostics(&out);
        assert_eq!(count2, 0, "second pass must perform zero redactions:\npass1={out}\npass2={out2}");
        assert_eq!(out2, out);
    }

    #[test]
    fn redact_diagnostics_preserves_booleans_and_sentinels_without_false_positives() {
        let safe = concat!(
            "has_token: true\n",
            "passcode: false\n",
            "token: null\n",
            "secret: None\n",
            "api_key=0\n",
            "password=1\n",
            "token=off\n",
            "passcode=yes\n",
            "password=••••••\n",
            "passcode=[OTP_REDACTED]\n",
            "Authorization: Bearer <token>\n",
            "https://<redacted>@example.com/api?<redacted>\n",
            "iOS 27.3 port 8200 127.0.0.1 ::1\n",
        );
        let (out, count) = redact_diagnostics(safe);
        assert_eq!(count, 0, "safe input must not trigger redactions:\n{out}");
        assert_eq!(out, safe);
    }

    /// Kills mutation M04 (`is_hex64_boundary`) and verifies `<...>` / `[OTP_REDACTED]` KV sentinel bypass hardening.
    #[test]
    fn redact_diagnostics_enforces_hex64_and_kv_sentinel_boundaries() {
        let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // 1. 65-char hex and alphanumeric-adjacent 64-hex MUST NOT be partially replaced.
        for untouched in [format!("{hex64}a"), format!("abc{hex64}"), format!("{hex64}z"), format!("x{hex64}y")] {
            let (out, count) = redact_diagnostics(&untouched);
            assert_eq!(count, 0, "non-boundary 64-hex must stay intact: {untouched} -> {out}");
            assert_eq!(out, untouched);
        }

        // Exact 64-hex delimited by punctuation IS redacted cleanly.
        let delimited = format!("id={hex64}, ok");
        let (out, count) = redact_diagnostics(&delimited);
        assert_eq!(out, "id=<token>, ok");
        assert_eq!(count, 1);

        // 2. Angle-bracket / OTP-placeholder KV sentinel bypasses MUST be redacted in full.
        let bypasses = concat!(
            "password=\"<x>real_secret<y>\"\n",
            "token=<abc>real_secret\n",
            "token=<x>real_secret<y>\n",
            "secret=<<nested_secret>>\n",
            "passcode=[OTP_REDACTED]real_secret\n",
            "safe_keep token=<redacted>, secret=<set (12 chars)>\n",
        );
        let (clean, c) = redact_diagnostics(bypasses);
        assert_eq!(c, 5, "expected all 5 bypass payloads redacted:\n{clean}");
        assert!(!clean.contains("real_secret"), "{clean}");
        assert!(!clean.contains("nested_secret"), "{clean}");
        assert!(clean.contains("password=\"<redacted>\"\n"), "{clean}");
        assert!(clean.contains("token=<redacted>\n"), "{clean}");
        assert!(clean.contains("secret=<redacted>\n"), "{clean}");
        assert!(clean.contains("passcode=<redacted>\n"), "{clean}");
        assert!(clean.contains("safe_keep token=<redacted>, secret=<set (12 chars)>"), "{clean}");

        // Second pass remains strictly idempotent (`count == 0`).
        let (clean2, c2) = redact_diagnostics(&clean);
        assert_eq!(c2, 0, "second pass must perform zero redactions:\n{clean2}");
        assert_eq!(clean2, clean);
    }
}
