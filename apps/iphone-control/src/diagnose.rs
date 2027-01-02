//! One-command redacted diagnostic archive collector (`iphone-control diagnose`, `2B-2`).
//!
//! Strict whitelist only (never walks `data_dir`): every entry is written under `diagnose/` inside a `.tar.gz`
//! created atomically with `0o600` permissions on Unix via [`ictl_fs::write_atomic_with`]. Always redacted (no
//! `--raw` flag) and degrades cleanly offline when the daemon is unreachable or unresponsive.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use ictl_protocol::{
    self as protocol, Data, DoctorCheck, DoctorReport, DoctorSection, DoctorSeverity, Request, Response, TaskInfo, env,
};
use ictl_ui::redact::{redact_diagnostics, redact_report};
use serde::Serialize;
use serde_json::{Map, Value};

const DOCTOR_TIMEOUT: Duration = Duration::from_secs(20);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const TASKS_TIMEOUT: Duration = Duration::from_secs(5);

const DAEMON_LOG_MAX: usize = 512 * 1024;
const DAEMON_LOG_ROTATED_THRESHOLD: usize = 128 * 1024;
const DAEMON_LOG_ROTATED_MAX: usize = 128 * 1024;
const SERVICE_LOG_MAX: usize = 256 * 1024;
const VIEWER_LOG_MAX: usize = 256 * 1024;
const STATE_JSON_MAX: usize = 256 * 1024;

const EXCLUDED_BY_POLICY: &[&str] = &[
    "screenshots",
    "passcodes",
    "apple_id_credentials",
    "anisette_state",
    "viewer_tokens",
    "tls_private_keys",
    "task_payloads",
];

#[derive(Debug, Serialize)]
struct Manifest {
    schema_version: u32,
    created_at_utc: String,
    cli_version: String,
    os: String,
    arch: String,
    instance: String,
    daemon_reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_error: Option<String>,
    files: Vec<ManifestFile>,
    excluded_by_policy: &'static [&'static str],
}

#[derive(Debug, Serialize)]
struct ManifestFile {
    path: String,
    bytes: usize,
    truncated: bool,
    redactions: usize,
}

#[derive(Debug, Serialize)]
struct TasksSummary {
    total: usize,
    by_state: BTreeMap<String, usize>,
    recent: Vec<TaskSummaryItem>,
}

#[derive(Debug, Serialize)]
struct TaskSummaryItem {
    id: String,
    state: String,
    owner: String,
    steps: u64,
    started: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<u64>,
}

/// Configurable file-system locations for [`collect_bundle`], overridable in unit tests so tests never read the
/// developer's real `~/.config/iphone-control/env` or logs.
struct Sources {
    socket: PathBuf,
    data_dir: PathBuf,
    named: Option<String>,
    shared_env_file: PathBuf,
    instance_env_file: Option<PathBuf>,
    service_daemon_log: Option<PathBuf>,
    viewer_log_candidates: Vec<PathBuf>,
    include_process_env: bool,
}

impl Sources {
    fn from_host(socket: &Path, data_dir: &Path, named: Option<&str>) -> Self {
        let shared_env_file = ictl_update::envfile::path();
        let instance_env_file =
            named.and_then(|n| protocol::instance::registry_dir().ok().map(|dir| dir.join(format!("{n}.env"))));
        let (service_daemon_log, mut viewer_log_candidates) = platform_service_logs(named);
        viewer_log_candidates.insert(0, data_dir.join("logs/viewer.log"));
        Self {
            socket: socket.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            named: named.map(ToOwned::to_owned),
            shared_env_file,
            instance_env_file,
            service_daemon_log,
            viewer_log_candidates,
            include_process_env: true,
        }
    }
}

/// Platform-specific daemon/viewer background service logs (macOS launchd / Windows Task Scheduler; Linux never
/// shells out to `journalctl` so offline collection never hangs).
fn platform_service_logs(named: Option<&str>) -> (Option<PathBuf>, Vec<PathBuf>) {
    if cfg!(target_os = "macos") {
        let logs = ictl_update::envfile::home().join("Library/Logs/iphone-control");
        let (d, v) = match named {
            Some(n) => (logs.join(format!("{n}-daemon.log")), logs.join(format!("{n}-viewer.log"))),
            None => (logs.join("daemon.log"), logs.join("viewer.log")),
        };
        return (Some(d), vec![v]);
    }
    if cfg!(windows) {
        let dir = ictl_update::envfile::config_dir().join("service");
        let (d, v) = match named {
            Some(n) => {
                (dir.join(format!("iphone-control@{n}.log")), dir.join(format!("iphone-control-viewer@{n}.log")))
            }
            None => (dir.join("iphone-control.log"), dir.join("iphone-control-viewer.log")),
        };
        return (Some(d), vec![v]);
    }
    (None, Vec::new())
}

/// Entry point for `iphone-control diagnose [--output FILE]`.
pub async fn run(socket: &Path, data_dir: &Path, named: Option<&str>, output: Option<PathBuf>) -> anyhow::Result<()> {
    let target = output.unwrap_or_else(default_output_path);
    let (dir, name) = validate_output_path(&target)?;
    let sources = Sources::from_host(socket, data_dir, named);
    let (entries, manifest) = collect_bundle(&sources).await;
    write_archive(&dir, &name, &entries, &manifest)?;

    let total_files = manifest.files.len() + 1;
    let total_redactions: usize = manifest.files.iter().map(|f| f.redactions).sum();
    if manifest.daemon_reachable {
        println!(
            "{}",
            ictl_l10n::trf!(
                "已生成脱敏诊断包：{}（{} 个文件，共脱敏 {} 处）",
                "Wrote redacted diagnostic bundle: {} ({} files, {} redactions)",
                target.display(),
                total_files,
                total_redactions
            )
        );
    } else {
        println!(
            "{}",
            ictl_l10n::trf!(
                "守护进程不可达，已生成离线脱敏诊断包：{}（{} 个文件，共脱敏 {} 处）",
                "Daemon unreachable; wrote offline redacted diagnostic bundle: {} ({} files, {} redactions)",
                target.display(),
                total_files,
                total_redactions
            )
        );
    }
    Ok(())
}

