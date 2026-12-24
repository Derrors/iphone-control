//! App 列表解析和按名字查 Bundle ID。纯函数，不访问设备。

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub name: String,
    pub bundle_id: String,
    /// CFBundleExecutable: the process name the app runs as (for filtering its logs)
    pub executable: String,
    /// Where the app is installed (`Path`, e.g. `/Applications/Preferences.app`): a running process's executable is
    /// inside it, which tells which app a process is (see [`bundle_of_process`])
    pub path: String,
    /// The link schemes it opens (`CFBundleURLTypes`), lowercase
    pub schemes: Vec<String>,
    /// True when `SBAppTags` contains `"hidden"` (background system UI services such as `com.apple.PDUIApp`,
    /// `com.apple.HealthPrivacyService`, or auxiliary settings helpers). Filtered out of user-facing lists and
    /// display-name resolution, but kept for process-to-bundle lookup ([`bundle_of_process`]).
    pub hidden: bool,
}

fn parse_app_dict(fallback_bid: Option<&str>, d: &plist::Dictionary) -> Option<AppInfo> {
    let bundle_id = d
        .get("CFBundleIdentifier")
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .or(fallback_bid)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let hidden = d
        .get("SBAppTags")
        .and_then(|t| t.as_array())
        .is_some_and(|tags| tags.iter().any(|t| t.as_string() == Some("hidden")));
    let name = ["CFBundleDisplayName", "CFBundleName"]
        .iter()
        .find_map(|k| d.get(k).and_then(|v| v.as_string()).filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_owned();
    let executable = d.get("CFBundleExecutable").and_then(|v| v.as_string()).unwrap_or_default().to_owned();
    let path = d.get("Path").and_then(|v| v.as_string()).unwrap_or_default().to_owned();
    let schemes = d
        .get("CFBundleURLTypes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_dictionary()?.get("CFBundleURLSchemes")?.as_array())
        .flatten()
        .filter_map(|s| s.as_string().map(str::to_ascii_lowercase))
        .collect();
    Some(AppInfo { name, bundle_id, executable, path, schemes, hidden })
}

/// 解析 installation_proxy `Lookup` 的结果，按名字排序；保留带 `hidden` 标签的系统服务供 [`bundle_of_process`] 反查，
/// 展示与名称解析须使用 [`visible_apps`] / [`resolve`]。
pub fn parse_apps(lookup: HashMap<String, plist::Value>) -> Vec<AppInfo> {
    let mut out: Vec<AppInfo> =
        lookup.into_iter().filter_map(|(bid, info)| parse_app_dict(Some(&bid), info.as_dictionary()?)).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.bundle_id.cmp(&b.bundle_id)));
    out
}

/// 解析 installation_proxy `Browse`（配合 `ReturnAttributes`）返回的应用字典列表，按名字排序；缺失字段一律安全默认。
pub fn parse_apps_list(entries: Vec<plist::Value>) -> Vec<AppInfo> {
    let mut out: Vec<AppInfo> =
        entries.into_iter().filter_map(|info| parse_app_dict(None, info.as_dictionary()?)).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.bundle_id.cmp(&b.bundle_id)));
    out
}

/// User-visible apps only (`!a.hidden`), excluding background services tagged with `SBAppTags: ["hidden"]`.
pub fn visible_apps<'a>(apps: impl IntoIterator<Item = &'a AppInfo>) -> impl Iterator<Item = &'a AppInfo> {
    apps.into_iter().filter(|a| !a.hidden)
}

/// SpringBoard's executable (the home screen, the lock screen); not in the installed apps
pub const SPRINGBOARD_EXECUTABLE: &str = "/System/Library/CoreServices/SpringBoard.app/SpringBoard";

/// The bundle ID of the app whose process runs `executable` (a process's executable URL or path, as CoreDevice's
/// process list gives it), from where the apps are installed. SpringBoard is `com.apple.springboard`
pub fn bundle_of_process<'a>(executable: &str, apps: impl IntoIterator<Item = &'a AppInfo>) -> Option<String> {
    // /var is a link to /private/var: compare without it
    fn norm(p: &str) -> &str {
        p.strip_prefix("/private").unwrap_or(p)
    }
    let exe = executable.strip_prefix("file://").unwrap_or(executable);
    if norm(exe) == norm(SPRINGBOARD_EXECUTABLE) {
        return Some("com.apple.springboard".into());
    }
    apps.into_iter()
        .filter(|a| !a.path.is_empty())
        .find(|a| norm(exe).strip_prefix(norm(a.path.trim_end_matches('/'))).is_some_and(|rest| rest.starts_with('/')))
        .map(|a| a.bundle_id.clone())
}

