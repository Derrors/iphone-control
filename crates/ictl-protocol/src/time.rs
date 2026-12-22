//! Pure timestamp formatting helpers (UTC and local time with UTC offset), using only `libc::localtime_r` (`localtime_s` on Windows).

/// 给人看的时间：本地时间加时区偏移，`2026-11-24 16:08:52 +08:00`。以前只写 UTC 又不标明，东八区的用户看到的
/// 日志时间差 8 小时。偏移按那一刻算（夏令时前后不同）；取不到本地时区时就是 UTC（`+00:00`）
pub fn format_local(secs: u64) -> String {
    format_at(secs, local_offset(secs))
}

/// `secs` 那一刻本地时间比 UTC 快多少秒（东边为正）
#[cfg(windows)]
fn local_offset(secs: u64) -> i64 {
    let Ok(t) = libc::time_t::try_from(secs) else { return 0 };
    // SAFETY: localtime_s only writes the tm it is given; a zeroed tm is a valid value to start from
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_s(&mut tm, &t) } != 0 {
        return 0;
    }
    // Windows' tm has no tm_gmtoff: the local time read as UTC is that far ahead
    let local = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    parse_utc(&local).map_or(0, |l| l as i64 - t)
}

#[cfg(unix)]
fn local_offset(secs: u64) -> i64 {
    let Ok(t) = libc::time_t::try_from(secs) else { return 0 };
    // SAFETY: localtime_r only writes the tm it is given; a zeroed tm is a valid value to start from
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    // c_long: i64 on the 64-bit hosts we ship for, narrower elsewhere
    #[allow(clippy::unnecessary_cast)]
    let offset = tm.tm_gmtoff as i64;
    offset
}

/// `secs`（UTC）按偏移 `offset` 秒写成本地时间并标出偏移
fn format_at(secs: u64, offset: i64) -> String {
    let local = u64::try_from(i64::try_from(secs).unwrap_or(i64::MAX).saturating_add(offset)).unwrap_or(0);
    let (sign, abs) = if offset < 0 { ('-', -offset) } else { ('+', offset) };
    format!("{} {sign}{:02}:{:02}", format_utc(local), abs / 3600, abs % 3600 / 60)
}

pub fn format_utc(secs: u64) -> String {
    let (days, rem) = (secs / 86400, secs % 86400);
    // civil_from_days（Howard Hinnant）
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Parses a UTC timestamp formatted by [`format_utc`] (`YYYY-MM-DD HH:MM:SS`) back into Unix seconds.
///
/// Validates calendar bounds (including leap years) and rejects dates before 1970-01-01 or malformed strings.
pub fn parse_utc(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b' ' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let digit = |i: usize| -> Option<u32> { b[i].is_ascii_digit().then(|| u32::from(b[i] - b'0')) };
    let num2 = |i: usize| -> Option<u32> { Some(digit(i)? * 10 + digit(i + 1)?) };
    let year = i64::from(num2(0)? * 100 + num2(2)?);
    let month = num2(5)?;
    let day = num2(8)?;
    let hour = num2(11)?;
    let min = num2(14)?;
    let sec = num2(17)?;
    if year < 1970 || !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    // days_from_civil (Howard Hinnant), exact inverse of `format_utc`.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let mp = u64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * mp + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    let days = u64::try_from(days).ok()?;
    Some(days * 86400 + u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_carries_its_offset() {
        assert_eq!(format_at(1_793_448_000, 8 * 3600), "2026-10-31 20:00:00 +08:00");
        assert_eq!(format_at(1_793_448_000, 0), "2026-10-31 12:00:00 +00:00");
        assert_eq!(format_at(1_793_448_000, -(5 * 3600 + 1800)), "2026-10-31 06:30:00 -05:30");
        // just after midnight UTC, west of Greenwich: the day before
        assert_eq!(format_at(1_793_404_860, -7 * 3600), "2026-10-30 17:01:00 -07:00");
        // whatever this machine's zone is, the shape is the same
        assert!(regex_like(&format_local(1_793_448_000)), "{}", format_local(1_793_448_000));
    }

    /// `YYYY-MM-DD HH:MM:SS ±HH:MM`
    fn regex_like(s: &str) -> bool {
        let b = s.as_bytes();
        b.len() == 26
            && [4, 7].iter().all(|&i| b[i] == b'-')
            && b[10] == b' '
            && [13, 16, 23].iter().all(|&i| b[i] == b':')
            && b[19] == b' '
            && matches!(b[20], b'+' | b'-')
            && s.chars().filter(char::is_ascii_digit).count() == 18
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_793_448_000), "2026-10-31 12:00:00");
        assert_eq!(format_utc(951_782_400), "2000-02-29 00:00:00");
    }

    #[test]
    fn utc_parsing_round_trips_and_rejects_invalid_dates() {
        for ts in [0u64, 86_399, 951_782_400, 1_793_448_000, 1_796_551_200, 1_800_000_000, 4_102_444_800] {
            let formatted = format_utc(ts);
            assert_eq!(parse_utc(&formatted), Some(ts), "round-trip failed for {ts} ({formatted})");
        }
        for bad in [
            "",
            "2026-12-06",
            "2026-12-06T10:00:00",
            "1969-12-31 23:59:59",
            "2026-00-01 00:00:00",
            "2026-13-01 00:00:00",
            "2026-02-29 00:00:00",
            "2100-02-29 00:00:00",
            "2026-04-31 00:00:00",
            "2026-12-06 24:00:00",
            "2026-12-06 10:60:00",
            "2026-12-06 10:00:60",
            "2026-12-06 10:00:00 extra",
        ] {
            assert_eq!(parse_utc(bad), None, "should reject {bad:?}");
        }
    }
}