fn default_output_path() -> PathBuf {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    PathBuf::from(format!("iphone-control-diagnose-{ts}.tar.gz"))
}

/// Pre-validates the archive output path before collecting any data: rejects existing directories or symlinks and
/// normalizes bare filenames (e.g. `diag.tar.gz`) to parent `.`.
pub(crate) fn validate_output_path(path: &Path) -> anyhow::Result<(PathBuf, String)> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::trf!("无效的输出文件路径：{}", "Invalid output file path: {}", path.display())
            )
        })?
        .to_owned();
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "拒绝覆盖符号链接目标：{}",
                    "Refusing to write to a symlink target: {}",
                    path.display()
                )
            );
        }
        Ok(meta) if meta.is_dir() => {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "输出路径是已存在的目录，请指定具体文件名：{}",
                    "Output path is an existing directory; pass a file path: {}",
                    path.display()
                )
            );
        }
        // anything else that isn't a regular file (a FIFO, a socket, a device): opening one can block for ever or
        // write where the path doesn't say. Recording makes its own private file of an existing one instead
        Ok(meta) if !meta.is_file() => {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "输出路径不是普通文件（{}）：请指定一个普通文件路径",
                    "The output path isn't a regular file ({}): pass a regular file path",
                    path.display()
                )
            );
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    }
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).to_path_buf();
    Ok((dir, file_name))
}

async fn collect_bundle(sources: &Sources) -> (Vec<(String, Vec<u8>)>, Manifest) {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut files: Vec<ManifestFile> = Vec::new();

    let mut push_file = |rel_path: &str, bytes: Vec<u8>, truncated: bool, redactions: usize| {
        files.push(ManifestFile { path: rel_path.to_owned(), bytes: bytes.len(), truncated, redactions });
        entries.push((rel_path.to_owned(), bytes));
    };

    // 1. Doctor report (online via daemon, or degraded offline host probe).
    let (mut report, daemon_reachable, daemon_error) =
        match protocol::call(&sources.socket, &Request::Doctor, Some(DOCTOR_TIMEOUT)).await {
            Ok(Response::Text { text, data, .. }) => {
                let report = match data {
                    Some(Data::Doctor(r)) => *r,
                    _ => DoctorReport::from_legacy_text(&text),
                };
                (report, true, None)
            }
            Ok(Response::Error { message, .. }) => {
                let (err_redacted, _) = redact_diagnostics(&message);
                let offline = build_offline_doctor_report(sources.named.as_deref(), &err_redacted).await;
                (offline, false, Some(err_redacted))
            }
            Ok(Response::Image { caption, .. }) => {
                let (err_redacted, _) = redact_diagnostics(&format!("unexpected image response: {caption}"));
                let offline = build_offline_doctor_report(sources.named.as_deref(), &err_redacted).await;
                (offline, false, Some(err_redacted))
            }
            Err(e) => {
                let (err_redacted, _) = redact_diagnostics(&format!("{e:#}"));
                let offline = build_offline_doctor_report(sources.named.as_deref(), &err_redacted).await;
                (offline, false, Some(err_redacted))
            }
        };

    let doctor_redactions = report.redact_with_counted(redact_diagnostics);
    let doctor_json = serde_json::to_vec_pretty(&report).unwrap_or_default();
    push_file("doctor.json", doctor_json, false, doctor_redactions);
    // `doctor.txt` renders the already-redacted `report`, so record only any additional text-pass redactions to avoid
    // double-counting `doctor_redactions` in the manifest/CLI summary total.
    let (doctor_txt, txt_extra_redactions) = redact_diagnostics(&report.render_text());
    push_file("doctor.txt", doctor_txt.into_bytes(), false, txt_extra_redactions);

    // 2. Online daemon snapshot (`status.json`) and task summary (`tasks_summary.json`).
    if daemon_reachable {
        if let Ok(Response::Text { text, .. }) =
            protocol::call(&sources.socket, &Request::Daemon, Some(SNAPSHOT_TIMEOUT)).await
        {
            let (bytes, redactions) = redact_json_bytes(text.as_bytes());
            push_file("status.json", bytes, false, redactions);
        }
        if let Ok(Response::Text { text, .. }) =
            protocol::call(&sources.socket, &Request::TaskList, Some(TASKS_TIMEOUT)).await
            && let Ok(list) = serde_json::from_str::<Vec<TaskInfo>>(&text)
        {
            let (summary, redactions) = summarize_tasks(&list);
            let bytes = serde_json::to_vec_pretty(&summary).unwrap_or_default();
            push_file("tasks_summary.json", bytes, false, redactions);
        }
    }

    // 3. Whitelisted sanitized config (`config.redacted.txt`).
    let (config_txt, config_redactions) = collect_redacted_config(sources);
    push_file("config.redacted.txt", config_txt.into_bytes(), false, config_redactions);

    // 4. Persisted state (`state.redacted.json`, capped at 256 KiB).
    let state_path = sources.data_dir.join("state.json");
    if let Ok((raw_state, truncated)) = read_prefix_bytes(&state_path, STATE_JSON_MAX) {
        let (bytes, redactions) = redact_json_bytes(&raw_state);
        push_file("state.redacted.json", bytes, truncated, redactions);
    }

    // 5. Log tails (`logs/daemon.log`, optional `logs/daemon.log.1`, optional service daemon log, `logs/viewer.log`).
    let daemon_log_path = sources.data_dir.join("logs/daemon.log");
    let mut has_daemon_log = false;
    let mut daemon_log_len = 0usize;
    if let Ok((raw, truncated, file_len)) = read_tail_utf8(&daemon_log_path, DAEMON_LOG_MAX) {
        has_daemon_log = true;
        daemon_log_len = file_len;
        let (clean, redactions) = redact_diagnostics(&raw);
        push_file("logs/daemon.log", clean.into_bytes(), truncated, redactions);
    }
    if daemon_log_len < DAEMON_LOG_ROTATED_THRESHOLD {
        let rotated = sources.data_dir.join("logs/daemon.log.1");
        if let Ok((raw, truncated, _)) = read_tail_utf8(&rotated, DAEMON_LOG_ROTATED_MAX) {
            let (clean, redactions) = redact_diagnostics(&raw);
            push_file("logs/daemon.log.1", clean.into_bytes(), truncated, redactions);
        }
    }
    if let Some(svc_log) = &sources.service_daemon_log
        && svc_log != &daemon_log_path
        && let Ok((raw, truncated, _)) = read_tail_utf8(svc_log, SERVICE_LOG_MAX)
    {
        let target_name = if has_daemon_log { "logs/service-daemon.log" } else { "logs/daemon.log" };
        let (clean, redactions) = redact_diagnostics(&raw);
        push_file(target_name, clean.into_bytes(), truncated, redactions);
    }
    for cand in &sources.viewer_log_candidates {
        if let Ok((raw, truncated, _)) = read_tail_utf8(cand, VIEWER_LOG_MAX) {
            let (clean, redactions) = redact_diagnostics(&raw);
            push_file("logs/viewer.log", clean.into_bytes(), truncated, redactions);
            break;
        }
    }

    let manifest = Manifest {
        schema_version: 1,
        created_at_utc: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        cli_version: env!("CARGO_PKG_VERSION").into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        instance: sources.named.as_deref().unwrap_or(protocol::instance::DEFAULT).into(),
        daemon_reachable,
        daemon_error,
        files,
        excluded_by_policy: EXCLUDED_BY_POLICY,
    };
    (entries, manifest)
}

