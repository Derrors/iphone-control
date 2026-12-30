//! Every environment variable of this project, in one place: the code reads them through these names, and the
//! tests below keep the list, the code and the documentation in step (a name only in the code, or a setting the
//! configuration page doesn't mention, fails them).
//!
//! The names stay as they are, whatever their prefix: they are in people's settings files
//! (`~/.config/iphone-control/env`), service units and scripts. `IPHONE_CONTROL_*` is for new ones; the unprefixed
//! ones (`IPHONE_UDID`, `SCREEN_W`, `BARK_KEY`…) and `ICTL_*` come from earlier versions.
//! System and other programs' variables (`HOME`, `PATH`, `XDG_*`, `CODEX_HOME`…) aren't listed.

/// What a variable is for, which says where it is documented
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The user's setting: on the configuration page (website/guide/configuration.md, and the English one)
    Setting,
    /// Where notifications go: on the notifications page
    Notify,
    /// Set by this program for a command it starts (`task run`, the control page's agent), read by
    /// `iphone-control` inside it
    Given,
    /// Read when building (`option_env!`): who publishes releases and their signing keys
    /// (docs/dev/release-updates.md)
    Build,
    /// For diagnostics and tests only
    Dev,
}

/// One variable: its name, what it is for, and whether `packaging/env.example` (the settings file's template)
/// lists it
#[derive(Debug, Clone, Copy)]
pub struct Var {
    pub name: &'static str,
    pub kind: Kind,
    pub in_settings_file: bool,
}

