//! Redacts sensitive device identifiers, network addresses, URL credentials/queries, email addresses, and host home
//! usernames from `doctor` reports.

/// Redacts sensitive device identifiers, network addresses, email addresses, and host home usernames from a
/// `doctor` report while keeping loopback addresses (`127.0.0.1`, `::1`), iOS versions, and port numbers intact.
/// Returns `(redacted_text, changed)` where `changed` is `true` iff at least one value was redacted.
pub fn redact_report(report: &str) -> (String, bool) {
    let (out, count) = redact_report_counted(report);
    (out, count > 0)
}

pub(crate) fn redact_report_counted(report: &str) -> (String, usize) {
    let mut count = 0usize;
    let mut out = String::with_capacity(report.len());
    for (idx, line) in report.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let (r, c) = redact_line(line);
        count += c;
        out.push_str(&r);
    }
    (out, count)
}

fn is_token_boundary(ch: Option<char>) -> bool {
    !ch.is_some_and(|c| c.is_ascii_alphanumeric())
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn mask_udid(s: &str) -> String {
    format!("{}…{}", &s[..4], &s[s.len() - 4..])
}

fn match_modern_udid(bytes: &[u8], i: usize) -> Option<usize> {
    // 8 hex + '-' + 16 hex = 25 bytes
    if i + 25 > bytes.len() || bytes[i + 8] != b'-' {
        return None;
    }
    if !bytes[i..i + 8].iter().all(|&b| is_hex(b)) || !bytes[i + 9..i + 25].iter().all(|&b| is_hex(b)) {
        return None;
    }
    Some(25)
}

fn match_legacy_udid(bytes: &[u8], i: usize) -> Option<usize> {
    // 40 contiguous hex bytes
    if i + 40 > bytes.len() || !bytes[i..i + 40].iter().all(|&b| is_hex(b)) {
        return None;
    }
    Some(40)
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn match_email(bytes: &[u8], i: usize) -> Option<usize> {
    let mut j = i;
    while j < bytes.len() && is_email_local(bytes[j]) {
        j += 1;
    }
    if j == i || j >= bytes.len() || bytes[j] != b'@' {
        return None;
    }
    let domain_start = j + 1;
    let mut k = domain_start;
    while k < bytes.len() && is_email_domain(bytes[k]) {
        k += 1;
    }
    // Trim trailing dots/hyphens so sentence punctuation (`foo@bar.com.`) is kept.
    while k > domain_start && matches!(bytes[k - 1], b'.' | b'-') {
        k -= 1;
    }
    let domain = &bytes[domain_start..k];
    if domain.is_empty()
        || !domain.contains(&b'.')
        || domain.starts_with(b".")
        || domain.starts_with(b"-")
        || domain.windows(2).any(|w| w == b"..")
    {
        return None;
    }
    let tld_len = domain.rsplit(|&b| b == b'.').next().map_or(0, <[u8]>::len);
    if tld_len < 2 {
        return None;
    }
    Some(k - i)
}

fn match_ipv4(bytes: &[u8], i: usize) -> Option<(usize, bool)> {
    // Must not be preceded by digit or dot.
    if i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.') {
        return None;
    }
    let mut j = i;
    let mut octets = [0u8; 4];
    for (idx, oct) in octets.iter_mut().enumerate() {
        let start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let len = j - start;
        if len == 0 || len > 3 {
            return None;
        }
        let val: u16 = std::str::from_utf8(&bytes[start..j]).ok()?.parse().ok()?;
        if val > 255 {
            return None;
        }
        *oct = val as u8;
        if idx < 3 {
            if j >= bytes.len() || bytes[j] != b'.' {
                return None;
            }
            j += 1;
        }
    }
    // Must not be followed by a digit, or by `.` + digit (avoids prefixes of 5-part strings while allowing sentence
    // periods like `IP 192.168.2.10.`).
    if j < bytes.len()
        && (bytes[j].is_ascii_digit() || (bytes[j] == b'.' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit()))
    {
        return None;
    }
    let is_loopback = octets == [127, 0, 0, 1];
    Some((j - i, is_loopback))
}

fn is_ipv6_char(b: u8) -> bool {
    b.is_ascii_hexdigit() || b == b':' || b == b'.'
}

fn is_home_user_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn match_home_dir(bytes: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'/' | b'\\' | b'_' | b'-')) {
        return None;
    }
    let rest = &bytes[i..];
    let prefix_len = if rest.starts_with(b"/Users/") {
        7
    } else if rest.starts_with(b"/home/") {
        6
    } else if rest.len() > 9
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && matches!(rest[2], b'\\' | b'/')
        && rest[3..8].eq_ignore_ascii_case(b"users")
        && rest[8] == rest[2]
    {
        9
    } else {
        return None;
    };
    let mut j = i + prefix_len;
    while j < bytes.len() && is_home_user_char(bytes[j]) {
        j += 1;
    }
    if j == i + prefix_len {
        return None;
    }
    Some(j - i)
}

