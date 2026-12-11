//! Web Inspector tools (part of the developer tools): list inspectable pages and WebViews, evaluate JavaScript.
//!
//! One Web Inspector connection is kept and reused across requests. Opening a new one shortly after the last one
//! closed takes about 8 seconds, and after a few connect/disconnect rounds the phone stopped reporting Safari to new
//! connections until Safari was restarted (iPhone 15 Pro Max, iOS 27.0.1); on a kept connection listing and
//! evaluating take a few milliseconds. The connection is closed after [`WEB_IDLE`] without a request, when the
//! daemon controls another device or none, and after an error (the next request opens a new one).
//!
//! Web requests take their own lock, and the daemon lock only to look up the device, so a slow page doesn't hold up
//! taps and screenshots.

use std::time::{Duration, Instant};

use ictl_webinspector::{App, Eval, Page, WebInspector};

use ictl_device::Device;

use crate::core::Daemon;

/// A kept connection is closed after this long without a request
const WEB_IDLE: Duration = Duration::from_secs(5 * 60);

/// A scoped task's `WebEval`: the app that shows the page must be in its scope. `approved`: the app the user just
/// allowed (an unknown app, `""`, never joins the scope)
pub(crate) struct Scope<'a> {
    pub task: &'a ictl_tasks::Task,
    pub approved: Option<&'a str>,
}

/// Why a page wasn't evaluated: it failed; the user is to be asked about the page's app (without the Web Inspector
/// held, then again from the start); or, asked already, the page's app is another one now (a whole answer)
pub(crate) enum EvalError {
    Failed(crate::error::Error),
    Ask(String),
    Refused(crate::protocol::Response),
}

impl<E: Into<crate::error::Error>> From<E> for EvalError {
    fn from(e: E) -> Self {
        Self::Failed(e.into())
    }
}

/// The kept Web Inspector connection, for one device
pub(crate) struct WebConn {
    device: Device,
    w: WebInspector,
    used: Instant,
}

/// How long applications get to report their pages
const LISTING_WAIT: Duration = Duration::from_secs(3);
const MAX_RESULT_CHARS: usize = 50_000;

impl Daemon {
    /// `slot` is [`Daemon::web`], already locked by the caller (see `Daemon::handle`)
    pub(crate) async fn web_targets(
        &self,
        slot: &mut Option<WebConn>,
        device: &Device,
    ) -> crate::error::Result<String> {
        let (apps, pages) = web_pages(slot, device).await?;
        if pages.is_empty() {
            return Ok(ictl_l10n::tr!(
                "没有可检查的页面。需要:设置 → Safari → 高级 → 网页检查器 打开;App 里的 WebView 要是调试构建或设了 isInspectable;页面所在的 App 在前台(刚打开的 App 等几秒再试)",
                "No inspectable pages. Needed: Settings → Safari → Advanced → Web Inspector on; WebViews in apps must be debug builds or have isInspectable set; the app showing the page is in the foreground (wait a few seconds after opening it)"
            )
            .into());
        }
        let mut out = ictl_l10n::tr!(
            "可检查的页面(id 用于 iphone_web_eval 的 target):",
            "Inspectable pages (pass the id as target to iphone_web_eval):"
        )
        .to_owned();
        for p in &pages {
            out.push('\n');
            out += &target_line(p, &apps);
        }
        Ok(out)
    }

