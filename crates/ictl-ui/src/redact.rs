//! Context-gated one-time passcode (OTP) redaction for UI text and logs (`1A`).
//!
//! Pure functions applied ONLY at untrusted output and search/oracle boundaries (never inside `Daemon::tree`,
//! `ictl-unlock`, `settle` comparison, or `sensitive_check`). Two-stage gating requires an explicit OTP context
//! cue before redacting candidate codes, with hard exclusions for durations, dates/times, currency amounts,
//! customer-service hotlines, pickup codes (`取件码`), and lock-screen passcode progress indicators.

use std::sync::LazyLock;

use regex::Regex;

/// Placeholder replacing a redacted one-time passcode.
pub const OTP_PLACEHOLDER: &str = "[OTP_REDACTED]";

/// Result of redacting one-time passcodes (OTPs) from UI text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactedText {
    pub text: String,
    pub redacted_count: usize,
}

/// Chinese OTP context trigger phrases (`取件码` is intentionally excluded: parcel pickup codes are not account secrets).
const ZH_TRIGGERS: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "短信码",
    "一次性密码",
    "一次性代码",
    "安全码",
    "口令码",
    "认证码",
    "登录码",
    "确认码",
];

/// English multi-word OTP context trigger phrases (ASCII case-insensitive, word-bounded).
const EN_TRIGGER_PATTERN: &str = r"(?i)(?:^|[^A-Za-z0-9])(verification\s+code|verify\s+code|security\s+code|one[-\s]?time\s+(?:code|password|passcode)|mfa\s+code|auth(?:entication)?\s+code|login\s+code|sign[-\s]?in\s+code|confirmation\s+code|your\s+code\s+is|passcode\s+is|otp|2fa)(?:[^A-Za-z0-9]|$)";

/// Google verification code format (`G-123456`) with strict non-alphanumeric boundaries (avoids `PG-123456` / `G-12345678`).
static GOOGLE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[^A-Za-z0-9])(G-\d{6})($|[^A-Za-z0-9])").expect("valid google otp regex"));

static EN_TRIGGER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(EN_TRIGGER_PATTERN).expect("valid en trigger regex"));

/// Candidate numeric OTP tokens (4-8 digits, or split 3+3 / 4+4 with single space or hyphen, or `G-123456`).
static CANDIDATE_NUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:G-\d{6}|\d{3}[ -]\d{3}|\d{4}[ -]\d{4}|\d{4,8})").expect("valid numeric otp candidate regex")
});

/// Candidate alphanumeric mixed OTP tokens (6-8 ASCII chars containing BOTH letter and digit) directly following a
/// cue delimiter (`验证码`/`code`/`是`/`为`/`:`/`：`).
static ALPHANUM_AFTER_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:验证码|校验码|动态码|动态密码|短信码|一次性密码|一次性代码|安全码|口令码|认证码|登录码|确认码|code|passcode|password|otp|2fa)(?:\s*(?:is|for|是|为|[:：]))?\s*[:：]?\s*([A-Za-z0-9]{6,8})")
        .expect("valid alphanum otp regex")
});

/// Maximum character distance before a trigger cue to treat a candidate code as belonging to it (e.g. `482910 是您的验证码`).
const WINDOW_BEFORE_CHARS: usize = 20;
/// Maximum character distance after a trigger cue to treat a candidate code as belonging to it.
const WINDOW_AFTER_CHARS: usize = 56;

/// Lock-screen passcode progress indicators that must NEVER be touched (defense-in-depth alongside internal unredacted trees).
fn is_lockscreen_progress(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("位数")
        || lower.contains("values entered")
        || (lower.contains("digit passcode") && lower.contains("entered"))
}