/// The app that opens `url`: Safari for web pages, otherwise the first visible app of `apps` (pass the user's apps
/// first) that declares its scheme. None for a link no app opens, or one without a scheme
pub fn app_for_url<'a>(url: &str, apps: impl IntoIterator<Item = &'a AppInfo>) -> Option<String> {
    let scheme = url.split_once(':')?.0.to_ascii_lowercase();
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    if scheme == "http" || scheme == "https" {
        return Some("com.apple.mobilesafari".into());
    }
    apps.into_iter().filter(|a| !a.hidden).find(|a| a.schemes.contains(&scheme)).map(|a| a.bundle_id.clone())
}

/// 看起来就是 Bundle ID（带点、不带空格），不用查列表
pub fn looks_like_bundle_id(app: &str) -> bool {
    app.contains('.') && !app.contains(' ')
}

/// Canonical Apple system app bundle IDs mapped to common English, Simplified Chinese, and Traditional Chinese
/// display names and synonyms (checked after exact display-name matches and before substring fallback).
const SYSTEM_APP_ALIASES: &[(&str, &[&str])] = &[
    ("com.apple.mobileslideshow", &["photos", "photo", "照片", "相册", "相冊", "图库", "圖庫"]),
    ("com.apple.Preferences", &["settings", "setting", "设置", "設置", "设定", "設定"]),
    ("com.apple.camera", &["camera", "相机", "相機"]),
    ("com.apple.MobileSMS", &["messages", "message", "sms", "imessage", "信息", "短信", "訊息"]),
    ("com.apple.mobilephone", &["phone", "电话", "電話"]),
    ("com.apple.mobilesafari", &["safari", "浏览器", "瀏覽器"]),
    ("com.apple.mobilenotes", &["notes", "note", "备忘录", "備忘錄"]),
    ("com.apple.mobilemail", &["mail", "邮件", "郵件"]),
    ("com.apple.mobilecal", &["calendar", "日历", "日曆"]),
    ("com.apple.reminders", &["reminders", "reminder", "提醒事项", "提醒事項"]),
    ("com.apple.mobiletimer", &["clock", "时钟", "時鐘", "闹钟", "鬧鐘"]),
    ("com.apple.weather", &["weather", "天气", "天氣"]),
    ("com.apple.Maps", &["maps", "map", "地图", "地圖"]),
    ("com.apple.AppStore", &["app store", "appstore", "应用商店", "應用商店"]),
    ("com.apple.calculator", &["calculator", "计算器", "計算機"]),
    ("com.apple.MobileAddressBook", &["contacts", "contact", "通讯录", "通訊錄", "联络人", "聯絡人"]),
    ("com.apple.DocumentsApp", &["files", "file", "文件", "檔案"]),
    ("com.apple.Music", &["music", "音乐", "音樂"]),
    ("com.apple.Health", &["health", "健康"]),
    ("com.apple.Passbook", &["wallet", "钱包", "錢包"]),
    ("com.apple.shortcuts", &["shortcuts", "shortcut", "快捷指令"]),
    ("com.apple.VoiceMemos", &["voice memos", "语音备忘录", "語音備忘錄"]),
    ("com.apple.facetime", &["facetime"]),
    ("com.apple.findmy", &["find my", "查找", "尋找"]),
    ("com.apple.Translate", &["translate", "翻译", "翻譯"]),
    ("com.apple.compass", &["compass", "指南针", "指南針"]),
    ("com.apple.stocks", &["stocks", "股市"]),
    ("com.apple.iBooks", &["books", "图书", "圖書"]),
    ("com.apple.podcasts", &["podcasts", "播客"]),
    ("com.apple.Home", &["home", "家庭"]),
    ("com.apple.tv", &["tv", "apple tv"]),
    ("com.apple.Passwords", &["passwords", "密码", "密碼"]),
];

fn system_alias_bundle_id(app: &str) -> Option<&'static str> {
    let key = app.trim().to_lowercase();
    if key.is_empty() {
        return None;
    }
    SYSTEM_APP_ALIASES.iter().find(|(_, aliases)| aliases.iter().any(|a| *a == key)).map(|(bid, _)| *bid)
}

