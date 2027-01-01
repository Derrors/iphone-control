//! Shared constants and pure path rules for controlled AFC file transfers (`2D-3`).

/// Hard cap on any single AFC pull or push transfer (256 MiB).
pub const MAX_AFC_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Name prefix of the temporary file the daemon writes a pull to, next to its destination on the host.
pub const AFC_PULL_TEMP_PREFIX: &str = ".tmp-afc-";

/// Allowlisted top-level device Media directories that `AfcPush` may write into.
pub const AFC_PUSH_ALLOWED_DIRS: [&str; 6] =
    ["/Downloads", "/PublicStaging", "/DCIM", "/Books", "/Documents", "/Recordings"];

/// Returns `true` when `remote_path` targets personal Photos / Camera Roll / PhotoData directories
/// (`/DCIM` or `/PhotoData`, case-insensitive) or contains `.` / `..` segments that cannot be proven outside them.
pub fn is_sensitive_afc_pull_path(raw: &str) -> bool {
    let normalized = raw.trim().replace('\\', "/");
    let mut segs = normalized.split('/').filter(|s| !s.is_empty());
    let Some(first) = segs.next() else {
        return false;
    };
    if first == "." || first == ".." || segs.any(|s| s == "." || s == "..") {
        return true;
    }
    first.eq_ignore_ascii_case("dcim") || first.eq_ignore_ascii_case("photodata")
}