// the device and the daemon
pub const UDID: &str = "IPHONE_UDID";
pub const SCREEN_W: &str = "SCREEN_W";
pub const SCREEN_H: &str = "SCREEN_H";
pub const RESIGN_CHECK_HOURS: &str = "RESIGN_CHECK_HOURS";
pub const RESIGN_MIN_DAYS: &str = "RESIGN_MIN_DAYS";
pub const WIFI_HANDOFF_SECS: &str = "ICTL_WIFI_HANDOFF_SECS";
/// Who finds Wi-Fi phones: `auto` (the default: this daemon on Linux, usbmuxd on macOS), `self`, `usbmuxd`
pub const WIFI_DISCOVERY: &str = "ICTL_WIFI_DISCOVERY";
/// Seconds without a touch before the daemon closes the idle HID session (screen media stream); default 120, range 10..=3600
pub const HID_IDLE_SECS: &str = "IPHONE_CONTROL_HID_IDLE_SECS";
/// CoreDevice HID keepalive media mode on iOS 27+: `full` (default, audio + HEVC video) or `audio_only` (audio-only
/// keepalive when no viewer/recorder is attached; auto-upgrades to `full` when a viewer or `record` attaches and falls
/// back to `full` on non-primary foldable displays)
pub const MEDIA_MODE: &str = "IPHONE_CONTROL_MEDIA_MODE";
/// Per-request reply timeout (ms) for iOS 27+ native `remoteAXService` calls; default 4000, range 1000..=60000
pub const AX_TIMEOUT_MS: &str = "IPHONE_CONTROL_AX_TIMEOUT_MS";
/// `1` (or true/yes/on): under native control, a tap by text whose target the last read had is checked with two
/// requests (the target alone, the element on top at the tap point) instead of reading the screen again; off by default
pub const TAP_KNOWN: &str = "IPHONE_CONTROL_TAP_KNOWN";
/// `0` (or false/no/off): disable automatic human-confirmation prompts for sensitive payment/deletion/send targets
/// during AI tasks; enabled by default
pub const GUARD_SENSITIVE: &str = "IPHONE_CONTROL_GUARD_SENSITIVE";
/// Seconds to wait for human confirmation in an AI task before automatically denying the step (fail-closed);
/// default 120, `0` disables the timeout (wait indefinitely), positive values are clamped to `15..=3600`
pub const CONFIRM_TIMEOUT_SECS: &str = "IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS";
/// `0` (or false/no/off): disable the privacy guard (protected apps, screenshot privacy masking, OTP redaction, and
/// password/OTP input gating) for AI tasks and standalone MCP calls; enabled by default
pub const PRIVACY_GUARD: &str = "IPHONE_CONTROL_PRIVACY_GUARD";
/// `1` (or true/yes/on): enable `iphone_fill_secret` opaque secret handles (`env://ICTL_SECRET_<NAME>`);
/// disabled by default (fail-closed on unrecognized values)
pub const ALLOW_SECRET_HANDLES: &str = "IPHONE_CONTROL_ALLOW_SECRET_HANDLES";
/// Required prefix for host environment variables referenced by `iphone_fill_secret` handles (`env://ICTL_SECRET_<NAME>`).
/// Stripped from agent child processes spawned by `task run` and the web viewer, and redacted in `diagnose` bundles.
pub const SECRET_ENV_PREFIX: &str = "ICTL_SECRET_";
/// Comma-separated additional protected app bundle IDs or prefix patterns (`com.mybank.*`, case-insensitive)
pub const PROTECTED_APPS: &str = "IPHONE_CONTROL_PROTECTED_APPS";
/// Comma-separated exact bundle IDs exempted from the default/custom protected app list (wildcards `*` are refused)
pub const UNPROTECT_APPS: &str = "IPHONE_CONTROL_UNPROTECT_APPS";
/// `0` (or false/no/off): disable automatic incoming-call / active-call guard that blocks actions and pauses AI tasks
/// when `com.apple.InCallService` is frontmost or a top incoming-call banner is present; enabled by default
pub const CALL_GUARD: &str = "IPHONE_CONTROL_CALL_GUARD";
/// Top notification banner guard mode (`off`, `block`, or `dismiss`; default `block`): blocks or automatically swipes
/// away top push notification banners before coordinate/element actions in the top 30% of the screen
pub const BANNER_GUARD: &str = "IPHONE_CONTROL_BANNER_GUARD";
/// `us` or `de`: the hardware keyboard layout the active non-composing keyboard reads keys by. Under native control,
/// text whose characters all have a key there (excluding straight quotes) is typed as keys and read back, falling back
/// to a paste on composing keyboards or read-back mismatches; unset: all text is pasted
pub const TYPE_KEYS: &str = "IPHONE_CONTROL_TYPE_KEYS";
/// `1` (or true/yes/on): under iOS 27+ native control, unconditionally bypass pre-paste AX keyboard/focus checks,
/// `IPHONE_CONTROL_TYPE_KEYS`, and field readback on `type_text` / `replace_text`, sending blind HID clipboard paste
/// (or `Cmd+A` + Backspace/paste) with bounded SpringBoard "Allow Paste" polling; when no prompt is confirmed,
/// preserves the clipboard for 45 s, omits Return, and sets `Outcome::paste_prompt_unconfirmed`; off by default
pub const SKIP_KEYBOARD_CHECK: &str = "IPHONE_CONTROL_SKIP_KEYBOARD_CHECK";
/// `0` (or false/no/off): disable merging confirmation of middle passcode digits (`d2..d(len-1)`) during iOS 27+
/// native auto-unlock, reverting to digit-by-digit confirmation; enabled by default (WDA never merges)
pub const UNLOCK_MERGE_DIGITS: &str = "IPHONE_CONTROL_UNLOCK_MERGE_DIGITS";
pub const OFFLINE_ALERT_MIN: &str = "OFFLINE_ALERT_MIN";
pub const DATA_DIR: &str = "ICTL_DATA_DIR";
pub const SOCKET: &str = "ICTL_SOCKET";
pub const LOG: &str = "ICTL_LOG";
pub const ANISETTE_URL: &str = "ICTL_ANISETTE_URL";
/// Optional PEM file of custom CA certificate(s) trusted only when connecting to a self-hosted HTTPS/WSS anisette server
pub const ANISETTE_CA: &str = "ICTL_ANISETTE_CA";
pub const DDI_URL: &str = "ICTL_DDI_URL";
pub const DDI_DIR: &str = "ICTL_DDI_DIR";
pub const FFMPEG: &str = "ICTL_FFMPEG";
pub const WDA_UNSIGNED: &str = "ICTL_WDA_UNSIGNED";
/// How iOS 27 and later are driven: `auto` (the default: natively, without WDA), `native`, `wda`
pub const IOS_BACKEND: &str = "ICTL_IOS_BACKEND";
/// Which display native control screenshots and touches: `auto` (the default: the one in use, for a foldable
/// iPhone), a `displayId` or a unique ID
pub const DISPLAY: &str = "IPHONE_CONTROL_DISPLAY";
/// Read by `ictl_l10n` (below this crate), so its name is kept there
pub const LANG: &str = ictl_l10n::ENV;
pub const DEV_TOOLS: &str = "IPHONE_CONTROL_DEV_TOOLS";
/// Default progressive safety control mode for CLI `mcp` and `task run`: `drive` (default) | `dry_run` | `guide` | `read_only`
pub const MODE: &str = "IPHONE_CONTROL_MODE";

