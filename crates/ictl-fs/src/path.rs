//! Cross-platform path normalization and comparison primitives.
//!
//! Used by Windows named-pipe hashing (`ictl_protocol::ipc::pipe_name`) and multi-instance managed path checks
//! (`ictl_protocol::instance`, CLI anchor verification) so paths that denote the same location agree even before the
//! leaf socket/directory has been created on disk:
//! - resolves the longest existing ancestor via `canonicalize` (expanding Windows 8.3 short paths such as `RUNNER~1`
//!   to their full long names and resolving symlinks/junctions);
//! - strips Windows `\\?\` verbatim prefixes (`\\?\UNC\server\share\...` -> `\\server\share\...`,
//!   `\\?\C:\...` -> `C:\...`) while leaving device namespace paths (`\\?\Volume{...}\`, `\\.\...`) untouched;
//! - re-appends remaining uncreated child segments with normalized separators and lexical `.`/`..` resolution;
//! - folds case on Windows when producing comparison keys.

use std::borrow::Cow;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Strips Windows `\\?\` verbatim prefixes (`\\?\UNC\server\share\...` -> `\\server\share\...`,
/// `\\?\C:\...` -> `C:\...`), leaving raw volume/device paths (`\\?\Volume{...}\`, `\\?\C:`, `\\.\...`) and
/// non-verbatim paths untouched.
pub fn strip_windows_verbatim(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    let bytes = rest.as_bytes();
    if bytes.len() >= 4 && bytes[..3].eq_ignore_ascii_case(b"UNC") && matches!(bytes[3], b'\\' | b'/') {
        return Cow::Owned(format!(r"\\{}", &rest[4..]));
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(path)
}

#[cfg(any(windows, test))]
enum WinPrefix<'a> {
    Drive(u8),
    Unc(&'a str, &'a str),
}

#[cfg(any(windows, test))]
impl WinPrefix<'_> {
    fn format_with(&self, segments: &[&str]) -> String {
        match *self {
            Self::Drive(drive) => {
                let d = drive as char;
                if segments.is_empty() { format!(r"{d}:\") } else { format!(r"{d}:\{}", segments.join(r"\")) }
            }
            Self::Unc(server, share) => {
                if segments.is_empty() {
                    format!(r"\\{server}\{share}")
                } else {
                    format!(r"\\{server}\{share}\{}", segments.join(r"\"))
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
fn trim_windows_trailing_sep(s: &str) -> Cow<'_, str> {
    if !s.contains('/') {
        let trimmed = s.trim_end_matches('\\');
        let bytes = trimmed.as_bytes();
        // Preserve the root backslash on a drive root (`C:\` rather than drive-relative `C:`).
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && s.len() >= 3 {
            return Cow::Borrowed(&s[..3]);
        }
        return if trimmed.is_empty() { Cow::Borrowed(s) } else { Cow::Borrowed(trimmed) };
    }
    let unified = s.replace('/', r"\");
    let trimmed = unified.trim_end_matches('\\');
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && unified.len() >= 3 {
        Cow::Owned(format!(r"{trimmed}\"))
    } else if trimmed.is_empty() {
        Cow::Owned(unified)
    } else {
        Cow::Owned(trimmed.to_owned())
    }
}

#[cfg(any(windows, test))]
fn parse_windows_absolute(s: &str) -> Option<(WinPrefix<'_>, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
        return Some((WinPrefix::Drive(bytes[0]), &s[3..]));
    }
    if (s.starts_with(r"\\") || s.starts_with("//")) && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\") {
        let rest = &s[2..];
        let mut parts = rest.split(['\\', '/']);
        let server = parts.next().filter(|p| !p.is_empty())?;
        let share = parts.next().filter(|p| !p.is_empty())?;
        let consumed = server.len() + 1 + share.len();
        let tail = if consumed < rest.len() { &rest[consumed + 1..] } else { "" };
        return Some((WinPrefix::Unc(server, share), tail));
    }
    None
}

/// Core Windows path normalization (compiled cross-platform so unit tests cover Windows 8.3 short paths, `\\?\`,
/// `\\?\UNC\`, forward slashes, `.`/`..`, and case folding on every OS).
#[cfg(any(windows, test))]
fn normalize_windows_str_with(raw: &str, canonicalize: impl Fn(&str) -> Option<String>) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let stripped = strip_windows_verbatim(raw);
    let Some((prefix, rest)) = parse_windows_absolute(&stripped) else {
        // Device namespace (`\\?\Volume{...}\`, `\\.\...`) or non-absolute fallback.
        if stripped.starts_with(r"\\?\") || stripped.starts_with(r"\\.\") {
            return stripped.into_owned();
        }
        return trim_windows_trailing_sep(&stripped).into_owned();
    };

    let mut segments: Vec<&str> = Vec::new();
    for seg in rest.split(['\\', '/']) {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            normal => segments.push(normal),
        }
    }

    for i in (0..=segments.len()).rev() {
        let candidate = prefix.format_with(&segments[..i]);
        if let Some(canon) = canonicalize(&candidate) {
            let unprefixed = strip_windows_verbatim(&canon);
            let base = trim_windows_trailing_sep(&unprefixed);
            let tail = &segments[i..];
            if tail.is_empty() {
                return base.into_owned();
            }
            return if base.ends_with('\\') {
                format!("{base}{}", tail.join(r"\"))
            } else {
                format!(r"{base}\{}", tail.join(r"\"))
            };
        }
    }

    prefix.format_with(&segments)
}

#[cfg(test)]
fn windows_path_key_with(raw: &str, canonicalize: impl Fn(&str) -> Option<String>) -> String {
    normalize_windows_str_with(raw, canonicalize).to_lowercase()
}

#[cfg(windows)]
fn to_verbatim_if_long(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    if path.as_os_str().encode_wide().count() < 248 {
        return None;
    }
    let s = path.to_str()?;
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        return None;
    }
    if let Some(unc) = s.strip_prefix(r"\\") {
        Some(PathBuf::from(format!(r"\\?\UNC\{unc}")))
    } else {
        Some(PathBuf::from(format!(r"\\?\{s}")))
    }
}

#[cfg(windows)]
fn canonicalize_os(path: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(p) => Ok(p),
        Err(e) => {
            if let Some(extended) = to_verbatim_if_long(path) {
                std::fs::canonicalize(extended).or(Err(e))
            } else {
                Err(e)
            }
        }
    }
}

#[cfg(windows)]
fn canonicalize_windows_str(candidate: &str) -> Option<String> {
    canonicalize_os(Path::new(candidate)).ok()?.into_os_string().into_string().ok()
}

#[derive(Debug)]
enum TailSeg {
    Normal(OsString),
    Parent,
}

fn normalize_unix_with(abs: &Path, canonicalize: impl Fn(&Path) -> io::Result<PathBuf>) -> PathBuf {
    if abs.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let mut tail: Vec<TailSeg> = Vec::new();
    let mut cur: &Path = abs;
    loop {
        if let Ok(mut out) = canonicalize(cur) {
            let mut pushed_normal = 0usize;
            for seg in tail.into_iter().rev() {
                match seg {
                    TailSeg::Normal(name) => {
                        out.push(name);
                        pushed_normal += 1;
                    }
                    TailSeg::Parent => {
                        if pushed_normal > 0 {
                            out.pop();
                            pushed_normal -= 1;
                        } else {
                            out.push("..");
                        }
                    }
                }
            }
            return out;
        }
        let Some(last) = cur.components().next_back() else {
            break;
        };
        let Some(parent) = cur.parent() else {
            break;
        };
        match last {
            Component::Normal(name) => tail.push(TailSeg::Normal(name.to_os_string())),
            Component::ParentDir => tail.push(TailSeg::Parent),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => break,
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }

    // No existing ancestor canonicalized: still strip trailing slashes / `.` cleanly via components.
    abs.components().collect()
}

/// Normalizes `path` by resolving its longest existing ancestor via `canonicalize` (expanding Windows 8.3 short paths
/// and symlinks/junctions), stripping Windows `\\?\` (and converting `\\?\UNC\` to `\\`), and re-appending remaining
/// uncreated child segments with unified separators.
pub fn normalize_path(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str() {
            let stripped = strip_windows_verbatim(raw);
            let abs =
                std::path::absolute(Path::new(stripped.as_ref())).unwrap_or_else(|_| PathBuf::from(stripped.as_ref()));
            if let Some(abs_str) = abs.to_str() {
                return PathBuf::from(normalize_windows_str_with(abs_str, canonicalize_windows_str));
            }
        }
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        normalize_unix_with(&abs, canonicalize_os)
    }
    #[cfg(not(windows))]
    {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        normalize_unix_with(&abs, |p| std::fs::canonicalize(p))
    }
}

/// Canonical string key for `path` (lowercased on Windows to unify drive, directory, and file casing, matching
/// Windows named-pipe hashing and case-insensitive path comparisons).
pub fn path_key(path: &Path) -> String {
    let norm = normalize_path(path);
    #[cfg(windows)]
    {
        norm.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm.to_string_lossy().into_owned()
    }
}

/// Whether `a` and `b` refer to the same filesystem path, even when the leaf entry has not been created yet (or on
/// Windows when one uses an 8.3 short path, `\\?\` verbatim prefix, forward slashes, or different casing).
pub fn same_path(a: &Path, b: &Path) -> bool {
    let a = normalize_path(a);
    let b = normalize_path(b);
    #[cfg(windows)]
    {
        match (a.to_str(), b.to_str()) {
            (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
            _ => a == b,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_path_normalization_resolves_short_ancestor_verbatim_unc_and_case() {
        let canon = |p: &str| -> Option<String> {
            let lower = p.to_lowercase();
            if lower == r"c:\users\runner~1\appdata\local\temp" || lower == r"c:\users\runneradmin\appdata\local\temp" {
                Some(r"\\?\C:\Users\runneradmin\AppData\Local\Temp".into())
            } else if lower == r"c:\users" {
                Some(r"\\?\C:\Users".into())
            } else if lower == r"c:\" {
                Some(r"\\?\C:\".into())
            } else if lower == r"\\server\share\dir" {
                Some(r"\\?\UNC\SERVER\Share\dir".into())
            } else {
                None
            }
        };

        // 8.3 short path vs long path vs `\\?\` verbatim vs forward slashes + `.`/`..` + uppercase tail
        let expected_norm = r"C:\Users\runneradmin\AppData\Local\Temp\uncreated\ctl.sock";
        assert_eq!(
            normalize_windows_str_with(r"C:\Users\RUNNER~1\AppData\Local\Temp\uncreated\ctl.sock", canon),
            expected_norm
        );
        assert_eq!(
            normalize_windows_str_with(r"\\?\C:\Users\RUNNER~1\AppData\Local\Temp\uncreated\ctl.sock", canon),
            expected_norm
        );
        assert_eq!(
            normalize_windows_str_with(r"\\?\C:\Users\runneradmin\AppData\Local\Temp\uncreated\ctl.sock", canon),
            expected_norm
        );
        assert_eq!(
            normalize_windows_str_with(r"c:/users/runneradmin/appdata/local/temp/uncreated/sub/.././ctl.sock", canon),
            expected_norm
        );

        let expected_key = r"c:\users\runneradmin\appdata\local\temp\uncreated\ctl.sock";
        for variant in [
            r"C:\Users\RUNNER~1\AppData\Local\Temp\uncreated\ctl.sock",
            r"\\?\C:\Users\RUNNER~1\AppData\Local\Temp\UNCREATED\CTL.SOCK",
            r"c:/users/runneradmin/AppData/Local/Temp/uncreated/ctl.sock",
            r"\\?\c:\Users\runneradmin\AppData\Local\Temp\uncreated\a\..\ctl.sock",
        ] {
            assert_eq!(windows_path_key_with(variant, canon), expected_key, "{variant}");
        }

        // Trailing separator on both existing and uncreated directories is stripped while drive root keeps `\`.
        assert_eq!(
            normalize_windows_str_with(r"C:\Users\RUNNER~1\AppData\Local\Temp\", canon),
            r"C:\Users\runneradmin\AppData\Local\Temp"
        );
        assert_eq!(
            normalize_windows_str_with(r"C:\Users\RUNNER~1\AppData\Local\Temp\uncreated\", canon),
            r"C:\Users\runneradmin\AppData\Local\Temp\uncreated"
        );
        assert_eq!(normalize_windows_str_with(r"\\?\C:\", canon), r"C:\");
        assert_eq!(windows_path_key_with(r"c:/", canon), r"c:\");
        assert_eq!(windows_path_key_with(r"\\?\C:\", canon), r"c:\");

        // UNC verbatim (`\\?\UNC\`) vs standard `\\` vs forward-slash `//` (both existing ancestor and offline).
        let unc_key = r"\\server\share\dir\ctl.sock";
        for variant in [
            r"\\?\UNC\Server\Share\dir\ctl.sock",
            r"\\?\unc\server\share\dir\CTL.SOCK",
            r"\\server\share\dir\sub\..\ctl.sock",
            r"//SERVER/Share/dir/./ctl.sock",
        ] {
            assert_eq!(windows_path_key_with(variant, canon), unc_key, "{variant}");
            assert_eq!(windows_path_key_with(variant, |_| None), unc_key, "offline {variant}");
        }
        assert_eq!(
            normalize_windows_str_with(r"\\?\UNC\server\share\dir\ctl.sock", canon),
            r"\\SERVER\Share\dir\ctl.sock"
        );

        // Unicode case folding on non-existent child segments (matches `ipc::pipe_name`).
        assert_eq!(
            windows_path_key_with(r"C:\Users\Ánh\ctl.sock", canon),
            windows_path_key_with(r"c:/users/ánh/CTL.sock", canon)
        );
        assert_ne!(
            windows_path_key_with(r"C:\Users\张三\ctl.sock", canon),
            windows_path_key_with(r"C:\Users\李四\ctl.sock", canon)
        );

        // `..` never escapes drive root or UNC share root.
        assert_eq!(normalize_windows_str_with(r"C:\..\..\foo", canon), r"C:\foo");
        assert_eq!(normalize_windows_str_with(r"\\server\share\..\..\foo", |_| None), r"\\server\share\foo");

        // Raw volume / device / non-ASCII verbatim prefixes never panic and stay untouched.
        assert_eq!(strip_windows_verbatim(r"\\?\Volume{1234}\foo"), r"\\?\Volume{1234}\foo");
        assert_eq!(strip_windows_verbatim(r"\\?\C:"), r"\\?\C:");
        assert_eq!(strip_windows_verbatim(r"\\.\pipe\ictl-123"), r"\\.\pipe\ictl-123");
        assert_eq!(strip_windows_verbatim(r"\\?\UNCLES\share"), r"\\?\UNCLES\share");
        assert_eq!(strip_windows_verbatim(r"\\?\你好"), r"\\?\你好");
        assert_eq!(normalize_windows_str_with(r"\\?\Volume{1234}\foo", |_| None), r"\\?\Volume{1234}\foo");
        assert_eq!(normalize_windows_str_with("", |_| None), "");
    }

    #[cfg(unix)]
    #[test]
    fn unix_path_normalization_resolves_symlinked_ancestor_before_file_exists() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real_root = std::fs::canonicalize(tmp.path()).unwrap();
        let real_dir = real_root.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = real_root.join("alias");
        symlink(&real_dir, &link_dir).unwrap();

        let via_real = real_dir.join("uncreated/ctl.sock");
        let via_link = link_dir.join("uncreated/ctl.sock");
        let via_dotdot = link_dir.join("uncreated/tmp/.././ctl.sock");
        assert_eq!(normalize_path(&via_link), via_real);
        assert_eq!(normalize_path(&via_dotdot), via_real);
        assert!(same_path(&via_real, &via_link));
        assert!(same_path(&via_real, &via_dotdot));
        assert!(same_path(&real_dir.join("uncreated/"), &link_dir.join("uncreated")));
        assert!(!same_path(&via_real, &real_dir.join("uncreated/other.sock")));
        assert_eq!(normalize_path(Path::new("")), PathBuf::new());
    }

    #[cfg(windows)]
    #[test]
    fn windows_real_path_normalization_matches_short_long_verbatim_and_case_before_creation() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let short_of = |p: &Path| -> PathBuf {
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: `wide` is NUL-terminated; null/0 queries required UTF-16 length including NUL.
            let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
            assert!(needed > 0, "GetShortPathNameW size query failed: {}", io::Error::last_os_error());
            let mut buf = vec![0u16; needed as usize];
            // SAFETY: `buf` holds `needed` UTF-16 code units as queried above.
            let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
            assert!(written > 0 && written < needed, "GetShortPathNameW failed: {}", io::Error::last_os_error());
            OsString::from_wide(&buf[..written as usize]).into()
        };

        let tmp = tempfile::tempdir().unwrap();
        let long_dir = tmp.path().join("long directory name for normalization");
        std::fs::create_dir(&long_dir).unwrap();

        let canon_dir = std::fs::canonicalize(&long_dir).unwrap();
        let plain_dir = PathBuf::from(strip_windows_verbatim(canon_dir.to_str().unwrap()).into_owned());
        let short_dir = short_of(&plain_dir);

        let long_sock = plain_dir.join("uncreated").join("ctl.sock");
        let short_sock = short_dir.join("uncreated").join("ctl.sock");
        let verbatim_sock = canon_dir.join("uncreated").join("ctl.sock");
        let forward_lower = PathBuf::from(long_sock.to_string_lossy().replace('\\', "/").to_lowercase());
        let upper_sock = PathBuf::from(long_sock.to_string_lossy().to_uppercase());

        // Before `uncreated\ctl.sock` exists on disk, every spelling must produce the exact same key and compare equal.
        let expected_key = path_key(&long_sock);
        assert!(!expected_key.starts_with(r"\\?\"), "verbatim prefix must be stripped: {expected_key}");
        for variant in [&short_sock, &verbatim_sock, &forward_lower, &upper_sock] {
            assert_eq!(path_key(variant), expected_key, "before create: {}", variant.display());
            assert!(same_path(&long_sock, variant), "before create: {}", variant.display());
        }
        assert!(!same_path(&long_sock, &plain_dir.join("uncreated").join("other.sock")));

        // After creating `uncreated\ctl.sock`, the key stays identical to the pre-creation key.
        std::fs::create_dir_all(long_sock.parent().unwrap()).unwrap();
        std::fs::write(&long_sock, b"").unwrap();
        for variant in [&long_sock, &short_sock, &verbatim_sock, &forward_lower, &upper_sock] {
            assert_eq!(path_key(variant), expected_key, "after create: {}", variant.display());
            assert!(same_path(&long_sock, variant), "after create: {}", variant.display());
        }
    }
}