async fn build_offline_doctor_report(named: Option<&str>, daemon_error: &str) -> DoctorReport {
    let usbmuxd_up = ictl_device::usbmuxd_running().await;
    let usb = ictl_device::host_ios_usb_present().await;
    let removed_env = env::active_removed();

    let mut conn = DoctorSection {
        id: "connection".into(),
        title: ictl_l10n::tr!("设备连接（离线降级诊断）", "Device connection (offline degraded check)").into(),
        reference_only: false,
        checks: vec![DoctorCheck {
            id: "daemon_unreachable".into(),
            severity: DoctorSeverity::Fail,
            message: ictl_l10n::trf!("连不上守护进程：{daemon_error}", "Daemon unreachable: {daemon_error}"),
            hints: vec![
                ictl_l10n::tr!(
                    "先启动守护进程（iphone-control service start 或 iphone-control daemon）",
                    "Start the daemon first (iphone-control service start or iphone-control daemon)"
                )
                .into(),
            ],
        }],
    };
    if usbmuxd_up {
        conn.checks.push(DoctorCheck {
            id: "usbmuxd".into(),
            severity: DoctorSeverity::Ok,
            message: ictl_l10n::tr!("usbmuxd 在运行", "usbmuxd is running").into(),
            hints: Vec::new(),
        });
    } else if usb == Some(true) {
        conn.checks.push(DoctorCheck {
            id: "usbmuxd".into(),
            severity: DoctorSeverity::Fail,
            message: ictl_l10n::tr!(
                "USB 上接着手机，但 usbmuxd 没在运行",
                "A phone is on USB but usbmuxd isn't running"
            )
            .into(),
            hints: Vec::new(),
        });
    } else {
        conn.checks.push(DoctorCheck {
            id: "usbmuxd".into(),
            severity: DoctorSeverity::Info,
            message: ictl_l10n::tr!("usbmuxd 没在运行", "usbmuxd isn't running").into(),
            hints: Vec::new(),
        });
    }
    match usb {
        Some(true) => conn.checks.push(DoctorCheck {
            id: "usb_device".into(),
            severity: DoctorSeverity::Ok,
            message: ictl_l10n::tr!("USB 上有 iPhone/iPad", "An iPhone/iPad is on USB").into(),
            hints: Vec::new(),
        }),
        Some(false) => conn.checks.push(DoctorCheck {
            id: "usb_device".into(),
            severity: DoctorSeverity::Note,
            message: ictl_l10n::tr!("USB 上未检测到 iPhone/iPad", "No iPhone/iPad detected on USB").into(),
            hints: Vec::new(),
        }),
        None => {}
    }

    let mut sections = vec![conn];
    if !removed_env.is_empty() {
        let checks = removed_env
            .into_iter()
            .map(|v| DoctorCheck {
                id: "removed_env".into(),
                severity: DoctorSeverity::Warn,
                message: ictl_l10n::trf!("已移除的配置项 {}（{}）", "Removed setting {} ({})", v.name, v.reason()),
                hints: Vec::new(),
            })
            .collect();
        sections.push(DoctorSection {
            id: "extras".into(),
            title: ictl_l10n::tr!("附加功能", "Extras").into(),
            reference_only: false,
            checks,
        });
    }
    let summary = DoctorReport::compute_summary(&sections, false);
    DoctorReport {
        schema_version: DoctorReport::SCHEMA_VERSION,
        version: env!("CARGO_PKG_VERSION").into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        instance: named.map(ToOwned::to_owned),
        device: None,
        sections,
        summary,
        redacted: false,
    }
}