// notifications
pub const TG_BOT_TOKEN: &str = "TG_BOT_TOKEN";
pub const TG_CHAT_ID: &str = "TG_CHAT_ID";
pub const BARK_SERVER: &str = "BARK_SERVER";
pub const BARK_KEY: &str = "BARK_KEY";

// the control page
pub const VIEWER_PORT: &str = "IPHONE_CONTROL_VIEWER_PORT";
pub const VIEWER_LAN: &str = "IPHONE_CONTROL_VIEWER_LAN";
pub const VIEWER_LAN_HOSTS: &str = "IPHONE_CONTROL_VIEWER_LAN_HOSTS";
pub const VIEWER_MCP: &str = "IPHONE_CONTROL_VIEWER_MCP";
pub const VIEWER_TLS: &str = "IPHONE_CONTROL_VIEWER_TLS";
pub const VIEWER_TLS_CERT: &str = "IPHONE_CONTROL_VIEWER_TLS_CERT";
pub const VIEWER_TLS_KEY: &str = "IPHONE_CONTROL_VIEWER_TLS_KEY";
pub const VIEWER_CODEC: &str = "IPHONE_CONTROL_VIEWER_CODEC";
pub const VIEWER_QP: &str = "IPHONE_CONTROL_VIEWER_QP";
// its Codex tasks, which don't read the user's own Codex configuration
pub const CODEX_MODEL: &str = "IPHONE_CONTROL_CODEX_MODEL";
pub const CODEX_EFFORT: &str = "IPHONE_CONTROL_CODEX_EFFORT";
pub const CODEX_BASE_URL: &str = "IPHONE_CONTROL_CODEX_BASE_URL";
pub const CODEX_API_KEY: &str = "IPHONE_CONTROL_CODEX_API_KEY";

// instances (docs/dev/multi-instance-plan.md): which one a command, service or MCP server is for, and the id
// `instance add` gives it (in its registry file, `instances/<name>.env`)
pub const INSTANCE: &str = "IPHONE_CONTROL_INSTANCE";
pub const INSTANCE_ID: &str = "IPHONE_CONTROL_INSTANCE_ID";

// another machine's control page (`--url`)
pub const URL: &str = "IPHONE_CONTROL_URL";
pub const CA: &str = "IPHONE_CONTROL_CA";
pub const VIEWER_TOKEN: &str = "IPHONE_CONTROL_VIEWER_TOKEN";

// given to a task's command
pub const TASK_TOKEN: &str = "IPHONE_CONTROL_TASK_TOKEN";
pub const TASK_ID: &str = "IPHONE_CONTROL_TASK_ID";
pub const MCP_URL: &str = "IPHONE_CONTROL_MCP_URL";

// diagnostics (`cargo test … -- --ignored`)
pub const RECORDING: &str = "ICTL_RECORDING";
pub const QPS: &str = "ICTL_QPS";

const fn var(name: &'static str, kind: Kind, in_settings_file: bool) -> Var {
    Var { name, kind, in_settings_file }
}