/// 在按优先级排列的 App 列表里，先找名字完全相同的，再按常见系统 App 的中英文别名精确匹配（确认目标在列表中存在且非 `hidden`），
/// 最后再找包含该文字的（不区分大小写）；始终忽略带 `hidden` 标记的系统服务。
pub fn resolve<'a>(app: &str, lists: impl IntoIterator<Item = &'a [AppInfo]> + Clone) -> Option<String> {
    for apps in lists.clone() {
        if let Some(a) = apps.iter().find(|a| !a.hidden && a.name == app) {
            return Some(a.bundle_id.clone());
        }
    }
    if let Some(candidate_bid) = system_alias_bundle_id(app) {
        for apps in lists.clone() {
            if let Some(a) = apps.iter().find(|a| !a.hidden && a.bundle_id.eq_ignore_ascii_case(candidate_bid)) {
                return Some(a.bundle_id.clone());
            }
        }
    }
    let needle = app.to_lowercase();
    for apps in lists {
        if let Some(a) = apps.iter().find(|a| !a.hidden && a.name.to_lowercase().contains(&needle)) {
            return Some(a.bundle_id.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::{Dictionary, Value};

    fn app(name_key: &str, name: &str, bid: &str, hidden: bool) -> (String, Value) {
        let mut d = Dictionary::new();
        d.insert(name_key.into(), Value::String(name.into()));
        d.insert("CFBundleIdentifier".into(), Value::String(bid.into()));
        if hidden {
            d.insert("SBAppTags".into(), Value::Array(vec![Value::String("hidden".into())]));
        }
        (bid.to_owned(), Value::Dictionary(d))
    }

    fn system() -> Vec<AppInfo> {
        parse_apps(HashMap::from([
            app("CFBundleDisplayName", "设置", "com.apple.NewDeviceSetupUIService", true),
            app("CFBundleDisplayName", "设置", "com.apple.Preferences", false),
            app("CFBundleDisplayName", "设置", "com.apple.CarPlaySettings", true),
            app("CFBundleName", "时钟", "com.apple.mobiletimer", false),
            app("CFBundleDisplayName", "Safari浏览器", "com.apple.mobilesafari", false),
        ]))
    }

    fn user() -> Vec<AppInfo> {
        parse_apps(HashMap::from([
            app("CFBundleDisplayName", "开心消消乐", "com.example.game", false),
            app("CFBundleDisplayName", "设置助手", "com.example.settingshelper", false),
        ]))
    }

    #[test]
    fn hidden_system_services_are_skipped_in_display_and_resolve_but_kept_for_process_lookup() {
        let mut pdui = Dictionary::new();
        pdui.insert("CFBundleIdentifier".into(), Value::String("com.apple.PDUIApp".into()));
        pdui.insert("CFBundleDisplayName".into(), Value::String("PDUIApp".into()));
        pdui.insert("CFBundleExecutable".into(), Value::String("PDUIApp".into()));
        pdui.insert("Path".into(), Value::String("/Applications/PDUIApp.app".into()));
        pdui.insert("SBAppTags".into(), Value::Array(vec![Value::String("hidden".into())]));

        let mut raw = HashMap::from([
            app("CFBundleDisplayName", "设置", "com.apple.NewDeviceSetupUIService", true),
            app("CFBundleDisplayName", "设置", "com.apple.Preferences", false),
            app("CFBundleDisplayName", "设置", "com.apple.CarPlaySettings", true),
        ]);
        raw.insert("com.apple.PDUIApp".into(), Value::Dictionary(pdui));
        let s = parse_apps(raw);

        // Display filtering (`visible_apps`) and `resolve` exclude all `hidden: true` entries.
        let vis: Vec<&AppInfo> = visible_apps(&s).collect();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].bundle_id, "com.apple.Preferences");
        assert!(vis.iter().all(|a| !a.hidden && a.bundle_id != "com.apple.PDUIApp"));
        assert_eq!(resolve("设置", [&s[..]]).as_deref(), Some("com.apple.Preferences"));
        assert_eq!(resolve("PDUIApp", [&s[..]]), None);

        // Process lookup (`bundle_of_process`) keeps `hidden: true` entries so PDUIApp resolves without cache misses.
        assert_eq!(
            bundle_of_process("file:///Applications/PDUIApp.app/PDUIApp", &s).as_deref(),
            Some("com.apple.PDUIApp")
        );
    }

    #[test]
    fn parse_apps_list_handles_sparse_browse_attributes_without_panicking() {
        // Real `Browse` + `ReturnAttributes` omits keys an app doesn't declare (e.g. no SBAppTags, no URLTypes,
        // no DisplayName, or missing optional fields).
        let mut minimal = Dictionary::new();
        minimal.insert("CFBundleIdentifier".into(), Value::String("com.example.minimal".into()));

        let mut pdui = Dictionary::new();
        pdui.insert("CFBundleIdentifier".into(), Value::String("com.apple.PDUIApp".into()));
        pdui.insert("CFBundleName".into(), Value::String("PDUIApp".into()));
        pdui.insert("Path".into(), Value::String("/Applications/PDUIApp.app".into()));
        pdui.insert("SBAppTags".into(), Value::Array(vec![Value::String("hidden".into())]));

        let mut no_id = Dictionary::new();
        no_id.insert("CFBundleDisplayName".into(), Value::String("Broken".into()));

        let parsed = parse_apps_list(vec![
            Value::Dictionary(minimal),
            Value::Dictionary(pdui),
            Value::Dictionary(no_id),
            Value::String("not-a-dict".into()),
        ]);
        assert_eq!(parsed.len(), 2);
        let min_app = parsed.iter().find(|a| a.bundle_id == "com.example.minimal").unwrap();
        assert!(!min_app.hidden);
        assert!(min_app.name.is_empty() && min_app.executable.is_empty() && min_app.path.is_empty());
        assert!(min_app.schemes.is_empty());

        let pdui_app = parsed.iter().find(|a| a.bundle_id == "com.apple.PDUIApp").unwrap();
        assert!(pdui_app.hidden);
        assert_eq!(pdui_app.name, "PDUIApp");
        assert_eq!(
            bundle_of_process("file:///Applications/PDUIApp.app/PDUIApp", &parsed).as_deref(),
            Some("com.apple.PDUIApp")
        );
    }

    #[test]
    fn bundle_name_is_used_when_display_name_missing() {
        assert!(system().iter().any(|a| a.name == "时钟" && a.bundle_id == "com.apple.mobiletimer"));
    }

    #[test]
    fn empty_lookup() {
        assert!(parse_apps(HashMap::new()).is_empty());
    }

    #[test]
    fn exact_name_in_system_beats_substring_in_user() {
        let (u, s) = (user(), system());
        assert_eq!(resolve("设置", [&u[..], &s[..]]).as_deref(), Some("com.apple.Preferences"));
    }

    #[test]
    fn user_exact_match_wins() {
        let (u, s) = (user(), system());
        assert_eq!(resolve("开心消消乐", [&u[..], &s[..]]).as_deref(), Some("com.example.game"));
    }

    #[test]
    fn substring_match_is_case_insensitive() {
        let (u, s) = (user(), system());
        assert_eq!(resolve("safari", [&u[..], &s[..]]).as_deref(), Some("com.apple.mobilesafari"));
        assert_eq!(resolve("消消", [&u[..], &s[..]]).as_deref(), Some("com.example.game"));
    }

    #[test]
    fn bundle_id_detection_and_unknown() {
        assert!(looks_like_bundle_id("com.apple.Preferences"));
        assert!(!looks_like_bundle_id("Safari 浏览器"));
        let (u, s) = (user(), system());
        assert_eq!(resolve("不存在的 App", [&u[..], &s[..]]), None);
    }

    #[test]
    fn a_process_is_named_by_the_app_it_runs_in() {
        let app = |b: &str, p: &str, hidden: bool| AppInfo {
            name: String::new(),
            bundle_id: b.into(),
            executable: String::new(),
            path: p.into(),
            schemes: Vec::new(),
            hidden,
        };
        let apps = [
            app("com.apple.Preferences", "/Applications/Preferences.app", false),
            app("com.tencent.xin", "/private/var/containers/Bundle/Application/AB-12/WeChat.app", false),
            app("com.example.pref", "/Applications/Preferences.appx", false),
            app("com.apple.PDUIApp", "/Applications/PDUIApp.app", true),
        ];
        let of = |exe: &str| bundle_of_process(exe, &apps);
        assert_eq!(of("file:///Applications/Preferences.app/Preferences").as_deref(), Some("com.apple.Preferences"));
        assert_eq!(
            of("file:///var/containers/Bundle/Application/AB-12/WeChat.app/WeChat").as_deref(),
            Some("com.tencent.xin")
        );
        assert_eq!(of("file:///Applications/PDUIApp.app/PDUIApp").as_deref(), Some("com.apple.PDUIApp"));
        assert_eq!(
            of("file:///System/Library/CoreServices/SpringBoard.app/SpringBoard").as_deref(),
            Some("com.apple.springboard")
        );
        assert_eq!(of("file:///usr/libexec/backboardd"), None);
    }

    #[test]
    fn a_link_opens_in_the_app_of_its_scheme() {
        let app = |b: &str, schemes: &[&str], hidden: bool| AppInfo {
            name: String::new(),
            bundle_id: b.into(),
            executable: String::new(),
            path: String::new(),
            schemes: schemes.iter().map(|s| s.to_string()).collect(),
            hidden,
        };
        let apps = [
            app("com.apple.HiddenUrlService", &["weixin"], true),
            app("com.tencent.xin", &["weixin", "wechat"], false),
            app("com.apple.Maps", &["maps"], false),
        ];
        assert_eq!(app_for_url("https://example.com", &apps).as_deref(), Some("com.apple.mobilesafari"));
        assert_eq!(app_for_url("WeiXin://dl/chat", &apps).as_deref(), Some("com.tencent.xin"));
        assert_eq!(app_for_url("maps:?q=x", &apps).as_deref(), Some("com.apple.Maps"));
        assert_eq!(app_for_url("nothing://x", &apps), None);
        assert_eq!(app_for_url("no scheme", &apps), None);
    }

    #[test]
    fn system_app_aliases_fallback_across_languages() {
        let zh_system = parse_apps(HashMap::from([
            app("CFBundleDisplayName", "照片", "com.apple.mobileslideshow", false),
            app("CFBundleDisplayName", "设置", "com.apple.Preferences", false),
            app("CFBundleDisplayName", "相机", "com.apple.camera", false),
            app("CFBundleDisplayName", "备忘录", "com.apple.mobilenotes", true),
        ]));
        let en_system = parse_apps(HashMap::from([
            app("CFBundleDisplayName", "Photos", "com.apple.mobileslideshow", false),
            app("CFBundleDisplayName", "Settings", "com.apple.Preferences", false),
        ]));
        let u = parse_apps(HashMap::from([app("CFBundleDisplayName", "Photos", "com.example.myphotos", false)]));

        // Chinese-locale system apps resolved via English names and Chinese synonyms.
        assert_eq!(resolve("Photos", [&zh_system[..]]).as_deref(), Some("com.apple.mobileslideshow"));
        assert_eq!(resolve("photos", [&zh_system[..]]).as_deref(), Some("com.apple.mobileslideshow"));
        assert_eq!(resolve("相册", [&zh_system[..]]).as_deref(), Some("com.apple.mobileslideshow"));
        assert_eq!(resolve("Settings", [&zh_system[..]]).as_deref(), Some("com.apple.Preferences"));
        assert_eq!(resolve("  camera ", [&zh_system[..]]).as_deref(), Some("com.apple.camera"));

        // English-locale system apps resolved via Chinese names.
        assert_eq!(resolve("照片", [&en_system[..]]).as_deref(), Some("com.apple.mobileslideshow"));
        assert_eq!(resolve("设置", [&en_system[..]]).as_deref(), Some("com.apple.Preferences"));

        // Exact user app match still beats system alias.
        assert_eq!(resolve("Photos", [&u[..], &zh_system[..]]).as_deref(), Some("com.example.myphotos"));

        // Uninstalled or hidden system apps never resolve through aliases.
        assert_eq!(resolve("Calculator", [&zh_system[..]]), None);
        assert_eq!(resolve("Notes", [&zh_system[..]]), None);
        // Aliases are exact only, never substring matched.
        assert_eq!(resolve("pho", [&zh_system[..]]), None);

        // Exact system alias beats third-party fuzzy substring match, while exact user name still wins.
        let third_party =
            parse_apps(HashMap::from([app("CFBundleDisplayName", "Google Photos", "com.google.photos", false)]));
        assert_eq!(resolve("Photos", [&third_party[..], &zh_system[..]]).as_deref(), Some("com.apple.mobileslideshow"));
        assert_eq!(resolve("Google Photos", [&third_party[..], &zh_system[..]]).as_deref(), Some("com.google.photos"));
    }
}