/// Finds all byte spans `(start, end)` of OTP context cues in `text`.
fn trigger_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for &kw in ZH_TRIGGERS {
        let mut off = 0;
        while let Some(pos) = text[off..].find(kw) {
            let start = off + pos;
            let end = start + kw.len();
            spans.push((start, end));
            off = end;
        }
    }
    for cap in EN_TRIGGER_RE.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            spans.push((m.start(), m.end()));
        }
    }
    for cap in GOOGLE_CODE_RE.captures_iter(text) {
        if let Some(m) = cap.get(2) {
            spans.push((m.start(), m.end()));
        }
    }
    spans.sort_unstable_by_key(|s| s.0);
    spans
}

/// Returns `true` when `text` contains an OTP verification-code context cue (Chinese/English trigger or `G-123456`).
pub fn contains_otp_context(text: &str) -> bool {
    if text.is_empty() || is_lockscreen_progress(text) {
        return false;
    }
    !trigger_spans(text).is_empty()
}

/// Whether byte span `[start, end)` sits inside the same line/sentence proximity window of at least one trigger cue.
fn within_trigger_window(text: &str, start: usize, end: usize, triggers: &[(usize, usize)]) -> bool {
    for &(ts, te) in triggers {
        // Trigger inside or overlapping candidate (e.g. `G-123456` triggers itself).
        if start <= te && ts <= end {
            return true;
        }
        if start >= te {
            let between = &text[te..start];
            if !between.contains('\n') && between.chars().count() <= WINDOW_AFTER_CHARS {
                return true;
            }
        } else if ts >= end {
            let between = &text[end..ts];
            if !between.contains('\n') && between.chars().count() <= WINDOW_BEFORE_CHARS {
                return true;
            }
        }
    }
    false
}