    pub(crate) async fn web_eval(
        &self,
        slot: &mut Option<WebConn>,
        device: &Device,
        target: &str,
        expression: &str,
        timeout: Duration,
        scope: Option<Scope<'_>>,
    ) -> Result<String, EvalError> {
        #[cfg(test)]
        {
            let hook = self.test_web_eval.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(hook) = hook {
                return hook(target, expression, scope.as_ref().and_then(|s| s.approved));
            }
        }
        let (apps, pages) = web_pages(slot, device).await?;
        let page = pick(&pages, target).map_err(|e| match e {
            Pick::None => ictl_l10n::trf!(
                "没有和「{target}」对应的页面,用 iphone_web_targets 查看",
                "No page matches “{target}”; see iphone_web_targets"
            ),
            Pick::Several(c) => ictl_l10n::trf!(
                "「{target}」对应多个页面,用 id 指定其中一个:\n{}",
                "“{target}” matches several pages; pass one id:\n{}",
                c.iter().map(|p| target_line(p, &apps)).collect::<Vec<_>>().join("\n")
            ),
        })?;
        // a task limited to some apps: the app that shows the page, which needn't be the one in front
        if let Some(s) = scope {
            page_in_scope(&s, host_bundle(page, &apps))?;
        }
        let conn = slot.as_mut().ok_or(crate::error::Error::from("Web Inspector"))?;
        conn.used = Instant::now();
        // not retried on a new connection: the script may already have run
        let r = match conn.w.evaluate(page, expression, timeout).await {
            // the value came, but closing the session couldn't be written: the next request gets a new connection
            Ok(r) if conn.w.is_broken() => {
                *slot = None;
                r
            }
            Ok(r) => r,
            Err(e) => {
                if breaks_connection(&e) || conn.w.is_broken() {
                    *slot = None;
                }
                return Err(page_error(&e).into());
            }
        };
        Ok(match r {
            Eval::Value(None) => "undefined".into(),
            Eval::Value(Some(v)) => truncate(v.to_string()),
            Eval::Thrown(d) => return Err(ictl_l10n::trf!("页面里抛出异常:{d}", "The page threw: {d}").into()),
        })
    }

    /// Closes the kept connection after [`WEB_IDLE`], or when the daemon no longer controls its device. Called from
    /// the health check; skipped while a web request is running
    pub(crate) fn web_housekeeping(&self, controlled: Option<&Device>) {
        if let Ok(mut slot) = self.web.try_lock()
            && slot
                .as_ref()
                .is_some_and(|c| c.used.elapsed() > WEB_IDLE || !controlled.is_some_and(|d| d.same_session(&c.device)))
        {
            *slot = None;
        }
    }
}

/// The pages, on the kept connection (opened if there is none, or it belongs to another device). A kept connection
/// that turns out to be broken is replaced once; a freshly opened connection that breaks right away is returned
/// immediately instead of reopening into `webinspectord`'s reconnect cooldown.
async fn web_pages(slot: &mut Option<WebConn>, device: &Device) -> crate::error::Result<(Vec<App>, Vec<Page>)> {
    if slot.as_ref().is_some_and(|c| !device.same_session(&c.device)) {
        *slot = None;
    }
    web_pages_with(
        slot,
        || async {
            let w = device.web_inspector().await.map_err(|e| match e {
                ictl_device::DeviceError::Io(e) => closed_by_phone(&e),
                e => e.to_string(),
            })?;
            Ok(WebConn { device: device.clone(), w, used: Instant::now() })
        },
        async |conn| {
            conn.used = Instant::now();
            conn.w.pages(LISTING_WAIT).await
        },
    )
    .await
}

async fn web_pages_with<C, OpenFut>(
    slot: &mut Option<C>,
    mut open: impl FnMut() -> OpenFut,
    mut list: impl AsyncFnMut(&mut C) -> ictl_webinspector::Result<(Vec<App>, Vec<Page>)>,
) -> crate::error::Result<(Vec<App>, Vec<Page>)>
where
    OpenFut: std::future::Future<Output = crate::error::Result<C>>,
{
    let mut reused = slot.is_some();
    loop {
        if slot.is_none() {
            *slot = Some(open().await?);
            reused = false;
        }
        let conn = slot.as_mut().expect("opened above");
        match list(conn).await {
            Ok(r) => return Ok(r),
            Err(e) if breaks_connection(&e) => {
                *slot = None;
                if !reused {
                    return Err(page_error(&e).into());
                }
                tracing::debug!("Web Inspector connection broken, opening a new one: {e}");
            }
            Err(e) => return Err(page_error(&e).into()),
        }
    }
}

/// The Web Inspector's own errors are in English; the one an agent or user meets in normal use follows the language
fn page_error(e: &ictl_webinspector::Error) -> String {
    match e {
        ictl_webinspector::Error::Timeout(_) => {
            ictl_l10n::tr!("等待页面回应超时", "timed out waiting for the page to answer").into()
        }
        ictl_webinspector::Error::Io(e) => closed_by_phone(e),
        e => e.to_string(),
    }
}

/// The phone closes the Web Inspector connection right away when Settings → Safari → Advanced → Web Inspector is
/// off (seen on iOS 27.2.1: `peer closed connection without sending TLS close_notify`); the raw I/O error doesn't
/// say that
fn closed_by_phone(e: &std::io::Error) -> String {
    ictl_l10n::trf!(
        "手机断开了 Web Inspector 连接({e})。多半是没打开 设置 → Safari → 高级 → 网页检查器,打开后重试",
        "The phone closed the Web Inspector connection ({e}). Usually Settings → Safari → Advanced → Web Inspector is off; turn it on and retry"
    )
}