fn match_ipv6(bytes: &[u8], i: usize) -> Option<(usize, bool, bool)> {
    let bracketed = bytes[i] == b'[';
    let start = if bracketed { i + 1 } else { i };
    if start >= bytes.len() || !is_ipv6_char(bytes[start]) {
        return None;
    }
    // Must not start inside another hex/alphanumeric token. Allow a preceding `:` only when it terminates a
    // non-hex label word (e.g. `IPv6:fe80::abcd`, `addr:fd00::1`).
    if !bracketed && i > 0 {
        if bytes[i - 1].is_ascii_alphanumeric() {
            return None;
        }
        if bytes[i - 1] == b':' {
            let mut k = i - 1;
            while k > 0 && bytes[k - 1].is_ascii_alphanumeric() {
                k -= 1;
            }
            let label = &bytes[k..i - 1];
            let is_label_delim = !label.is_empty() && label.iter().any(|b| !b.is_ascii_hexdigit());
            if !is_label_delim {
                return None;
            }
        }
    }
    let mut j = start;
    while j < bytes.len() && is_ipv6_char(bytes[j]) {
        j += 1;
    }
    let addr_end = j;
    let addr_str = std::str::from_utf8(&bytes[start..addr_end]).ok()?;
    // Trim trailing dot/colon if unbracketed prose punctuation (`fe80::1:`).
    let trimmed = if bracketed { addr_str } else { addr_str.trim_end_matches('.') };
    let mut core = trimmed;
    let mut consumed_addr = trimmed.len();
    if !bracketed && core.ends_with(':') && !core.ends_with("::") {
        core = &core[..core.len() - 1];
        consumed_addr -= 1;
    }
    if core.matches(':').count() < 2 {
        return None;
    }
    let parsed: std::net::Ipv6Addr = core.parse().ok()?;
    let mut end = start + consumed_addr;
    // Optional `%zone` scope identifier (e.g. `fe80::1%en0`).
    if end < bytes.len() && bytes[end] == b'%' {
        let z_start = end + 1;
        let mut z = z_start;
        while z < bytes.len() && (bytes[z].is_ascii_alphanumeric() || matches!(bytes[z], b'_' | b'-' | b'.')) {
            z += 1;
        }
        if z > z_start {
            end = z;
        }
    }
    if bracketed {
        if end >= bytes.len() || bytes[end] != b']' {
            return None;
        }
        end += 1;
    } else if end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        return None;
    }
    Some((end - i, parsed.is_loopback(), bracketed))
}

fn is_url_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'`')
}

fn match_and_redact_url(line: &str, i: usize) -> Option<(usize, String, bool)> {
    let rest = &line[i..];
    let scheme_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else {
        return None;
    };
    if i > 0 && line.as_bytes()[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    // Scan until ASCII whitespace, quotes, angle brackets, or non-ASCII punctuation/whitespace.
    // Allow our own already-redacted `<redacted>` / `<ip>` placeholders inside URLs so a second pass is strictly
    // idempotent (e.g. `https://<redacted>@host/api?<redacted>`).
    let mut end = scheme_len;
    while end < rest.len() {
        if rest[end..].starts_with("<redacted>") {
            end += "<redacted>".len();
            continue;
        }
        if rest[end..].starts_with("<ip>") {
            end += "<ip>".len();
            continue;
        }
        let ch = rest[end..].chars().next().expect("end < rest.len()");
        if ch.is_ascii() {
            if is_url_stop(ch as u8) {
                break;
            }
        } else if ch.is_whitespace()
            || matches!(
                ch,
                '，' | '。'
                    | '；'
                    | '：'
                    | '（'
                    | '）'
                    | '、'
                    | '！'
                    | '？'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '【'
                    | '】'
            )
        {
            break;
        }
        end += ch.len_utf8();
    }
    // Trim trailing sentence punctuation.
    while end > scheme_len {
        let last = rest.as_bytes()[end - 1];
        if matches!(last, b'.' | b',' | b';' | b')' | b']') {
            end -= 1;
        } else {
            break;
        }
    }
    if end <= scheme_len {
        return None;
    }
    let url = &rest[..end];
    let scheme = &url[..scheme_len];
    let after_scheme = &url[scheme_len..];

    let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let tail = &after_scheme[auth_end..];

    let mut changed = false;
    let mut out = String::with_capacity(url.len());
    out.push_str(scheme);

    let host_port = if let Some((userinfo, hp)) = authority.rsplit_once('@') {
        out.push_str("<redacted>@");
        if userinfo != "<redacted>" {
            changed = true;
        }
        hp
    } else {
        authority
    };

    if host_port.starts_with('[') {
        if let Some(close) = host_port.find(']') {
            let inside = &host_port[1..close];
            let port = &host_port[close + 1..];
            let is_loopback = inside.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback());
            if !is_loopback && inside.parse::<std::net::Ipv6Addr>().is_ok() {
                out.push_str("[<ip>]");
                changed = true;
            } else {
                out.push_str(&host_port[..=close]);
            }
            out.push_str(port);
        } else {
            out.push_str(host_port);
        }
    } else {
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
            _ => (host_port, None),
        };
        if let Some((len, is_loopback)) = match_ipv4(host.as_bytes(), 0)
            && len == host.len()
            && !is_loopback
        {
            out.push_str("<ip>");
            changed = true;
        } else {
            out.push_str(host);
        }
        if let Some(p) = port {
            out.push(':');
            out.push_str(p);
        }
    }

    // Separate path, query, and fragment: scrub sensitive tokens inside the path without recursing into URL matching,
    // replace query with `?<redacted>`, and drop `#fragment`.
    let (path_and_query, has_frag) = match tail.split_once('#') {
        Some((pq, _)) => (pq, true),
        None => (tail, false),
    };
    if has_frag {
        changed = true;
    }
    match path_and_query.split_once('?') {
        Some((path, query)) => {
            let (clean_path, path_changed) = redact_url_path(path);
            out.push_str(&clean_path);
            out.push_str("?<redacted>");
            if query != "<redacted>" {
                changed = true;
            }
            changed |= path_changed;
        }
        None => {
            let (clean_path, path_changed) = redact_url_path(path_and_query);
            out.push_str(&clean_path);
            changed |= path_changed;
        }
    }

    Some((end, out, changed))
}