/// All of them
pub const ALL: &[Var] = &[
    var(UDID, Kind::Setting, true),
    var(SCREEN_W, Kind::Setting, true),
    var(SCREEN_H, Kind::Setting, true),
    var(RESIGN_CHECK_HOURS, Kind::Setting, true),
    var(RESIGN_MIN_DAYS, Kind::Setting, true),
    var(WIFI_HANDOFF_SECS, Kind::Setting, false),
    var(WIFI_DISCOVERY, Kind::Setting, false),
    var(HID_IDLE_SECS, Kind::Setting, true),
    var(MEDIA_MODE, Kind::Setting, true),
    var(AX_TIMEOUT_MS, Kind::Setting, true),
    var(TAP_KNOWN, Kind::Setting, true),
    var(GUARD_SENSITIVE, Kind::Setting, true),
    var(CONFIRM_TIMEOUT_SECS, Kind::Setting, true),
    var(PRIVACY_GUARD, Kind::Setting, true),
    var(ALLOW_SECRET_HANDLES, Kind::Setting, true),
    var(PROTECTED_APPS, Kind::Setting, true),
    var(UNPROTECT_APPS, Kind::Setting, true),
    var(CALL_GUARD, Kind::Setting, true),
    var(BANNER_GUARD, Kind::Setting, true),
    var(TYPE_KEYS, Kind::Setting, true),
    var(SKIP_KEYBOARD_CHECK, Kind::Setting, true),
    var(UNLOCK_MERGE_DIGITS, Kind::Setting, true),
    var(OFFLINE_ALERT_MIN, Kind::Setting, true),
    var(DATA_DIR, Kind::Setting, true),
    var(SOCKET, Kind::Setting, true),
    var(LOG, Kind::Setting, true),
    var(ANISETTE_URL, Kind::Setting, true),
    var(ANISETTE_CA, Kind::Setting, true),
    var(DDI_URL, Kind::Setting, true),
    var(DDI_DIR, Kind::Setting, true),
    var(FFMPEG, Kind::Setting, false),
    var(WDA_UNSIGNED, Kind::Setting, true),
    var(IOS_BACKEND, Kind::Setting, true),
    var(DISPLAY, Kind::Setting, true),
    var(LANG, Kind::Setting, true),
    var(DEV_TOOLS, Kind::Setting, true),
    var(MODE, Kind::Setting, true),
    var(TG_BOT_TOKEN, Kind::Notify, true),
    var(TG_CHAT_ID, Kind::Notify, true),
    var(BARK_SERVER, Kind::Notify, true),
    var(BARK_KEY, Kind::Notify, true),
    var(VIEWER_PORT, Kind::Setting, true),
    var(VIEWER_LAN, Kind::Setting, true),
    var(VIEWER_LAN_HOSTS, Kind::Setting, true),
    var(VIEWER_MCP, Kind::Setting, true),
    var(VIEWER_TLS, Kind::Setting, true),
    var(VIEWER_TLS_CERT, Kind::Setting, true),
    var(VIEWER_TLS_KEY, Kind::Setting, true),
    var(VIEWER_CODEC, Kind::Setting, true),
    var(VIEWER_QP, Kind::Setting, true),
    var(CODEX_MODEL, Kind::Setting, true),
    var(CODEX_EFFORT, Kind::Setting, true),
    var(CODEX_BASE_URL, Kind::Setting, true),
    var(CODEX_API_KEY, Kind::Setting, true),
    var(INSTANCE, Kind::Setting, false),
    var(INSTANCE_ID, Kind::Given, false),
    var(URL, Kind::Setting, false),
    var(CA, Kind::Setting, false),
    var(VIEWER_TOKEN, Kind::Setting, false),
    var(TASK_TOKEN, Kind::Given, false),
    var(TASK_ID, Kind::Given, false),
    var(MCP_URL, Kind::Given, false),
    var("ICTL_UPDATE_PUBLISHER", Kind::Build, false),
    var("ICTL_UPDATE_PUBLIC_KEYS", Kind::Build, false),
    var("ICTL_UPDATE_TAP", Kind::Build, false),
    var(RECORDING, Kind::Dev, false),
    var(QPS, Kind::Dev, false),
];

/// A removed environment variable kept here only so the daemon and `doctor` can gently remind users who still have a
/// non-empty value set in `~/.config/iphone-control/env` or their shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemovedVar {
    pub name: &'static str,
    pub reason_zh: &'static str,
    pub reason_en: &'static str,
}