fn summarize_tasks(list: &[TaskInfo]) -> (TasksSummary, usize) {
    let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
    let mut redactions = 0usize;
    for t in list {
        *by_state.entry(t.state.clone()).or_default() += 1;
    }
    let recent = list
        .iter()
        .rev()
        .take(20)
        .map(|t| {
            let (owner, n) = redact_diagnostics(&t.owner);
            redactions += n;
            TaskSummaryItem {
                id: t.id.clone(),
                state: t.state.clone(),
                owner,
                steps: t.steps,
                started: t.started,
                ended: t.ended,
            }
        })
        .collect();
    (TasksSummary { total: list.len(), by_state, recent }, redactions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvClass {
    SecretHandle,
    SecretChars,
    SecretEntries,
    Udid,
    RedactedValue,
    Unknown,
}

fn classify_env_key(key: &str) -> EnvClass {
    if env::is_secret_env_key(key) {
        return EnvClass::SecretHandle;
    }
    if matches!(
        key,
        env::TG_BOT_TOKEN | env::TG_CHAT_ID | env::BARK_KEY | env::CODEX_API_KEY | env::VIEWER_TOKEN | env::TASK_TOKEN
    ) {
        return EnvClass::SecretChars;
    }
    if matches!(key, env::PROTECTED_APPS | env::UNPROTECT_APPS) {
        return EnvClass::SecretEntries;
    }
    if key == env::UDID {
        return EnvClass::Udid;
    }
    if env::ALL.iter().any(|v| v.name == key) {
        return EnvClass::RedactedValue;
    }
    EnvClass::Unknown
}

fn sanitize_env_entry(key: &str, value: &str) -> (String, usize) {
    match classify_env_key(key) {
        EnvClass::SecretHandle => ("<set (secret handle)>".to_owned(), 1),
        EnvClass::SecretChars => (format!("<set ({} chars)>", value.chars().count()), 1),
        EnvClass::SecretEntries => {
            let count = value.split(',').map(str::trim).filter(|s| !s.is_empty()).count();
            (format!("<set ({count} entries)>"), 1)
        }
        EnvClass::Udid => {
            let (masked, changed) = redact_report(value);
            if changed { (masked, 1) } else { (format!("<set ({} chars)>", value.chars().count()), 1) }
        }
        EnvClass::RedactedValue => redact_diagnostics(value),
        EnvClass::Unknown => ("<redacted_unknown_key>".to_owned(), 1),
    }
}

fn collect_redacted_config(sources: &Sources) -> (String, usize) {
    let mut out = String::new();
    let mut total_redactions = 0usize;

    let mut emit_file = |label: &str, path: &Path| {
        let (path_display, n) = redact_diagnostics(&path.display().to_string());
        total_redactions += n;
        out.push_str(&format!("# {label} ({path_display})\n"));
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let pairs = protocol::envfmt::last_values(protocol::envfmt::parse(&text));
                let mut wrote_any = false;
                for (k, v) in pairs {
                    if v.trim().is_empty() {
                        continue;
                    }
                    let (clean, r) = sanitize_env_entry(&k, &v);
                    total_redactions += r;
                    out.push_str(&format!("{k}={clean}\n"));
                    wrote_any = true;
                }
                if !wrote_any {
                    out.push_str("# (no non-empty entries)\n");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                out.push_str("# (not present)\n");
            }
            Err(e) => {
                let (msg, r) = redact_diagnostics(&e.to_string());
                total_redactions += r;
                out.push_str(&format!("# (unreadable: {msg})\n"));
            }
        }
        out.push('\n');
    };

    emit_file("shared env file", &sources.shared_env_file);
    if let Some(inst) = &sources.instance_env_file {
        emit_file("instance env file", inst);
    }

    out.push_str("# process environment (whitelisted ictl_protocol::env::ALL only)\n");
    if sources.include_process_env {
        let mut wrote_any = false;
        for v in env::ALL {
            if let Some(val) = env::get(v.name) {
                let (clean, r) = sanitize_env_entry(v.name, &val);
                total_redactions += r;
                out.push_str(&format!("{}={clean}\n", v.name));
                wrote_any = true;
            }
        }
        if !wrote_any {
            out.push_str("# (no whitelisted process variables set)\n");
        }
    } else {
        out.push_str("# (skipped in isolated test)\n");
    }

    (out, total_redactions)
}

/// Checks whether a dot-separated bundle ID segment looks like a 10-character Apple Developer Team ID
/// (10 ASCII uppercase alphanumeric characters containing at least one letter and at least one digit).
fn looks_like_apple_team_segment(seg: &str) -> bool {
    seg.len() == 10
        && seg.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && seg.bytes().any(|b| b.is_ascii_uppercase())
        && seg.bytes().any(|b| b.is_ascii_digit())
}

fn mask_wda_bundle(bundle: &str, known_team_id: Option<&str>) -> (String, usize) {
    let mut redactions = 0usize;
    let parts: Vec<String> = bundle
        .split('.')
        .map(|seg| {
            let matches_known = known_team_id.is_some_and(|tid| !tid.is_empty() && seg.eq_ignore_ascii_case(tid));
            if matches_known || looks_like_apple_team_segment(seg) {
                redactions += 1;
                "<team-id>".to_owned()
            } else {
                seg.to_owned()
            }
        })
        .collect();
    let joined = parts.join(".");
    let (clean, extra) = redact_diagnostics(&joined);
    (clean, redactions + extra)
}

/// Recursively redacts an unescaped [`serde_json::Value`] AST so Windows backslashes (`C:\Users\...`) are matched
/// before JSON serialization, multi-device UDID map keys never collide, and `device.name` / `team_id` / `wda_bundle`
/// team segments are explicitly masked.
fn redact_json_value(val: &mut Value) -> usize {
    redact_json_inner(val, false)
}

fn redact_json_inner(val: &mut Value, is_device_obj: bool) -> usize {
    match val {
        Value::String(s) => {
            let (clean, n) = redact_diagnostics(s);
            if n > 0 {
                *s = clean;
            }
            n
        }
        Value::Array(arr) => arr.iter_mut().map(|item| redact_json_inner(item, is_device_obj)).sum(),
        Value::Object(map) => {
            let known_team_id = map
                .get("team_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "<team-id>")
                .map(ToOwned::to_owned);
            let old = std::mem::take(map);
            let mut new_map = Map::with_capacity(old.len());
            let mut used_keys: HashSet<String> = HashSet::with_capacity(old.len());
            let mut redactions = 0usize;

            for (raw_key, mut child) in old {
                let (mut key, key_r) = redact_diagnostics(&raw_key);
                redactions += key_r;
                if !used_keys.insert(key.clone()) {
                    let base = key.clone();
                    let mut idx = 2usize;
                    loop {
                        let candidate = format!("{base}#{idx}");
                        if used_keys.insert(candidate.clone()) {
                            key = candidate;
                            break;
                        }
                        idx += 1;
                    }
                }
                match raw_key.as_str() {
                    "name" if is_device_obj => {
                        if let Value::String(s) = &mut child
                            && !s.is_empty()
                            && s != "<device-name>"
                        {
                            *s = "<device-name>".into();
                            redactions += 1;
                        }
                    }
                    "team_id" => {
                        if let Value::String(s) = &mut child
                            && !s.is_empty()
                            && s != "<team-id>"
                        {
                            *s = "<team-id>".into();
                            redactions += 1;
                        }
                    }
                    "wda_bundle" => {
                        if let Value::String(s) = &mut child {
                            let (clean, n) = mask_wda_bundle(s, known_team_id.as_deref());
                            if n > 0 {
                                *s = clean;
                                redactions += n;
                            }
                        }
                    }
                    "device" | "devices" => {
                        redactions += redact_json_inner(&mut child, true);
                    }
                    _ => {
                        redactions += redact_json_inner(&mut child, false);
                    }
                }
                new_map.insert(key, child);
            }
            *map = new_map;
            redactions
        }
        _ => 0,
    }
}

fn redact_json_bytes(raw: &[u8]) -> (Vec<u8>, usize) {
    if let Ok(mut val) = serde_json::from_slice::<Value>(raw) {
        let redactions = redact_json_value(&mut val);
        let bytes = serde_json::to_vec_pretty(&val).unwrap_or_default();
        return (bytes, redactions);
    }
    let text = String::from_utf8_lossy(raw);
    let (clean, redactions) = redact_diagnostics(&text);
    (clean.into_bytes(), redactions)
}

fn read_prefix_bytes(path: &Path, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    let truncated = len > max_bytes as u64;
    let mut buf = Vec::with_capacity((len as usize).min(max_bytes));
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok((buf, truncated))
}

/// Reads at most the last `max_bytes` of `path` on a valid UTF-8 character boundary.
/// Returns `(text, truncated, original_file_len)`.
fn read_tail_utf8(path: &Path, max_bytes: usize) -> io::Result<(String, bool, usize)> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len <= max_bytes as u64 {
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)?;
        return Ok((String::from_utf8_lossy(&buf).into_owned(), false, len as usize));
    }
    f.seek(SeekFrom::End(-(max_bytes as i64)))?;
    let mut buf = Vec::with_capacity(max_bytes);
    f.read_to_end(&mut buf)?;
    // Advance past any partial leading UTF-8 continuation bytes (`10xxxxxx`).
    let mut start = 0usize;
    while start < buf.len() && (buf[start] & 0xC0) == 0x80 {
        start += 1;
    }
    let body = String::from_utf8_lossy(&buf[start..]);
    let text = format!("... (truncated to last {} KiB)\n{body}", max_bytes / 1024);
    Ok((text, true, len as usize))
}