/// Errors after which the connection can't be trusted: everything except a page that didn't answer in time or
/// refused a command (reads are cancel-safe and late answers for a closed session are dropped). Reopening costs
/// about 8 seconds, and repeated reopening made the phone stop reporting Safari, so only reopen when needed
fn breaks_connection(e: &ictl_webinspector::Error) -> bool {
    !matches!(e, ictl_webinspector::Error::Timeout(_) | ictl_webinspector::Error::Command(_))
}

/// The app that shows a page: a WebContent process stands in for it
fn shown_app<'a>(p: &Page, apps: &'a [App]) -> Option<&'a App> {
    let app = apps.iter().find(|a| a.id == p.app_id);
    app.and_then(|a| a.host.as_deref()).and_then(|h| apps.iter().find(|a| a.id == h)).or(app)
}

/// Whether a scoped task may run script in a page shown by `app`: within the scope, or the app the user just
/// allowed; otherwise the user is to be asked, or, asked already about another one, it is refused
fn page_in_scope(s: &Scope<'_>, app: String) -> Result<(), EvalError> {
    if s.task.within_scope(&ictl_tasks::Target::Foreground(app.clone())) || s.approved == Some(app.as_str()) {
        return Ok(());
    }
    Err(match s.approved {
        None => EvalError::Ask(app),
        Some(_) => {
            let shown = if app.is_empty() { ictl_l10n::tr!("不明 App", "an unknown app") } else { &app };
            EvalError::Refused(crate::protocol::Response::error(&ictl_l10n::trf!(
                "页面所在的 App 刚变成了任务范围以外的「{shown}」，脚本没有执行。先用 iphone_web_targets 看看再继续",
                "The page's app just became “{shown}”, outside the task's scope; the script wasn't run. Look with iphone_web_targets before going on"
            )))
        }
    })
}

/// The bundle ID of the app that shows a page, for a task's scope; empty when that isn't known for sure: a
/// WebContent process whose host isn't listed (or that is WebKit's own) must not stand for itself, or approving it
/// once would let every unlisted web view in
fn host_bundle(p: &Page, apps: &[App]) -> String {
    let Some(app) = apps.iter().find(|a| a.id == p.app_id) else { return String::new() };
    let shown = match app.host.as_deref() {
        Some(h) => match apps.iter().find(|a| a.id == h) {
            Some(host) => host,
            None => return String::new(),
        },
        None => app,
    };
    if shown.bundle_id.starts_with("com.apple.WebKit.") { String::new() } else { shown.bundle_id.clone() }
}

/// `PID:812/1  WebPage  Safari (com.apple.mobilesafari)  Title — https://…`
fn target_line(p: &Page, apps: &[App]) -> String {
    let shown = shown_app(p, apps);
    let who = shown.map(|a| format!("{} ({})", a.name, a.bundle_id)).unwrap_or_else(|| p.app_id.clone());
    let busy =
        if p.in_use { ictl_l10n::tr!(" [另一个调试器已连接]", " [another debugger is attached]") } else { "" };
    format!("{}/{}  {}  {who}  {} — {}{busy}", p.app_id, p.id, p.kind, p.title, p.url)
}

enum Pick<'a> {
    None,
    Several(Vec<&'a Page>),
}

/// `target` is an id from the list (`PID:812/1`), or text in the URL or title; empty means the only page there is
fn pick<'a>(pages: &'a [Page], target: &str) -> Result<&'a Page, Pick<'a>> {
    if let Some(p) = pages.iter().find(|p| format!("{}/{}", p.app_id, p.id) == target) {
        return Ok(p);
    }
    let t = target.to_lowercase();
    let hits: Vec<&Page> =
        pages.iter().filter(|p| p.url.to_lowercase().contains(&t) || p.title.to_lowercase().contains(&t)).collect();
    match hits.len() {
        0 => Err(Pick::None),
        1 => Ok(hits[0]),
        _ => Err(Pick::Several(hits)),
    }
}

