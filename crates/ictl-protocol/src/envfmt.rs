//! The `KEY=value` format of the settings files (`~/.config/iphone-control/env` and the instance registry's
//! `instances/<n>.env`), as systemd's `EnvironmentFile=`, a POSIX shell (`set -a; . file`) and this program all read
//! it. Shared by the CLI (which writes the settings file) and the daemon (which reads the registry).

/// The key a line assigns, if it is an assignment (`KEY=…`, `export KEY=…`)
pub fn line_key(l: &str) -> Option<&str> {
    let l = l.trim_start();
    let l = l.strip_prefix("export ").unwrap_or(l);
    let (k, _) = l.split_once('=')?;
    (!k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then_some(k)
}

/// Every assignment, in order
pub fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let k = line_key(l)?;
            let v = l.trim_start().strip_prefix("export ").unwrap_or(l.trim_start())[k.len() + 1..].trim();
            Some((k.to_owned(), unquote(v)))
        })
        .collect()
}

/// Each key once, with its last value (an empty last one too: it unsets the key, as in the shell)
pub fn last_values(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in pairs {
        out.retain(|(o, _)| *o != k);
        out.push((k, v));
    }
    out
}

fn unquote(v: &str) -> String {
    for q in ['\'', '"'] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return v[1..v.len() - 1].to_owned();
        }
    }
    v.to_owned()
}

/// Bare when that is safe for both the shell and systemd, single-quoted otherwise. `None`: a value with a single
/// quote, a backslash or a newline, which would mean different things to the two readers
pub fn quote(v: &str) -> Option<String> {
    if v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:@%+,=-".contains(&b)) {
        return Some(v.to_owned());
    }
    // a Windows path is full of backslashes, and neither a shell nor systemd reads the file there
    if v.contains(['\'', '\n', '\r']) || cfg!(unix) && v.contains('\\') {
        return None;
    }
    Some(format!("'{v}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_key_accepts_plain_and_export_and_rejects_comments_and_invalid_keys() {
        assert_eq!(line_key("FOO=bar"), Some("FOO"));
        assert_eq!(line_key("  \tFOO_1=bar"), Some("FOO_1"));
        assert_eq!(line_key("export BAR_2=baz"), Some("BAR_2"));
        assert_eq!(line_key("   export A=b=c"), Some("A"));
        assert_eq!(line_key("EMPTY="), Some("EMPTY"));

        for invalid in [
            "",
            "   ",
            "# FOO=bar",
            "  # export FOO=bar",
            "NO_EQUALS",
            "=value",
            "export =value",
            "export  TWO_SPACES=1",
            "export\tTAB=1",
            "FOO-BAR=1",
            "FOO.BAR=1",
            "FOO BAR=1",
            "键=值",
        ] {
            assert_eq!(line_key(invalid), None, "expected None for {invalid:?}");
        }
    }

    #[test]
    fn parse_preserves_order_trims_and_unquotes_matching_quotes_only() {
        let input = "\
# leading comment

FOO=bar
  export BAZ = ignored_because_space_in_key
  export BAZ=  hello world
SINGLE='kept  spaces'
DOUBLE=\"two words\"
EMPTY_SQ=''
EMPTY_DQ=\"\"
EMPTY_BARE=
EQ=a=b=c
MISMATCH_1='abc\"
MISMATCH_2=\"abc'
LONE_SQ='
LONE_DQ=\"
FOO=second
";
        assert_eq!(
            parse(input),
            vec![
                ("FOO".into(), "bar".into()),
                ("BAZ".into(), "hello world".into()),
                ("SINGLE".into(), "kept  spaces".into()),
                ("DOUBLE".into(), "two words".into()),
                ("EMPTY_SQ".into(), "".into()),
                ("EMPTY_DQ".into(), "".into()),
                ("EMPTY_BARE".into(), "".into()),
                ("EQ".into(), "a=b=c".into()),
                ("MISMATCH_1".into(), "'abc\"".into()),
                ("MISMATCH_2".into(), "\"abc'".into()),
                ("LONE_SQ".into(), "'".into()),
                ("LONE_DQ".into(), "\"".into()),
                ("FOO".into(), "second".into()),
            ]
        );
    }

    #[test]
    fn last_values_keeps_last_occurrence_including_empty_unset_and_moves_to_end() {
        assert_eq!(last_values(Vec::new()), Vec::new());

        let pairs = vec![
            ("A".into(), "1".into()),
            ("B".into(), "2".into()),
            ("C".into(), "3".into()),
            ("A".into(), "4".into()),
            ("B".into(), "".into()),
        ];
        assert_eq!(
            last_values(pairs),
            vec![("C".into(), "3".into()), ("A".into(), "4".into()), ("B".into(), "".into())]
        );
    }

    #[test]
    fn quote_distinguishes_bare_single_quoted_and_rejected_values_and_roundtrips_with_parse() {
        // Bare values: empty string and every allowed shell/systemd-safe ASCII punctuation character.
        for bare in ["", "abcXYZ09", "_./:@%+,=-", "https://example.com:8443/a_b-c,d=1+2%20"] {
            assert_eq!(quote(bare).as_deref(), Some(bare), "expected bare for {bare:?}");
            assert_eq!(parse(&format!("K={bare}\n")), vec![("K".into(), bare.into())]);
        }

        // Single-quoted values: spaces, shell metacharacters, double quotes, and non-ASCII UTF-8.
        for quoted in ["hello world", " padded ", "$HOME", "a#b", "a;b", "(x)", "\"dbl\"", "中文 路径"] {
            let encoded = quote(quoted).unwrap_or_else(|| panic!("expected Some for {quoted:?}"));
            assert_eq!(encoded, format!("'{quoted}'"), "expected single-quoted for {quoted:?}");
            assert_eq!(parse(&format!("K={encoded}\n")), vec![("K".into(), quoted.into())], "roundtrip for {quoted:?}");
        }

        // Rejected characters that systemd and POSIX sh parse differently.
        for rejected in ["it's", "line1\nline2", "line1\rline2", "'", "\n", "\r"] {
            assert_eq!(quote(rejected), None, "expected None for {rejected:?}");
        }
        for backslash in ["a\\b", "\\", r"C:\Users\a b\ctl.sock"] {
            if cfg!(windows) {
                let line = format!("K={}\n", quote(backslash).unwrap());
                assert_eq!(parse(&line), vec![("K".into(), backslash.into())], "roundtrip for {backslash:?}");
            } else {
                assert_eq!(quote(backslash), None, "expected None for {backslash:?}");
            }
        }
    }
}