fn redact_url_path(path: &str) -> (String, bool) {
    let (clean, count) = redact_line_inner(path, false);
    if let Some(rest) = clean.strip_prefix('~') { (format!("/~{rest}"), count > 0) } else { (clean, count > 0) }
}

fn redact_line(line: &str) -> (String, usize) {
    redact_line_inner(line, true)
}

fn redact_line_inner(line: &str, scan_urls: bool) -> (String, usize) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut count = 0usize;

    while i < bytes.len() {
        let prev_char = line[..i].chars().next_back();
        if scan_urls && let Some((len, url_out, url_changed)) = match_and_redact_url(line, i) {
            out.push_str(&url_out);
            i += len;
            if url_changed {
                count += 1;
            }
            continue;
        }
        if let Some(len) = match_home_dir(bytes, i) {
            out.push('~');
            i += len;
            count += 1;
            continue;
        }
        if is_token_boundary(prev_char)
            && let Some(len) = match_modern_udid(bytes, i)
        {
            let next_char = line[i + len..].chars().next();
            if is_token_boundary(next_char) {
                out.push_str(&mask_udid(&line[i..i + len]));
                i += len;
                count += 1;
                continue;
            }
        }
        if is_token_boundary(prev_char)
            && let Some(len) = match_legacy_udid(bytes, i)
        {
            let next_char = line[i + len..].chars().next();
            if is_token_boundary(next_char) {
                out.push_str(&mask_udid(&line[i..i + len]));
                i += len;
                count += 1;
                continue;
            }
        }
        if (i == 0 || !is_email_local(bytes[i - 1]))
            && let Some(len) = match_email(bytes, i)
        {
            out.push_str("<email>");
            i += len;
            count += 1;
            continue;
        }
        if let Some((len, is_loopback)) = match_ipv4(bytes, i) {
            if is_loopback {
                out.push_str(&line[i..i + len]);
            } else {
                out.push_str("<ip>");
                count += 1;
            }
            i += len;
            continue;
        }
        if let Some((len, is_loopback, bracketed)) = match_ipv6(bytes, i) {
            if is_loopback {
                out.push_str(&line[i..i + len]);
            } else if bracketed {
                out.push_str("[<ip>]");
                count += 1;
            } else {
                out.push_str("<ip>");
                count += 1;
            }
            i += len;
            continue;
        }
        let ch = line[i..].chars().next().expect("i < bytes.len()");
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_report_masks_sensitive_values_and_preserves_diagnostics() {
        let sample = "\
== Device connection
✅ Connected 00008130-001A2B3C4D5E6F78 iPhone16,2 iOS 27.2.1
Legacy 0123456789abcdef0123456789abcdef01234567
⚠️ seen on the network (192.168.1.42) and 10.0.0.5 and 172.16.0.1 and 203.0.113.7
IPv6 fe80::1a2b:3c4d:5e6f:7890%en0 and fd00::1 and [2001:db8::1]:62078
Loopback 127.0.0.1:8200 and [::1]:62078 stay visible
Account user.name+tag@example.com
Path /Users/alice/work and /home/bob/.config/iphone-control/env
Keep iOS 18.7.12, ffmpeg 8.0, com.example.wda";
        let (out, changed) = redact_report(sample);
        assert!(changed);
        assert!(out.contains("0000…6F78"), "{out}");
        assert!(!out.contains("00008130-001A2B3C4D5E6F78"), "{out}");
        assert!(out.contains("0123…4567"), "{out}");
        assert!(!out.contains("0123456789abcdef0123456789abcdef01234567"), "{out}");
        assert!(!out.contains("192.168.1.42") && !out.contains("10.0.0.5") && !out.contains("203.0.113.7"), "{out}");
        assert!(out.contains("(<ip>)"), "{out}");
        assert!(!out.contains("fe80::1a2b") && !out.contains("fd00::1") && !out.contains("2001:db8::1"), "{out}");
        assert!(out.contains("[<ip>]:62078"), "{out}");
        assert!(out.contains("127.0.0.1:8200") && out.contains("[::1]:62078"), "{out}");
        assert!(out.contains("Account <email>") && !out.contains("user.name+tag@example.com"), "{out}");
        assert!(out.contains("Path ~/work and ~/.config/iphone-control/env"), "{out}");
        assert!(!out.contains("/Users/alice") && !out.contains("/home/bob"), "{out}");
        assert!(out.contains("iOS 27.2.1") && out.contains("iOS 18.7.12"), "{out}");
        assert!(out.contains("ffmpeg 8.0") && out.contains("com.example.wda"), "{out}");

        let clean = "✅ All good\nLoopback 127.0.0.1 and ::1\niOS 27.2.1";
        let (same, changed_clean) = redact_report(clean);
        assert!(!changed_clean);
        assert_eq!(same, clean);
    }

    #[test]
    fn redact_report_handles_punctuation_labels_and_urls() {
        let sample = "\
IP 192.168.2.10.
IPv6:fe80::abcd
Last:192.168.2.12,
URL1 https://alice:abc123@host.example.com/api?token=sample#frag
URL2 http://192.168.1.5:6969/v1?k=v
ERR Can't reach 00008130-001A2B3C4D5E6F78 at 10.20.30.40 via /Users/alice/ctl.sock";
        let (out, changed) = redact_report(sample);
        assert!(changed);
        assert!(out.contains("IP <ip>."), "{out}");
        assert!(out.contains("IPv6:<ip>"), "{out}");
        assert!(out.contains("Last:<ip>,"), "{out}");
        assert!(out.contains("URL1 https://<redacted>@host.example.com/api?<redacted>"), "{out}");
        assert!(!out.contains("alice") && !out.contains("abc123") && !out.contains("sample") && !out.contains("#frag"));
        assert!(out.contains("URL2 http://<ip>:6969/v1?<redacted>"), "{out}");
        assert!(out.contains("0000…6F78") && out.contains("<ip>") && out.contains("~/ctl.sock"), "{out}");

        let path_url = "https://host.example.com/Users/alice/devices/00008130-001A2B3C4D5E6F78/log";
        let (path_out, path_changed) = redact_report(path_url);
        assert!(path_changed, "{path_out}");
        assert_eq!(path_out, "https://host.example.com/~/devices/0000…6F78/log");
        assert!(!path_out.contains("alice") && !path_out.contains("00008130-001A2B3C4D5E6F78"));

        let win = r"Config C:\Users\alice\.config\iphone-control\env and D:/Users/bob/data";
        let (win_out, win_changed) = redact_report(win);
        assert!(win_changed);
        assert!(win_out.contains(r"~\.config\iphone-control\env"), "{win_out}");
        assert!(win_out.contains("~/data"), "{win_out}");
        assert!(!win_out.contains("alice") && !win_out.contains("bob"), "{win_out}");

        let safe_url = "http://127.0.0.1:8200/health and https://api.day.app";
        let (same, changed_safe) = redact_report(safe_url);
        assert!(!changed_safe, "{same}");
        assert_eq!(same, safe_url);
    }

    #[test]
    fn redact_report_is_strictly_idempotent_on_urls_and_reports() {
        for raw in [
            "https://alice:abc123@host.example.com/api?token=sample#frag",
            "https://host.example.com/api?k=v",
            "http://192.168.1.5:6969/v1?k=v",
            "https://[2001:db8::1]:8443/v1?x=1",
            "https://host.example.com/Users/alice/devices/00008130-001A2B3C4D5E6F78/log?a=b",
            "Account user@example.com on 00008130-001A2B3C4D5E6F78 at 10.0.0.5 (/home/bob/x)",
        ] {
            let (once, changed1) = redact_report(raw);
            assert!(changed1, "expected redaction for {raw}");
            let (twice, changed2) = redact_report(&once);
            assert!(!changed2, "second pass must not report changes: once={once:?}, twice={twice:?}");
            assert_eq!(twice, once, "second pass must preserve output verbatim");
        }
    }
}