/// Checks whether candidate span `[start, end)` is cleanly delimited (not part of a longer number/word/date/time).
fn has_clean_boundaries(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    if before.is_some_and(|c| c.is_ascii_alphanumeric()) || after.is_some_and(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    true
}

/// Hard exclusions that must NEVER be redacted even inside an OTP message.
fn is_excluded_candidate(text: &str, start: usize, end: usize) -> bool {
    let raw = &text[start..end];
    let before = &text[..start];
    let after = &text[end..];
    let before_trim = before.trim_end();
    let after_trim = after.trim_start();

    // 1. Date / time patterns: `2026-12-29`, `2026/12/29`, `14:30`, `2026年`
    if before.ends_with(['-', '/'])
        && before[..before.len() - 1].chars().next_back().is_some_and(|c| c.is_ascii_digit())
    {
        return true;
    }
    if after.starts_with(['-', '/']) && after[1..].chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    if (before.ends_with(':') && before[..before.len() - 1].chars().next_back().is_some_and(|c| c.is_ascii_digit()))
        || (after.starts_with(':') && after[1..].chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if after_trim.starts_with('年') || after_trim.starts_with('月') || after_trim.starts_with('日') {
        return true;
    }

    // 2. Duration suffix right after the digits: `5分钟`, `10 min`, `30秒`, `2 hours`
    const DURATION_ZH: &[&str] = &["分钟", "分", "秒钟", "秒", "小时", "天"];
    if DURATION_ZH.iter().any(|u| after_trim.starts_with(u)) {
        return true;
    }
    let after_word: String = after_trim.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let after_word_lower = after_word.to_ascii_lowercase();
    if matches!(
        after_word_lower.as_str(),
        "min" | "mins" | "minute" | "minutes" | "sec" | "secs" | "second" | "seconds" | "hr" | "hrs" | "hour" | "hours"
    ) {
        return true;
    }

    // 3. Currency / price: prefix `¥`/`￥`/`$`/`€`/`£`/`USD`/`CNY`/`RMB` or suffix `元`/`块`
    if before_trim.ends_with(['¥', '￥', '$', '€', '£']) {
        return true;
    }
    let before_upper = before_trim.to_ascii_uppercase();
    if ["USD", "CNY", "RMB", "EUR", "GBP"].iter().any(|c| before_upper.ends_with(c)) {
        return true;
    }
    if after_trim.starts_with(['元', '块'])
        || (after.starts_with('.') && after[1..].chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if before.ends_with('.') && before[..before.len() - 1].chars().next_back().is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }

    // 4. Customer service hotline right after `客服`/`热线`/`致电`/`拨打`/`call`/`dial`
    let tail_before: String = before_trim.chars().rev().take(12).collect::<String>().chars().rev().collect();
    let tail_before_lower = tail_before.to_ascii_lowercase();
    let hotline_window = tail_before.trim_end_matches([':', '：', ' ', '-', '（', '(']);
    let hotline_lower = tail_before_lower.trim_end_matches([':', '：', ' ', '-', '（', '(']);
    if ["客服", "热线", "致电", "拨打", "电话", "联系"].iter().any(|k| hotline_window.ends_with(k))
        || ["call", "dial", "hotline", "support"].iter().any(|k| {
            hotline_lower.ends_with(k)
                && hotline_lower
                    .strip_suffix(k)
                    .is_none_or(|p| p.chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric()))
        })
    {
        return true;
    }

    // 5. Parcel pickup code right before digits (`取件码 8821`) even if the same screen also mentions another cue
    if hotline_window.ends_with("取件码") {
        return true;
    }

    // 6. Order / tracking number prefix (`订单号`, `单号`, `order`)
    if ["订单号", "订单编号", "单号"].iter().any(|k| hotline_window.ends_with(k))
        || hotline_lower.ends_with("order #")
        || hotline_lower.ends_with("order")
    {
        return true;
    }

    // 7. Year prefix like `2026-12`
    if raw.starts_with("20") && raw.len() == 4 && after.starts_with(['-', '/']) {
        return true;
    }

    false
}

/// Redacts one-time passcodes (OTPs) from `text` when an OTP context cue is present.
///
/// Returns the unchanged string with `redacted_count == 0` when no OTP context cue or candidate code matches.
pub fn redact_otp(text: &str) -> RedactedText {
    if text.is_empty() || is_lockscreen_progress(text) {
        return RedactedText { text: text.to_owned(), redacted_count: 0 };
    }
    let triggers = trigger_spans(text);
    if triggers.is_empty() {
        return RedactedText { text: text.to_owned(), redacted_count: 0 };
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();

    // 1. Numeric / grouped / Google `G-123456` candidates
    for m in CANDIDATE_NUM_RE.find_iter(text) {
        let (start, end) = (m.start(), m.end());
        if !has_clean_boundaries(text, start, end) {
            continue;
        }
        if !within_trigger_window(text, start, end, &triggers) {
            continue;
        }
        if is_excluded_candidate(text, start, end) {
            continue;
        }
        ranges.push((start, end));
    }

    // 2. Mixed alphanumeric 6-8 char codes directly following a cue (`验证码：A1B2C3`, `code: 9X4K2M`)
    for cap in ALPHANUM_AFTER_CUE_RE.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let (start, end) = (m.start(), m.end());
            let tok = m.as_str();
            let has_letter = tok.bytes().any(|b| b.is_ascii_alphabetic());
            let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
            if has_letter
                && has_digit
                && has_clean_boundaries(text, start, end)
                && !is_excluded_candidate(text, start, end)
            {
                ranges.push((start, end));
            }
        }
    }

    if ranges.is_empty() {
        return RedactedText { text: text.to_owned(), redacted_count: 0 };
    }

    // Sort and merge overlapping spans so each OTP is replaced cleanly once.
    ranges.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }

    let mut out = String::with_capacity(text.len() + merged.len() * OTP_PLACEHOLDER.len());
    let mut cursor = 0usize;
    for &(s, e) in &merged {
        out.push_str(&text[cursor..s]);
        out.push_str(OTP_PLACEHOLDER);
        cursor = e;
    }
    out.push_str(&text[cursor..]);

    RedactedText { text: out, redacted_count: merged.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_chinese_english_split_google_and_alphanumeric_otps() {
        let r = redact_otp("您的验证码是 482910，5分钟内有效");
        assert_eq!(r.text, "您的验证码是 [OTP_REDACTED]，5分钟内有效");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("Your verification code is 123-456. Expires in 10 minutes.");
        assert_eq!(r.text, "Your verification code is [OTP_REDACTED]. Expires in 10 minutes.");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("Security code: 123 456 (valid for 5 min)");
        assert_eq!(r.text, "Security code: [OTP_REDACTED] (valid for 5 min)");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("G-987654 is your Google verification code");
        assert_eq!(r.text, "[OTP_REDACTED] is your Google verification code");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("482910 是您的登录验证码，请勿泄露");
        assert_eq!(r.text, "[OTP_REDACTED] 是您的登录验证码，请勿泄露");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("一次性密码：A9K4M2");
        assert_eq!(r.text, "一次性密码：[OTP_REDACTED]");
        assert_eq!(r.redacted_count, 1);

        let r = redact_otp("Your OTP is 8842");
        assert_eq!(r.text, "Your OTP is [OTP_REDACTED]");
        assert_eq!(r.redacted_count, 1);

        // English OTP mentioning "6-digit passcode" (without "entered") MUST be redacted rather than treated as lockscreen progress.
        let r = redact_otp("Your 6-digit passcode is 482910");
        assert_eq!(r.text, "Your 6-digit passcode is [OTP_REDACTED]");
        assert_eq!(r.redacted_count, 1);

        // Standalone Google code without extra English words still triggers via `G-123456`.
        let r = redact_otp("G-123456");
        assert_eq!(r.text, "[OTP_REDACTED]");
        assert_eq!(r.redacted_count, 1);
    }

    #[test]
    fn preserves_non_otp_numbers_prices_dates_pickups_orders_hotlines_and_lockscreen() {
        for safe in [
            "总价 ¥1299",
            "应付 $1299.00",
            "2026-12-29 14:30",
            "2026年12月29日",
            "取件码 8821",
            "订单号 202612290001",
            "客服热线 95588",
            "共6位数，已输入0位",
            "0 of 6 values entered",
            "6-digit passcode, 2 entered",
            "6-digit passcode, 2 of 6 values entered",
            "hotpot 123456",
            "footprint 654321",
            "型号 PG-123456",
            "编号 G-12345678",
            "普通单词 code: HELLOWORLD",
        ] {
            let r = redact_otp(safe);
            assert_eq!(r.text, safe, "must not falsely redact {safe:?}");
            assert_eq!(r.redacted_count, 0, "redacted_count must be 0 for {safe:?}");
        }
    }

    #[test]
    fn excludes_hotline_amount_date_and_distant_lines_inside_otp_message() {
        let msg =
            "【某银行】您的验证码是 739201，5分钟内有效，本次消费¥1299元，如有疑问请致电客服 95588，日期 2026-12-29";
        let r = redact_otp(msg);
        assert_eq!(
            r.text,
            "【某银行】您的验证码是 [OTP_REDACTED]，5分钟内有效，本次消费¥1299元，如有疑问请致电客服 95588，日期 2026-12-29"
        );
        assert_eq!(r.redacted_count, 1);

        // Multi-line message: unrelated number on a separate line is not falsely redacted.
        let multiline = "验证码：482910\n房间号 8842";
        let r = redact_otp(multiline);
        assert_eq!(r.text, "验证码：[OTP_REDACTED]\n房间号 8842");
        assert_eq!(r.redacted_count, 1);
    }

    #[test]
    fn contains_otp_context_matches_triggers_and_ignores_false_substrings() {
        assert!(contains_otp_context("您的验证码是 123456"));
        assert!(contains_otp_context("Your 2FA code"));
        assert!(contains_otp_context("G-123456"));
        assert!(!contains_otp_context("取件码 8821"));
        assert!(!contains_otp_context("hotpot menu 1234"));
        assert!(!contains_otp_context("共6位数，已输入0位"));
        assert!(!contains_otp_context("PG-123456"));
    }
}