impl RemovedVar {
    /// Human-readable reason in the current request/thread language (`ictl_l10n::lang()`).
    pub fn reason(&self) -> &'static str {
        if ictl_l10n::is_en() { self.reason_en } else { self.reason_zh }
    }
}

/// Environment variables removed in earlier releases: non-empty values trigger a gentle notice in daemon startup logs
/// and `doctor` instead of failing or being silently ignored.
pub const REMOVED: &[RemovedVar] = &[
    RemovedVar {
        name: "ICTL_WDA_DETACHED",
        reason_zh: "WDA 现已固定在后台启动，该项不再起作用",
        reason_en: "WDA now always launches in the background; this setting no longer has any effect",
    },
    RemovedVar {
        name: "ICTL_MANAGE_USBMUXD",
        reason_zh: "现已固定使用系统的 usbmuxd 服务，该项不再起作用",
        reason_en: "the system usbmuxd service is now always used; this setting no longer has any effect",
    },
    RemovedVar {
        name: "ICTL_USBMUXD_BIN",
        reason_zh: "现已固定使用系统的 usbmuxd 服务，该项不再起作用",
        reason_en: "the system usbmuxd service is now always used; this setting no longer has any effect",
    },
    RemovedVar {
        name: "ICTL_AGENT_GATE",
        reason_zh: "已由任务口令机制（IPHONE_CONTROL_TASK_TOKEN）取代，该项不再起作用",
        reason_en: "replaced by the task token mechanism (IPHONE_CONTROL_TASK_TOKEN); this setting no longer has any effect",
    },
    RemovedVar {
        name: "ICTL_AGENT_TOKEN",
        reason_zh: "已由 IPHONE_CONTROL_TASK_TOKEN 取代，该项不再起作用",
        reason_en: "replaced by IPHONE_CONTROL_TASK_TOKEN; this setting no longer has any effect",
    },
];

/// A variable's value, trimmed; `None` when it isn't set or is empty
pub fn get(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Returns `true` when `key` starts with [`SECRET_ENV_PREFIX`] (`ICTL_SECRET_`, ASCII case-insensitive).
/// Used to strip host secret variables from agent child processes and redact them in `diagnose` bundles.
pub fn is_secret_env_key(key: &str) -> bool {
    key.len() >= SECRET_ENV_PREFIX.len()
        && key.as_bytes()[..SECRET_ENV_PREFIX.len()].eq_ignore_ascii_case(SECRET_ENV_PREFIX.as_bytes())
}

/// Removed variables currently set to a non-empty value in this process's environment.
pub fn active_removed() -> Vec<&'static RemovedVar> {
    active_removed_with(get)
}