fn truncate(s: String) -> String {
    let n = s.chars().count();
    if n <= MAX_RESULT_CHARS {
        return s;
    }
    let head: String = s.chars().take(MAX_RESULT_CHARS).collect();
    head + &ictl_l10n::trf!(
        "\n…(共 {n} 个字符,只返回前 {MAX_RESULT_CHARS} 个;在表达式里只取需要的部分)",
        "\n… ({n} characters in total, only the first {MAX_RESULT_CHARS} returned; select just what you need in the expression)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(app: &str, id: u64, url: &str, title: &str) -> Page {
        Page { app_id: app.into(), id, kind: "WebPage".into(), title: title.into(), url: url.into(), in_use: false }
    }

    /// The app a scoped task's script runs in: the host a WebContent process renders for; unknown (`""`, never let
    /// into the scope) when the host isn't listed or the process is WebKit's own
    #[test]
    fn a_page_s_app_for_the_scope_is_its_host_or_unknown() {
        let app = |id: &str, bundle: &str, host: Option<&str>| App {
            id: id.into(),
            name: bundle.into(),
            bundle_id: bundle.into(),
            host: host.map(Into::into),
            active: true,
        };
        let apps = [
            app("PID:1", "com.apple.mobilesafari", None),
            app("PID:2", "com.apple.WebKit.WebContent", Some("PID:1")),
            app("PID:3", "com.apple.WebKit.WebContent", Some("PID:9")),
            app("PID:4", "com.apple.WebKit.WebContent", None),
            app("PID:5", "com.example.app", None),
        ];
        let host = |a: &str| host_bundle(&page(a, 1, "https://x", "x"), &apps);
        assert_eq!(host("PID:1"), "com.apple.mobilesafari");
        assert_eq!(host("PID:2"), "com.apple.mobilesafari", "WebContent stands in for its host");
        assert_eq!(host("PID:3"), "", "host not listed: unknown, not WebContent itself");
        assert_eq!(host("PID:4"), "", "WebKit's own process");
        assert_eq!(host("PID:5"), "com.example.app");
        assert_eq!(host("PID:7"), "", "an app not listed at all");
    }

    /// Asked once, without the Web Inspector held; the round after the user said yes runs only on that same app
    #[test]
    fn a_page_outside_the_scope_is_asked_about_once() {
        let ts = ictl_tasks::Tasks::load(None);
        let (task, _) = ts.open("x", "test", Some("phone"), vec!["com.apple.Preferences".into()], None).unwrap();
        let first = Scope { task: &task, approved: None };
        assert!(page_in_scope(&first, "com.apple.Preferences".into()).is_ok());
        assert!(
            matches!(page_in_scope(&first, "com.apple.mobilesafari".into()), Err(EvalError::Ask(a)) if a == "com.apple.mobilesafari")
        );
        assert!(matches!(page_in_scope(&first, String::new()), Err(EvalError::Ask(a)) if a.is_empty()));
        let unknown = Scope { task: &task, approved: Some("") };
        assert!(page_in_scope(&unknown, String::new()).is_ok(), "the unknown app the user allowed");
        let r = page_in_scope(&unknown, "com.tencent.xin".into());
        assert!(
            matches!(&r, Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) if message.contains("com.tencent.xin"))
        );
        let safari = Scope { task: &task, approved: Some("com.apple.mobilesafari") };
        assert!(matches!(page_in_scope(&safari, String::new()), Err(EvalError::Refused(_))), "not asked twice");
    }

    #[test]
    fn only_a_page_timeout_keeps_the_connection() {
        use ictl_webinspector::Error;
        assert!(!breaks_connection(&Error::Timeout("the page to answer")));
        assert!(!breaks_connection(&Error::Command("Missing injected script for given objectId".into())));
        assert!(breaks_connection(&Error::Protocol("x".into())));
        assert!(breaks_connection(&Error::Io(std::io::Error::other("closed"))));
    }

    #[test]
    fn a_closed_connection_points_at_the_web_inspector_setting() {
        use ictl_webinspector::Error;
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            let eof = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "peer closed connection");
            let msg = page_error(&Error::Io(eof()));
            assert!(msg.contains("网页检查器") && msg.contains("peer closed connection"), "{msg}");
            assert_eq!(closed_by_phone(&eof()), msg);
            assert!(!page_error(&Error::Protocol("x".into())).contains("网页检查器"));
        });
    }

    #[test]
    fn picks_by_id_or_text() {
        let pages =
            [page("PID:1", 1, "capacitor://localhost", "Taulit"), page("PID:2", 4, "https://example.com/a", "Example")];
        assert_eq!(pick(&pages, "PID:2/4").ok().map(|p| p.id), Some(4));
        assert_eq!(pick(&pages, "capacitor").ok().map(|p| p.id), Some(1));
        assert_eq!(pick(&pages, "EXAMPLE").ok().map(|p| p.id), Some(4));
        assert!(matches!(pick(&pages, ""), Err(Pick::Several(v)) if v.len() == 2));
        assert!(matches!(pick(&pages, "nothing"), Err(Pick::None)));
        assert_eq!(pick(&pages[..1], "").ok().map(|p| p.id), Some(1));
    }

    #[test]
    fn webcontent_proxies_show_their_host_app() {
        let apps = [
            App {
                id: "PID:640".into(),
                name: "Taulit".into(),
                bundle_id: "com.example.taulit".into(),
                host: None,
                active: true,
            },
            App {
                id: "PID:812".into(),
                name: "WebContent".into(),
                bundle_id: "com.apple.WebKit.WebContent".into(),
                host: Some("PID:640".into()),
                active: true,
            },
        ];
        let line = target_line(&page("PID:812", 1, "capacitor://localhost", "Home"), &apps);
        assert_eq!(line, "PID:812/1  WebPage  Taulit (com.example.taulit)  Home — capacitor://localhost");
    }

    #[tokio::test]
    async fn web_pages_reopens_only_when_a_reused_connection_breaks() {
        use ictl_webinspector::Error;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let eof = || Error::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "peer closed"));
        let sample = || (Vec::new(), vec![page("PID:1", 1, "https://example.com", "Example")]);

        // 1) Reused connection breaks -> dropped and reopened once; fresh connection succeeds.
        let opens = AtomicUsize::new(0);
        let lists = AtomicUsize::new(0);
        let mut slot: Option<usize> = Some(0);
        let (_, pages) = web_pages_with(
            &mut slot,
            || {
                let id = opens.fetch_add(1, Ordering::SeqCst) + 1;
                assert!(id <= 4, "unexpected reopen loop");
                async move { Ok(id) }
            },
            async |id| {
                assert!(lists.fetch_add(1, Ordering::SeqCst) < 4, "unexpected list loop");
                if *id == 0 { Err(eof()) } else { Ok(sample()) }
            },
        )
        .await
        .unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(slot, Some(1));
        assert_eq!(pages.len(), 1);

        // 2) Reused connection breaks AND the replacement also breaks -> stops after 1 reopen and clears slot.
        let opens = AtomicUsize::new(0);
        let lists = AtomicUsize::new(0);
        let mut slot: Option<usize> = Some(0);
        let err = ictl_l10n::scope(
            ictl_l10n::Lang::Zh,
            web_pages_with(
                &mut slot,
                || {
                    let id = opens.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(id <= 4, "unexpected reopen loop");
                    async move { Ok(id) }
                },
                async |_| {
                    assert!(lists.fetch_add(1, Ordering::SeqCst) < 4, "unexpected list loop");
                    Err(eof())
                },
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(slot, None);
        assert!(err.to_string().contains("网页检查器"), "{err}");

        // 3) Freshly opened connection (slot starts None) breaks immediately -> does NOT reopen a 2nd time.
        let opens = AtomicUsize::new(0);
        let lists = AtomicUsize::new(0);
        let mut slot: Option<usize> = None;
        let err = ictl_l10n::scope(
            ictl_l10n::Lang::Zh,
            web_pages_with(
                &mut slot,
                || {
                    let id = opens.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(id <= 4, "unexpected reopen loop");
                    async move { Ok(id) }
                },
                async |_| {
                    assert!(lists.fetch_add(1, Ordering::SeqCst) < 4, "unexpected list loop");
                    Err(eof())
                },
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(opens.load(Ordering::SeqCst), 1, "fresh connection must not reopen on immediate break");
        assert_eq!(slot, None);
        assert!(err.to_string().contains("网页检查器"), "{err}");

        // 4) Non-breaking timeout on a reused connection keeps the slot without reopening.
        let opens = AtomicUsize::new(0);
        let mut slot: Option<usize> = Some(7);
        let err = web_pages_with(
            &mut slot,
            || {
                opens.fetch_add(1, Ordering::SeqCst);
                async { Ok(99) }
            },
            async |_| Err(Error::Timeout("the page to answer")),
        )
        .await
        .unwrap_err();
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        assert_eq!(slot, Some(7));
        assert!(!err.to_string().is_empty());
    }
}