fn write_archive(dir: &Path, name: &str, entries: &[(String, Vec<u8>)], manifest: &Manifest) -> anyhow::Result<()> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest)?;
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    ictl_fs::write_atomic_with(dir, name, 0o600, |f| {
        let gz = GzEncoder::new(f, Compression::default());
        let mut tar = tar::Builder::new(gz);
        append_tar_bytes(&mut tar, "diagnose/manifest.json", &manifest_bytes, now_unix)?;
        for (rel, data) in entries {
            append_tar_bytes(&mut tar, &format!("diagnose/{rel}"), data, now_unix)?;
        }
        let gz = tar.into_inner()?;
        gz.finish()?;
        Ok(())
    })
    .with_context(|| dir.join(name).display().to_string())
}

fn append_tar_bytes<W: io::Write>(tar: &mut tar::Builder<W>, path: &str, data: &[u8], mtime: u64) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(mtime);
    header.set_cksum();
    tar.append_data(&mut header, path, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use serde_json::json;
    use tar::Archive;

    fn read_tar_gz(path: &Path) -> BTreeMap<String, String> {
        let f = File::open(path).unwrap();
        let gz = GzDecoder::new(f);
        let mut ar = Archive::new(gz);
        let mut out = BTreeMap::new();
        for entry in ar.entries().unwrap() {
            let mut e = entry.unwrap();
            let p = e.path().unwrap().to_string_lossy().into_owned();
            let mut body = String::new();
            e.read_to_string(&mut body).unwrap();
            out.insert(p, body);
        }
        out
    }

    #[test]
    fn env_classification_covers_every_all_and_removed_constant() {
        for v in env::ALL {
            let class = classify_env_key(v.name);
            assert_ne!(class, EnvClass::Unknown, "known env::ALL var {} must not classify as Unknown", v.name);
        }
        assert_eq!(classify_env_key(env::CODEX_API_KEY), EnvClass::SecretChars);
        assert_eq!(classify_env_key(env::TG_BOT_TOKEN), EnvClass::SecretChars);
        assert_eq!(classify_env_key(env::PROTECTED_APPS), EnvClass::SecretEntries);
        assert_eq!(classify_env_key(env::UDID), EnvClass::Udid);
        assert_eq!(classify_env_key(env::WDA_UNSIGNED), EnvClass::RedactedValue);
        for v in env::REMOVED {
            assert_eq!(
                classify_env_key(v.name),
                EnvClass::Unknown,
                "removed var {} must be redacted as unknown",
                v.name
            );
            let (clean, n) = sanitize_env_entry(v.name, "legacy-secret-value");
            assert_eq!(clean, "<redacted_unknown_key>");
            assert_eq!(n, 1);
        }
    }

    #[test]
    fn json_ast_redaction_handles_windows_paths_duplicate_udid_keys_and_device_team_fields() {
        let mut val = json!({
            "team_id": "9A2B3C4D5E",
            "wda_bundle": "com.example.WebDriverAgentRunner.9A2B3C4D5E",
            "safe_bundle": "com.example.wda",
            "device": {
                "udid": "00008130-0011223344556F78",
                "name": "Alice's iPhone",
                "product_type": "iPhone16,2"
            },
            "devices": [
                {"udid": "00008130-0011223344556F78", "name": "Work Phone"},
                {"udid": "00008130-0099887766556F78", "name": "Personal Phone"}
            ],
            "instance": {
                "data_dir": r"C:\Users\alice\AppData\Local\iphone-control"
            },
            "screens": {
                "00008130-0011223344556F78": {"width": 393, "height": 852},
                "00008130-0099887766556F78": {"width": 430, "height": 932}
            }
        });
        let count = redact_json_value(&mut val);
        assert!(count > 0);
        assert_eq!(val["team_id"], "<team-id>");
        assert_eq!(val["wda_bundle"], "com.example.WebDriverAgentRunner.<team-id>");
        assert_eq!(val["safe_bundle"], "com.example.wda");
        assert_eq!(val["device"]["name"], "<device-name>");
        assert_eq!(val["device"]["udid"], "0000…6F78");
        assert_eq!(val["devices"][0]["name"], "<device-name>");
        assert_eq!(val["devices"][1]["name"], "<device-name>");
        assert_eq!(val["instance"]["data_dir"], r"~\AppData\Local\iphone-control");
        let screens = val["screens"].as_object().unwrap();
        assert_eq!(screens.len(), 2, "colliding redacted UDID keys must be deduplicated: {screens:?}");
        assert!(screens.contains_key("0000…6F78") && screens.contains_key("0000…6F78#2"), "{screens:?}");

        // `com.example.wda` without team segment stays intact even without sibling `team_id`.
        let mut status_like = json!({"persisted": {"wda_bundle": "com.example.wda"}});
        redact_json_value(&mut status_like);
        assert_eq!(status_like["persisted"]["wda_bundle"], "com.example.wda");
    }

    #[test]
    fn read_tail_utf8_truncates_cleanly_on_multibyte_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.log");
        // Each '中' is 3 bytes; 2000 * 3 = 6000 bytes > 1024 byte cap.
        let content = "中".repeat(2000);
        std::fs::write(&p, &content).unwrap();
        let (text, truncated, orig_len) = read_tail_utf8(&p, 1024).unwrap();
        assert!(truncated);
        assert_eq!(orig_len, 6000);
        assert!(text.starts_with("... (truncated to last 1 KiB)\n"));
        assert!(!text.contains('\u{FFFD}'), "UTF-8 boundary handling must not introduce replacement chars");
    }

    #[test]
    fn validate_output_path_rejects_directory_and_symlink_and_handles_bare_filename() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_output_path(dir.path()).is_err());

        let (parent, name) = validate_output_path(Path::new("diag.tar.gz")).unwrap();
        assert_eq!(parent, Path::new("."));
        assert_eq!(name, "diag.tar.gz");

        #[cfg(unix)]
        {
            let link = dir.path().join("link.tar.gz");
            std::os::unix::fs::symlink(dir.path().join("real.tar.gz"), &link).unwrap();
            assert!(validate_output_path(&link).is_err());
            let fifo = dir.path().join("diag.fifo");
            let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert!(validate_output_path(&fifo).is_err(), "FIFO output must be rejected");
            assert!(validate_output_path(Path::new("/dev/null")).is_err(), "character device must be rejected");
        }
    }

    #[tokio::test]
    async fn diagnose_offline_bundle_enforces_whitelist_redaction_mode_and_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("logs")).unwrap();
        std::fs::create_dir_all(data_dir.join("account")).unwrap();
        std::fs::create_dir_all(data_dir.join("passcodes")).unwrap();
        std::fs::create_dir_all(data_dir.join("tasks")).unwrap();

        // Prohibited files that MUST NEVER enter the archive.
        std::fs::write(data_dir.join("account/credentials.json"), "APPLE_SECRET_NEVER_PACK").unwrap();
        std::fs::write(data_dir.join("passcodes/device.bin"), "PASSCODE_NEVER_PACK").unwrap();
        std::fs::write(data_dir.join("viewer-tokens.json"), "VIEWER_TOKEN_NEVER_PACK").unwrap();
        std::fs::write(data_dir.join("tasks/t1.jsonl"), "TASK_PAYLOAD_NEVER_PACK").unwrap();

        // Whitelisted state.json & oversized daemon.log.
        std::fs::write(
            data_dir.join("state.json"),
            serde_json::to_string(&json!({
                "team_id": "9A2B3C4D5E",
                "wda_bundle": "com.example.WebDriverAgentRunner.9A2B3C4D5E",
                "selected_udid": "00008130-001A2B3C4D5E6F78"
            }))
            .unwrap(),
        )
        .unwrap();
        let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let big_log = format!(
            "{}\nAuthorization: Bearer topsecret-jwt\nviewer={hex64}\n您的验证码是 482910，5分钟内有效\nUDID 00008130-001A2B3C4D5E6F78\n",
            "x".repeat(DAEMON_LOG_MAX + 4096)
        );
        std::fs::write(data_dir.join("logs/daemon.log"), big_log).unwrap();

        let env_path = tmp.path().join("env");
        let removed_name = env::REMOVED[0].name;
        std::fs::write(
            &env_path,
            format!(
                "{}=custom-non-sk-key\n{}=00008130-001A2B3C4D5E6F78\n{}=https://alice:pw@10.0.0.5/a?k=v\n{}=legacy-secret\n",
                env::CODEX_API_KEY, env::UDID, env::ANISETTE_URL, removed_name
            ),
        )
        .unwrap();

        let sources = Sources {
            socket: tmp.path().join("missing.sock"),
            data_dir,
            named: None,
            shared_env_file: env_path,
            instance_env_file: None,
            service_daemon_log: None,
            viewer_log_candidates: Vec::new(),
            include_process_env: false,
        };
        let (entries, manifest) = collect_bundle(&sources).await;
        assert!(!manifest.daemon_reachable);
        assert!(manifest.daemon_error.is_some());

        let out_path = tmp.path().join("diag.tar.gz");
        let (dir, name) = validate_output_path(&out_path).unwrap();
        write_archive(&dir, &name, &entries, &manifest).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "diagnostic archive must be mode 0600");
        }

        let unpacked = read_tar_gz(&out_path);
        for path in unpacked.keys() {
            assert!(path.starts_with("diagnose/"), "every tar entry must live under diagnose/: {path}");
        }
        assert!(unpacked.contains_key("diagnose/manifest.json"));
        assert!(unpacked.contains_key("diagnose/doctor.json"));
        assert!(unpacked.contains_key("diagnose/doctor.txt"));
        assert!(unpacked.contains_key("diagnose/config.redacted.txt"));
        assert!(unpacked.contains_key("diagnose/state.redacted.json"));
        assert!(unpacked.contains_key("diagnose/logs/daemon.log"));
        assert!(!unpacked.contains_key("diagnose/status.json"), "offline mode omits status.json");

        let all_text: String = unpacked.values().cloned().collect();
        for forbidden in [
            "APPLE_SECRET_NEVER_PACK",
            "PASSCODE_NEVER_PACK",
            "VIEWER_TOKEN_NEVER_PACK",
            "TASK_PAYLOAD_NEVER_PACK",
            "custom-non-sk-key",
            "legacy-secret",
            "00008130-001A2B3C4D5E6F78",
            "9A2B3C4D5E",
            "topsecret-jwt",
            hex64,
            "482910",
            "10.0.0.5",
        ] {
            assert!(!all_text.contains(forbidden), "archive leaked forbidden secret {forbidden:?}");
        }
        let log_body = &unpacked["diagnose/logs/daemon.log"];
        assert!(log_body.starts_with("... (truncated to last 512 KiB)\n"));
        assert!(log_body.contains("[OTP_REDACTED]") && log_body.contains("<token>"));
        let cfg_body = &unpacked["diagnose/config.redacted.txt"];
        assert!(cfg_body.contains(&format!("{}=<set (17 chars)>", env::CODEX_API_KEY)), "{cfg_body}");
        assert!(cfg_body.contains(&format!("{}=0000…6F78", env::UDID)), "{cfg_body}");
        assert!(cfg_body.contains(&format!("{removed_name}=<redacted_unknown_key>")), "{cfg_body}");
    }

    #[tokio::test]
    async fn diagnose_online_bundle_collects_doctor_status_and_stripped_tasks_summary() {
        let dir = ictl_fs::short_temp_dir("diag-on");
        let sock = dir.join("ctl.sock");
        let data_dir = dir.join("data");
        std::fs::create_dir_all(data_dir.join("logs")).unwrap();
        std::fs::write(data_dir.join("logs/daemon.log"), "2026-12-29 ok 192.168.1.9\n").unwrap();

        let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let env_val: Value = serde_json::from_str(&line).unwrap();
                let op = env_val["op"].as_str().unwrap_or_default();
                let resp = match op {
                    "doctor" => {
                        let report = DoctorReport {
                            schema_version: DoctorReport::SCHEMA_VERSION,
                            version: "0.7.0".into(),
                            os: "linux".into(),
                            arch: "x86_64".into(),
                            instance: None,
                            device: Some(protocol::DoctorDevice {
                                udid: "00008130-001A2B3C4D5E6F78".into(),
                                product_type: "iPhone16,2".into(),
                                ios_version: "27.3".into(),
                                link: Some("usb".into()),
                                state: "Ready".into(),
                                native: true,
                            }),
                            sections: vec![DoctorSection {
                                id: "connection".into(),
                                title: "Device connection".into(),
                                reference_only: false,
                                checks: vec![DoctorCheck {
                                    id: "usbmuxd".into(),
                                    severity: DoctorSeverity::Ok,
                                    message: "Connected 00008130-001A2B3C4D5E6F78".into(),
                                    hints: Vec::new(),
                                }],
                            }],
                            summary: protocol::DoctorSummary {
                                ok: true,
                                failures: 0,
                                warnings: 0,
                                reconnecting: false,
                            },
                            redacted: false,
                        };
                        Response::Text {
                            text: report.render_text(),
                            outcome: None,
                            data: Some(Data::Doctor(Box::new(report))),
                            device: None,
                        }
                    }
                    "daemon" => Response::text(
                        serde_json::to_string(&json!({
                            "version": "0.7.0",
                            "state": {"state": "ready"},
                            "device": {"udid": "00008130-001A2B3C4D5E6F78", "name": "Secret Owner iPhone"},
                            "devices": [{"udid": "00008130-001A2B3C4D5E6F78", "name": "Secret Owner iPhone"}],
                            "persisted": {"wda_bundle": "com.example.WebDriverAgentRunner.9A2B3C4D5E"}
                        }))
                        .unwrap(),
                    ),
                    "task_list" => Response::text(
                        serde_json::to_string(&vec![TaskInfo {
                            id: "task-1".into(),
                            title: "PRIVATE_TASK_TITLE_DO_NOT_LEAK".into(),
                            owner: "claude".into(),
                            udid: "00008130-001A2B3C4D5E6F78".into(),
                            state: "completed".into(),
                            started: 1_700_000_000_000,
                            ended: Some(1_700_000_010_000),
                            steps: 4,
                            apps: vec!["com.example.privateapp".into()],
                            mode: ictl_protocol::ControlMode::Drive,
                        }])
                        .unwrap(),
                    ),
                    _ => Response::error("unexpected"),
                };
                let mut reply = serde_json::to_string(&resp).unwrap();
                reply.push('\n');
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });

        let sources = Sources {
            socket: sock,
            data_dir,
            named: None,
            shared_env_file: dir.join("missing.env"),
            instance_env_file: None,
            service_daemon_log: None,
            viewer_log_candidates: Vec::new(),
            include_process_env: false,
        };
        let (entries, manifest) = collect_bundle(&sources).await;
        server.await.unwrap();
        assert!(manifest.daemon_reachable);

        let out_path = dir.join("online.tar.gz");
        let (p, n) = validate_output_path(&out_path).unwrap();
        write_archive(&p, &n, &entries, &manifest).unwrap();
        let unpacked = read_tar_gz(&out_path);

        assert!(unpacked.contains_key("diagnose/status.json"));
        assert!(unpacked.contains_key("diagnose/tasks_summary.json"));
        let doc_json: Value = serde_json::from_str(&unpacked["diagnose/doctor.json"]).unwrap();
        assert_eq!(doc_json["redacted"], true);
        assert_eq!(doc_json["summary"]["ok"], true);
        assert_eq!(doc_json["device"]["udid"], "0000…6F78");

        let status_json: Value = serde_json::from_str(&unpacked["diagnose/status.json"]).unwrap();
        assert_eq!(status_json["device"]["name"], "<device-name>");
        assert_eq!(status_json["persisted"]["wda_bundle"], "com.example.WebDriverAgentRunner.<team-id>");

        let tasks_str = &unpacked["diagnose/tasks_summary.json"];
        assert!(!tasks_str.contains("PRIVATE_TASK_TITLE_DO_NOT_LEAK"), "{tasks_str}");
        assert!(!tasks_str.contains("com.example.privateapp"), "{tasks_str}");
        assert!(!tasks_str.contains("00008130-001A2B3C4D5E6F78"), "{tasks_str}");
        let tasks_val: Value = serde_json::from_str(tasks_str).unwrap();
        assert_eq!(tasks_val["total"], 1);
        assert_eq!(tasks_val["by_state"]["completed"], 1);
        assert_eq!(tasks_val["recent"][0]["id"], "task-1");
        assert_eq!(tasks_val["recent"][0]["steps"], 4);

        // `doctor.txt` must not double-count `doctor.json` redactions in manifest totals.
        let doc_json_meta = manifest.files.iter().find(|f| f.path == "doctor.json").unwrap();
        let doc_txt_meta = manifest.files.iter().find(|f| f.path == "doctor.txt").unwrap();
        assert_eq!(doc_json_meta.redactions, 2, "device.udid + check.message redacted once");
        assert_eq!(doc_txt_meta.redactions, 0, "doctor.txt renders already-redacted report without double-counting");
    }

    #[test]
    fn summarize_tasks_keeps_newest_20_tasks_in_reverse_order() {
        // `Request::TaskList` returns oldest first, newest last.
        let list: Vec<TaskInfo> = (1..=25)
            .map(|i| TaskInfo {
                id: format!("task-{i:02}"),
                title: format!("secret title {i}"),
                owner: "claude".into(),
                udid: "00008130-001A2B3C4D5E6F78".into(),
                state: if i % 2 == 0 { "completed".into() } else { "failed".into() },
                started: 1_700_000_000_000 + i * 1000,
                ended: Some(1_700_000_000_500 + i * 1000),
                steps: i,
                apps: vec!["com.example.secret".into()],
                mode: ictl_protocol::ControlMode::Drive,
            })
            .collect();

        let (summary, redactions) = summarize_tasks(&list);
        assert_eq!(redactions, 0);
        assert_eq!(summary.total, 25);
        assert_eq!(summary.by_state.get("completed"), Some(&12));
        assert_eq!(summary.by_state.get("failed"), Some(&13));
        assert_eq!(summary.recent.len(), 20);
        assert_eq!(summary.recent[0].id, "task-25", "newest task must appear first");
        assert_eq!(summary.recent[19].id, "task-06", "must keep newest 20 tasks and drop oldest 5");
        assert!(!summary.recent.iter().any(|t| t.id == "task-01" || t.id == "task-05"));
    }

    #[test]
    fn diagnose_redacts_secret_handle_env_vars_without_leaking_value_or_length() {
        let upper = format!("{}LOGIN_PASS", env::SECRET_ENV_PREFIX);
        let lower = "ictl_secret_alt";
        let secret = "SuperSecretValue!123456789";
        for key in [upper.as_str(), lower] {
            assert_eq!(classify_env_key(key), EnvClass::SecretHandle);
            let (out, count) = sanitize_env_entry(key, secret);
            assert_eq!(count, 1);
            assert_eq!(out, "<set (secret handle)>");
            assert!(!out.contains(secret));
            assert!(!out.contains(&secret.chars().count().to_string()));
        }
        assert_eq!(classify_env_key(env::ALLOW_SECRET_HANDLES), EnvClass::RedactedValue);
    }
}