/// Removed variables that are non-empty under `lookup` (for tests and inspecting parsed env files without mutating
/// the process environment).
pub fn active_removed_with(mut lookup: impl FnMut(&str) -> Option<String>) -> Vec<&'static RemovedVar> {
    REMOVED.iter().filter(|v| lookup(v.name).is_some_and(|s| !s.trim().is_empty())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn read(rel: &str) -> String {
        std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn known() -> BTreeSet<&'static str> {
        ALL.iter().map(|v| v.name).collect()
    }

    /// Every name a text mentions that looks like one of ours (`IPHONE_CONTROL_…`, `ICTL_…` and the earlier
    /// unprefixed ones)
    fn mentioned(text: &str) -> BTreeSet<String> {
        let unprefixed: BTreeSet<&str> = ALL
            .iter()
            .map(|v| v.name)
            .filter(|n| !n.starts_with("IPHONE_CONTROL_") && !n.starts_with("ICTL_"))
            .collect();
        let mut out = BTreeSet::new();
        for word in text.split(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')) {
            let word = word.trim_matches('_');
            if ((word.starts_with("IPHONE_CONTROL_") || word.starts_with("ICTL_")) && !word.ends_with('_'))
                || unprefixed.contains(word)
            {
                out.insert(word.to_owned());
            }
        }
        out
    }

    #[test]
    fn each_name_once() {
        assert_eq!(known().len(), ALL.len());
    }

    #[test]
    fn removed_env_vars_are_reported_when_non_empty_and_disjoint_from_all() {
        let active = known();
        let mut seen = BTreeSet::new();
        for v in REMOVED {
            assert!(seen.insert(v.name), "duplicate removed env var {}", v.name);
            assert!(!active.contains(v.name), "removed env var {} must not also be in env::ALL", v.name);
            assert!(!v.reason_zh.trim().is_empty() && !v.reason_en.trim().is_empty(), "empty reason for {}", v.name);
        }
        let hit = active_removed_with(|name| match name {
            "ICTL_WDA_DETACHED" => Some("0".into()),
            "ICTL_MANAGE_USBMUXD" => Some("   ".into()),
            "ICTL_USBMUXD_BIN" => Some(String::new()),
            "ICTL_AGENT_TOKEN" => Some("legacy".into()),
            _ => None,
        });
        let names: Vec<&str> = hit.iter().map(|v| v.name).collect();
        assert_eq!(names, vec!["ICTL_WDA_DETACHED", "ICTL_AGENT_TOKEN"]);
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert_eq!(hit[0].reason(), hit[0].reason_zh);
        });
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            assert_eq!(hit[0].reason(), hit[0].reason_en);
        });
    }

    /// The pages describe what there is, and nothing that isn't there any more
    #[test]
    fn the_documentation_matches_the_list() {
        let check = |page: &str, kinds: &[Kind]| {
            let text = read(page);
            let on_page = mentioned(&text);
            for v in ALL.iter().filter(|v| kinds.contains(&v.kind)) {
                assert!(on_page.contains(v.name), "{page} doesn't mention {}", v.name);
            }
            on_page
        };
        for page in ["website/guide/configuration.md", "website/en/guide/configuration.md"] {
            let on_page = check(page, &[Kind::Setting]);
            // a mention of the task's variables, given to `task run`'s command, is fine on this page too;
            // user-defined `ICTL_SECRET_<NAME>` tokens are dynamic secret handle names, not fixed entries in `ALL`
            for name in on_page {
                if name == "ICTL_SECRET" || name.starts_with(SECRET_ENV_PREFIX) {
                    continue;
                }
                assert!(known().contains(name.as_str()), "{page} mentions {name}, which isn't in env::ALL");
            }
        }
        for page in ["website/guide/notifications.md", "website/en/guide/notifications.md"] {
            check(page, &[Kind::Notify]);
        }
        check("docs/dev/release-updates.md", &[Kind::Build]);
        let template = read("packaging/env.example");
        let in_template = mentioned(&template);
        for v in ALL {
            assert_eq!(in_template.contains(v.name), v.in_settings_file, "packaging/env.example and {}", v.name);
        }
    }

    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// The code reads them through the names here (`env::VIEWER_PORT`), so this list is all there is: a name in a
    /// string elsewhere fails this. Build-time ones (`option_env!` takes only a literal) and the test harnesses'
    /// own (`ICTL_TEST_…`, integration tests) are the exceptions
    #[test]
    fn the_code_uses_the_names_from_here() {
        let mut files = Vec::new();
        for dir in ["crates", "apps"] {
            sources(&root().join(dir), &mut files);
        }
        let this = Path::new(file!()).file_name().unwrap();
        let mut found = Vec::new();
        for f in files {
            let rel = f.strip_prefix(root()).unwrap().display().to_string().replace('\\', "/");
            // ictl-l10n is below this crate: it keeps the language's name itself, and LANG is that one
            if f.file_name() == Some(this) && rel.contains("ictl-protocol")
                || rel.contains("/tests/")
                || rel.contains("ictl-l10n")
            {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            for (n, l) in text.lines().enumerate() {
                if l.contains("option_env!") || l.trim_start().starts_with("//") {
                    continue;
                }
                for quoted in l.split('"').skip(1).step_by(2) {
                    let ours = known().contains(quoted)
                        || (quoted.starts_with("IPHONE_CONTROL_") || quoted.starts_with("ICTL_"))
                            && quoted.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                            && !quoted.starts_with("ICTL_TEST_");
                    if ours {
                        found.push(format!("{rel}:{}: \"{quoted}\"", n + 1));
                    }
                }
            }
        }
        assert!(found.is_empty(), "use the names in ictl_protocol::env instead:\n{}", found.join("\n"));
    }
}
