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

/// Identity of a resolved Web Inspector page bound to one human confirmation (anti-TOCTOU, D31).
///
/// Binds `url` so in-place navigations (including hash-route changes) inside the same `WKWebView`/tab are rejected,
/// while intentionally excluding `title` so flickering unread counters (e.g. `(1) -> (2)`) do not cause false refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageIdentity {
    pub app_id: String,
    pub id: u64,
    pub host_bundle: String,
    pub url: String,
}

impl PageIdentity {
    pub(crate) fn of(page: &Page, apps: &[App]) -> Self {
        Self { app_id: page.app_id.clone(), id: page.id, host_bundle: host_bundle(page, apps), url: page.url.clone() }
    }
}

/// Compile-time witness controlling whether [`Daemon::web_eval`] may execute JavaScript (`D31` + `A6-a`):
/// non-task calls supply [`Self::Direct`] with a sealed [`ictl_tasks::PageEvalPermit`]; AI task calls must resolve the
/// target page via [`Self::Ask`] first, obtain a sealed [`ictl_tasks::ApprovedPageEval`] after human confirmation, and
/// pass [`Self::Approved`] on round 2 so `ApprovedPageEval::verify(&current)` mints a single-use
/// [`ictl_tasks::PageEvalPermit`] only when [`PageIdentity`] has not drifted.
pub(crate) enum EvalGate<'a> {
    /// Exempt non-task (`watched`/`Supervisor`) or disabled privacy guard: runs directly with `PageEvalPermit`.
    Direct(ictl_tasks::PageEvalPermit),
    /// Non-exempt standalone MCP with privacy guard enabled (`1A`): must verify `identity.host_bundle` is not
    /// protected before executing JavaScript.
    DirectGuarded(ictl_tasks::PageEvalPermit, ictl_tasks::PendingPrivacy<'a>),
    Ask(&'a ictl_tasks::Task),
    Approved(ictl_tasks::ApprovedPageEval<PageIdentity>),
}

/// Single human confirmation request produced after resolving the target page and its host app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvalAsk {
    pub page: PageIdentity,
    pub action: String,
    pub detail: String,
}

/// Why a page wasn't evaluated: it failed; the user is to be asked about the resolved page (with `self.web`,
/// `self.inner`, and the admission `Pass` released, then re-checked from the start); or the target was rejected before
/// running JavaScript (missing/ambiguous target, or page identity drifted after approval).
#[derive(Debug)]
pub(crate) enum EvalError {
    Failed(crate::error::Error),
    Ask(Box<EvalAsk>),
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
const MAX_PROMPT_APP_CHARS: usize = 60;
const MAX_PROMPT_TITLE_CHARS: usize = 120;
const MAX_PROMPT_URL_CHARS: usize = 200;
const MAX_PROMPT_EXPR_CHARS: usize = 160;

impl Daemon {
    /// `slot` is [`Daemon::web`], already locked by the caller (see `Daemon::handle`)
    pub(crate) async fn web_targets(
        &self,
        slot: &mut Option<WebConn>,
        device: &Device,
        privacy: Option<&ictl_tasks::PendingPrivacy<'_>>,
    ) -> crate::error::Result<String> {
        #[cfg(test)]
        let test_backend = self.test_web_eval.lock().unwrap_or_else(|p| p.into_inner()).clone();
        #[cfg(test)]
        let (apps, pages) = match &test_backend {
            Some(backend) => (backend.list_pages)()?,
            None => web_pages(slot, device).await?,
        };
        #[cfg(not(test))]
        let (apps, pages) = web_pages(slot, device).await?;

        let mut hidden = 0usize;
        let visible_pages: Vec<&Page> = if let Some(pending) = privacy {
            pages
                .iter()
                .filter(|p| {
                    let bid = host_bundle(p, &apps);
                    if !bid.is_empty() && !matches!(pending.check_bundle(&bid), ictl_tasks::PrivacyDecision::Allow) {
                        hidden += 1;
                        false
                    } else {
                        true
                    }
                })
                .collect()
        } else {
            pages.iter().collect()
        };
        let note = crate::tools::privacy::hidden_apps_note(hidden);
        if visible_pages.is_empty() {
            return Ok(ictl_l10n::tr!(
                "没有可检查的页面。需要:设置 → Safari → 高级 → 网页检查器 打开;App 里的 WebView 要是调试构建或设了 isInspectable;页面所在的 App 在前台(刚打开的 App 等几秒再试)",
                "No inspectable pages. Needed: Settings → Safari → Advanced → Web Inspector on; WebViews in apps must be debug builds or have isInspectable set; the app showing the page is in the foreground (wait a few seconds after opening it)"
            )
            .to_owned()
                + &note);
        }
        let mut out = ictl_l10n::tr!(
            "可检查的页面(id 用于 iphone_web_eval 的 target):",
            "Inspectable pages (pass the id as target to iphone_web_eval):"
        )
        .to_owned();
        for p in &visible_pages {
            out.push('\n');
            out += &target_line(p, &apps);
        }
        out.push_str(&note);
        Ok(out)
    }

    pub(crate) async fn web_eval(
        &self,
        slot: &mut Option<WebConn>,
        device: &Device,
        target: &str,
        expression: &str,
        timeout: Duration,
        gate: EvalGate<'_>,
    ) -> Result<String, EvalError> {
        #[cfg(test)]
        let test_backend = self.test_web_eval.lock().unwrap_or_else(|p| p.into_inner()).clone();

        #[cfg(test)]
        let (apps, pages) = match &test_backend {
            Some(backend) => (backend.list_pages)()?,
            None => web_pages(slot, device).await?,
        };
        #[cfg(not(test))]
        let (apps, pages) = web_pages(slot, device).await?;

        let page = resolve_eval_page(&pages, &apps, target, &gate, &self.cfg.privacy_policy)?;
        // Any task (scoped or unscoped) must confirm once with the resolved page identity before running JS, and
        // re-verify the page identity after approval; `check_eval_gate` yields the single-use `WebEvalPermit` (D31 + A6-a).
        let permit = check_eval_gate(gate, page, &apps, expression)?;

        #[cfg(test)]
        let r = match test_backend {
            Some(backend) => {
                let _consumed_permit = permit;
                (backend.evaluate)(page, expression, timeout).map_err(|e| EvalError::Failed(page_error(&e).into()))?
            }
            None => evaluate_on_conn(slot, page, expression, timeout, permit).await?,
        };
        #[cfg(not(test))]
        let r = evaluate_on_conn(slot, page, expression, timeout, permit).await?;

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

async fn evaluate_on_conn(
    slot: &mut Option<WebConn>,
    page: &Page,
    expression: &str,
    timeout: Duration,
    _permit: ictl_tasks::PageEvalPermit,
) -> Result<Eval, EvalError> {
    let conn = slot.as_mut().ok_or(crate::error::Error::from("Web Inspector"))?;
    conn.used = Instant::now();
    // not retried on a new connection: the script may already have run
    match conn.w.evaluate(page, expression, timeout).await {
        // the value came, but closing the session couldn't be written: the next request gets a new connection
        Ok(r) if conn.w.is_broken() => {
            *slot = None;
            Ok(r)
        }
        Ok(r) => Ok(r),
        Err(e) => {
            if breaks_connection(&e) || conn.w.is_broken() {
                *slot = None;
            }
            Err(page_error(&e).into())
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

/// Picks the target page for [`Daemon::web_eval`] without leaking URLs, titles, or IDs of hidden protected-app
/// WebViews through `Pick::Several` error listings (`1A`).
fn resolve_eval_page<'a>(
    pages: &'a [Page],
    apps: &[App],
    target: &str,
    gate: &EvalGate<'_>,
    policy: &ictl_tasks::PrivacyPolicy,
) -> Result<&'a Page, EvalError> {
    let no_match = |hidden: usize| {
        ictl_l10n::trf!(
            "没有和「{target}」对应的页面,用 iphone_web_targets 查看",
            "No page matches “{target}”; see iphone_web_targets"
        ) + &crate::tools::privacy::hidden_apps_note(hidden)
    };
    let several_msg = |visible: &[&Page], hidden: usize| {
        ictl_l10n::trf!(
            "「{target}」对应多个页面,用 id 指定其中一个:\n{}",
            "“{target}” matches several pages; pass one id:\n{}",
            visible.iter().map(|p| target_line(p, apps)).collect::<Vec<_>>().join("\n")
        ) + &crate::tools::privacy::hidden_apps_note(hidden)
    };
    match pick(pages, target) {
        Ok(p) => Ok(p),
        Err(Pick::None) => Err(EvalError::Refused(crate::protocol::Response::error(no_match(0)))),
        Err(Pick::Several(c)) => match gate {
            EvalGate::Direct(_) => Err(EvalError::Refused(crate::protocol::Response::error(several_msg(&c, 0)))),
            EvalGate::DirectGuarded(_, pending) => {
                let mut visible = Vec::with_capacity(c.len());
                let mut hidden = 0usize;
                for p in c {
                    let bid = host_bundle(p, apps);
                    if !bid.is_empty() && !matches!(pending.check_bundle(&bid), ictl_tasks::PrivacyDecision::Allow) {
                        hidden += 1;
                    } else {
                        visible.push(p);
                    }
                }
                match visible.as_slice() {
                    [only] => Ok(*only),
                    [] => Err(EvalError::Refused(crate::protocol::Response::error(no_match(hidden)))),
                    _ => Err(EvalError::Refused(crate::protocol::Response::error(several_msg(&visible, hidden)))),
                }
            }
            EvalGate::Ask(task) => {
                let mut visible = Vec::with_capacity(c.len());
                let mut hidden = 0usize;
                for p in c {
                    let bid = host_bundle(p, apps);
                    if !bid.is_empty()
                        && task.privacy_policy().match_bundle(&bid).is_some()
                        && !task.is_protected_approved(&bid)
                    {
                        hidden += 1;
                    } else {
                        visible.push(p);
                    }
                }
                if visible.is_empty() {
                    let msg = ictl_l10n::trf!(
                        "「{target}」对应多个受保护应用页面，详情已隐藏；请指定明确页面 id 或先放行后再试",
                        "“{target}” matches multiple protected-app pages (details hidden); pass an explicit page id or approve access first"
                    ) + &crate::tools::privacy::hidden_apps_note(hidden);
                    Err(EvalError::Refused(crate::protocol::Response::error(msg)))
                } else {
                    Err(EvalError::Refused(crate::protocol::Response::error(several_msg(&visible, hidden))))
                }
            }
            EvalGate::Approved(_) => {
                let mut visible = Vec::with_capacity(c.len());
                let mut hidden = 0usize;
                for p in c {
                    let bid = host_bundle(p, apps);
                    if !bid.is_empty() && policy.match_bundle(&bid).is_some() {
                        hidden += 1;
                    } else {
                        visible.push(p);
                    }
                }
                if visible.is_empty() {
                    let msg = ictl_l10n::trf!(
                        "「{target}」对应多个受保护应用页面，详情已隐藏；请指定明确页面 id 后重试",
                        "“{target}” matches multiple protected-app pages (details hidden); pass an explicit page id and retry"
                    ) + &crate::tools::privacy::hidden_apps_note(hidden);
                    Err(EvalError::Refused(crate::protocol::Response::error(msg)))
                } else {
                    Err(EvalError::Refused(crate::protocol::Response::error(several_msg(&visible, hidden))))
                }
            }
        },
    }
}

/// Enforces unconditional one-time human confirmation for any task `WebEval` (`D31` + `A6-a` + `1A`):
/// - [`EvalGate::Direct`]: exempt non-task / supervisor request already carrying a sealed [`ictl_tasks::PageEvalPermit`].
/// - [`EvalGate::DirectGuarded`]: non-exempt standalone MCP request checked against [`ictl_tasks::PendingPrivacy`].
/// - [`EvalGate::Ask`]: first pass inside a task; returns `EvalError::Ask` with a single confirmation prompt showing
///   the resolved host app (plus out-of-scope / protected-app notice when applicable), page title/URL, page id, and
///   expression summary.
/// - [`EvalGate::Approved`]: second pass carrying [`ictl_tasks::ApprovedPageEval`]; delegates anti-TOCTOU identity
///   comparison to `approved.verify(&current)` inside `ictl-tasks`, returning [`ictl_tasks::PageEvalPermit`] only on
///   exact `(app_id, id, host_bundle, url)` match and `EvalError::Refused` on any drift.
fn check_eval_gate(
    gate: EvalGate<'_>,
    page: &Page,
    apps: &[App],
    expression: &str,
) -> Result<ictl_tasks::PageEvalPermit, EvalError> {
    match gate {
        EvalGate::Direct(permit) => Ok(permit),
        EvalGate::DirectGuarded(permit, pending) => {
            let current = PageIdentity::of(page, apps);
            if !current.host_bundle.is_empty()
                && let ictl_tasks::PrivacyDecision::Deny(matched) = pending.check_bundle(&current.host_bundle)
            {
                return Err(EvalError::Refused(pending.deny_standalone(&matched)));
            }
            let _privacy_permit = pending.allow_clean();
            Ok(permit)
        }
        EvalGate::Ask(task) => {
            let current = PageIdentity::of(page, apps);
            Err(EvalError::Ask(Box::new(build_eval_ask(task, page, apps, &current, expression))))
        }
        EvalGate::Approved(approved) => {
            let current = PageIdentity::of(page, apps);
            approved.verify(&current).map_err(|expected| {
                EvalError::Refused(crate::protocol::Response::error(drift_message(&expected, &current)))
            })
        }
    }
}

fn build_eval_ask(
    task: &ictl_tasks::Task,
    page: &Page,
    apps: &[App],
    identity: &PageIdentity,
    expression: &str,
) -> EvalAsk {
    let app_label = format_app_label(page, apps, &identity.host_bundle);
    let scope = task.scope();
    let out_of_scope =
        !scope.is_empty() && !task.within_scope(&ictl_tasks::Target::Foreground(identity.host_bundle.clone()));
    let protected =
        (!identity.host_bundle.is_empty()).then(|| task.privacy_policy().match_bundle(&identity.host_bundle)).flatten();
    let action = match (protected.as_ref(), out_of_scope, identity.host_bundle.is_empty()) {
        (Some(pm), true, _) => ictl_l10n::trf!(
            "在受保护{}页面执行 JavaScript（超出任务范围）：{app_label}",
            "Run JavaScript in a protected {} page (outside task scope): {app_label}",
            pm.category.label()
        ),
        (Some(pm), false, _) => ictl_l10n::trf!(
            "在受保护{}页面执行 JavaScript：{app_label}",
            "Run JavaScript in a protected {} page: {app_label}",
            pm.category.label()
        ),
        (None, true, true) => ictl_l10n::tr!(
            "在不明 App 的页面执行 JavaScript（超出任务范围）",
            "Run JavaScript in a page of an unknown app (outside the task's scope)"
        )
        .into(),
        (None, true, false) => ictl_l10n::trf!(
            "在任务范围以外的页面执行 JavaScript：{app_label}",
            "Run JavaScript in a page outside the task's scope: {app_label}"
        ),
        (None, false, true) => {
            ictl_l10n::tr!("在不明 App 的页面执行 JavaScript", "Run JavaScript in a page of an unknown app").into()
        }
        (None, false, false) => {
            ictl_l10n::trf!("在页面执行 JavaScript：{app_label}", "Run JavaScript in a page: {app_label}")
        }
    };
    let page_desc = format_page_desc(page);
    let page_id = format!("{}/{}", page.app_id, page.id);
    let expr_summary = summarize_snippet(expression, MAX_PROMPT_EXPR_CHARS);
    let mut lines = Vec::with_capacity(5);
    lines.push(ictl_l10n::trf!("App：{app_label}", "App: {app_label}"));
    if let Some(pm) = protected {
        lines.push(ictl_l10n::trf!(
            "隐私警告：该页面属于受保护的{}（{}）；同意仅放行这一次脚本执行，不会记住，也不会放宽隐私守卫或任务范围",
            "Privacy warning: this page belongs to a protected {} ({}); approving allows this single script evaluation only — not remembered and does not widen privacy or task scope",
            pm.category.label(),
            pm.bundle_id
        ));
    }
    if out_of_scope {
        let joined = scope.join(", ");
        lines.push(ictl_l10n::trf!(
            "任务范围：{joined}（目标 App 越界；同意仅放行本次执行，不会将该 App 加入范围）",
            "Task scope: {joined} (target app is outside scope; approving allows this evaluation only and does not add the app to scope)"
        ));
    }
    lines.push(ictl_l10n::trf!("页面：{page_desc}（{page_id}）", "Page: {page_desc} ({page_id})"));
    lines.push(ictl_l10n::trf!("表达式：{expr_summary}", "Expression: {expr_summary}"));
    EvalAsk { page: identity.clone(), action, detail: lines.join("\n") }
}

fn drift_message(expected: &PageIdentity, current: &PageIdentity) -> String {
    fn fmt_bundle(b: &str) -> &str {
        if b.is_empty() { ictl_l10n::tr!("不明 App", "an unknown app") } else { b }
    }
    fn fmt_url(u: &str) -> String {
        let s = summarize_snippet(u, MAX_PROMPT_URL_CHARS);
        if s.is_empty() { ictl_l10n::tr!("空 URL", "empty URL").into() } else { s }
    }
    if expected.host_bundle != current.host_bundle {
        let old_app = fmt_bundle(&expected.host_bundle);
        let new_app = fmt_bundle(&current.host_bundle);
        ictl_l10n::trf!(
            "等待确认期间，目标页面所属 App 已从「{old_app}」变成「{new_app}」，脚本没有执行。先用 iphone_web_targets 看看再继续",
            "While waiting for confirmation, the target page's app changed from “{old_app}” to “{new_app}”; the script wasn't run. Look with iphone_web_targets before going on"
        )
    } else if expected.app_id != current.app_id || expected.id != current.id {
        let old_id = format!("{}/{}", expected.app_id, expected.id);
        let new_id = format!("{}/{}", current.app_id, current.id);
        ictl_l10n::trf!(
            "等待确认期间，目标页面已从「{old_id}」变成「{new_id}」，脚本没有执行。先用 iphone_web_targets 看看再继续",
            "While waiting for confirmation, the target page changed from “{old_id}” to “{new_id}”; the script wasn't run. Look with iphone_web_targets before going on"
        )
    } else {
        let old_url = fmt_url(&expected.url);
        let new_url = fmt_url(&current.url);
        ictl_l10n::trf!(
            "等待确认期间，目标页面 URL 已从「{old_url}」跳转到「{new_url}」，脚本没有执行。先用 iphone_web_targets 看看再继续",
            "While waiting for confirmation, the target page URL navigated from “{old_url}” to “{new_url}”; the script wasn't run. Look with iphone_web_targets before going on"
        )
    }
}

fn format_app_label(page: &Page, apps: &[App], host_bundle: &str) -> String {
    if host_bundle.is_empty() {
        return ictl_l10n::tr!("不明 App", "unknown app").into();
    }
    match shown_app(page, apps) {
        Some(a) if !a.name.trim().is_empty() && !a.name.eq_ignore_ascii_case(host_bundle) => {
            format!("{} ({host_bundle})", summarize_snippet(&a.name, MAX_PROMPT_APP_CHARS))
        }
        _ => host_bundle.to_owned(),
    }
}

fn format_page_desc(page: &Page) -> String {
    let title = summarize_snippet(&page.title, MAX_PROMPT_TITLE_CHARS);
    let url = summarize_snippet(&page.url, MAX_PROMPT_URL_CHARS);
    match (title.is_empty(), url.is_empty()) {
        (false, false) => format!("{title} — {url}"),
        (false, true) => title,
        (true, false) => url,
        (true, true) => ictl_l10n::tr!("无标题页面", "untitled page").into(),
    }
}

/// Flattens whitespace and control characters into single spaces and caps display length for confirmation prompts.
fn summarize_snippet(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if chars > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if chars >= max_chars {
                out.push('…');
                return out;
            }
            out.push(' ');
            chars += 1;
            pending_space = false;
        }
        if chars >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
        chars += 1;
    }
    out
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

    /// Any task (scoped or unscoped) must confirm once with the resolved page and host app, folding any out-of-scope
    /// notice into that same single prompt; round 2 passes only when `(app_id, id, host_bundle, url)` still matches
    /// (while allowing title-only changes such as unread badge counters).
    #[test]
    fn a_page_outside_the_scope_is_asked_about_once() {
        let app = |id: &str, name: &str, bundle: &str, host: Option<&str>| App {
            id: id.into(),
            name: name.into(),
            bundle_id: bundle.into(),
            host: host.map(Into::into),
            active: true,
        };
        let apps = [
            app("PID:1", "Settings", "com.apple.Preferences", None),
            app("PID:2", "Safari", "com.apple.mobilesafari", None),
            app("PID:3", "WebContent", "com.apple.WebKit.WebContent", Some("PID:2")),
            app("PID:4", "WebContent", "com.apple.WebKit.WebContent", None),
            app("PID:5", "WeChat", "com.tencent.xin", None),
        ];
        let prefs_page = page("PID:1", 1, "https://prefs.local/settings", "Settings");
        let safari_page = page("PID:3", 7, "https://shop.example/pay", "Checkout");
        let unknown_page = page("PID:4", 9, "https://unknown.example", "Mystery");
        let wechat_page = page("PID:5", 9, "https://unknown.example", "Mystery");

        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            let ts = ictl_tasks::Tasks::load(None);
            let (scoped, _) = ts.open("x", "test", Some("phone"), vec!["com.apple.Preferences".into()], None).unwrap();

            // Non-task (`Direct`) carries a permit and passes immediately without asking.
            assert!(
                check_eval_gate(
                    EvalGate::Direct(ictl_tasks::PageEvalPermit::test_permit()),
                    &safari_page,
                    &apps,
                    "1+1"
                )
                .is_ok()
            );

            // In-scope page STILL requires confirmation inside a task, without out-of-scope wording.
            let Err(EvalError::Ask(in_scope_ask)) =
                check_eval_gate(EvalGate::Ask(&scoped), &prefs_page, &apps, "document.title")
            else {
                panic!("in-scope task WebEval must still ask");
            };
            assert_eq!(
                in_scope_ask.page,
                PageIdentity {
                    app_id: "PID:1".into(),
                    id: 1,
                    host_bundle: "com.apple.Preferences".into(),
                    url: "https://prefs.local/settings".into(),
                }
            );
            assert!(in_scope_ask.action.contains("com.apple.Preferences"), "{}", in_scope_ask.action);
            assert!(!in_scope_ask.action.contains("任务范围以外"), "{}", in_scope_ask.action);
            assert!(in_scope_ask.detail.contains("Settings — https://prefs.local/settings"), "{}", in_scope_ask.detail);
            assert!(in_scope_ask.detail.contains("document.title"), "{}", in_scope_ask.detail);
            assert!(!in_scope_ask.detail.contains("任务范围："), "{}", in_scope_ask.detail);

            // Out-of-scope page asks ONCE and folds scope boundary notice into that same prompt.
            let Err(EvalError::Ask(oos_ask)) =
                check_eval_gate(EvalGate::Ask(&scoped), &safari_page, &apps, "document.cookie")
            else {
                panic!("out-of-scope task WebEval must ask");
            };
            assert_eq!(
                oos_ask.page,
                PageIdentity {
                    app_id: "PID:3".into(),
                    id: 7,
                    host_bundle: "com.apple.mobilesafari".into(),
                    url: "https://shop.example/pay".into(),
                }
            );
            assert!(
                oos_ask.action.contains("任务范围以外") && oos_ask.action.contains("com.apple.mobilesafari"),
                "{}",
                oos_ask.action
            );
            assert!(oos_ask.detail.contains("com.apple.Preferences"), "{}", oos_ask.detail);
            assert!(oos_ask.detail.contains("Checkout — https://shop.example/pay"), "{}", oos_ask.detail);
            assert!(oos_ask.detail.contains("PID:3/7"), "{}", oos_ask.detail);
            assert!(oos_ask.detail.contains("document.cookie"), "{}", oos_ask.detail);

            // Unknown host in a scoped task is also marked out-of-scope in the same prompt.
            let Err(EvalError::Ask(unk_ask)) = check_eval_gate(EvalGate::Ask(&scoped), &unknown_page, &apps, "1+1")
            else {
                panic!("unknown-host task WebEval must ask");
            };
            assert_eq!(
                unk_ask.page,
                PageIdentity {
                    app_id: "PID:4".into(),
                    id: 9,
                    host_bundle: String::new(),
                    url: "https://unknown.example".into(),
                }
            );
            assert!(
                unk_ask.action.contains("不明 App") && unk_ask.action.contains("超出任务范围"),
                "{}",
                unk_ask.action
            );

            // Round 2: exact match passes (including for unknown host).
            let approved =
                |p: &PageIdentity| EvalGate::Approved(ictl_tasks::ApprovedPageEval::test_approved(p.clone()));
            assert!(check_eval_gate(approved(&unk_ask.page), &unknown_page, &apps, "1+1").is_ok());

            // Round 2 drift: host_bundle changed -> Refused (never re-asks).
            let r = check_eval_gate(approved(&unk_ask.page), &wechat_page, &apps, "1+1");
            assert!(
                matches!(&r, Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) if message.contains("com.tencent.xin")),
                "host_bundle drift must refuse"
            );

            assert!(check_eval_gate(approved(&oos_ask.page), &safari_page, &apps, "document.cookie").is_ok());
            // Round 2: title-only flicker (e.g. unread badge `(1) -> (2)`) MUST still pass.
            let title_only_change = page("PID:3", 7, "https://shop.example/pay", "(2) Checkout");
            assert!(
                check_eval_gate(approved(&oos_ask.page), &title_only_change, &apps, "document.cookie").is_ok(),
                "title-only change must not cause a false refusal"
            );
            // Round 2 drift: host_bundle changed to unknown -> Refused.
            assert!(
                matches!(
                    check_eval_gate(approved(&oos_ask.page), &unknown_page, &apps, "document.cookie"),
                    Err(EvalError::Refused(_))
                ),
                "host_bundle drift to unknown must refuse, not ask twice"
            );
            // Round 2 drift: app_id changed (same id, host_bundle, url) -> Refused.
            let same_host_other_app = page("PID:2", 7, "https://shop.example/pay", "Checkout");
            assert!(
                matches!(
                    check_eval_gate(approved(&oos_ask.page), &same_host_other_app, &apps, "document.cookie"),
                    Err(EvalError::Refused(_))
                ),
                "app_id drift must refuse"
            );
            // Round 2 drift: page id changed (same app_id, host_bundle, url) -> Refused.
            let same_app_other_id = page("PID:3", 8, "https://shop.example/pay", "Checkout");
            assert!(
                matches!(
                    check_eval_gate(approved(&oos_ask.page), &same_app_other_id, &apps, "document.cookie"),
                    Err(EvalError::Refused(_))
                ),
                "page id drift must refuse"
            );
            // Round 2 drift: in-place URL navigation or hash-route change inside same WebView (same app_id, id,
            // host_bundle) -> Refused with old/new URLs in message.
            for new_url in ["https://other.example/confirm", "https://shop.example/pay#/confirm"] {
                let navigated = page("PID:3", 7, new_url, "Checkout");
                let r = check_eval_gate(approved(&oos_ask.page), &navigated, &apps, "document.cookie");
                assert!(
                    matches!(
                        &r,
                        Err(EvalError::Refused(crate::protocol::Response::Error { message, .. }))
                            if message.contains("https://shop.example/pay") && message.contains(new_url)
                    ),
                    "URL drift ({new_url}) must refuse with both URLs: {r:?}"
                );
            }

            // Unscoped task ALSO requires confirmation unconditionally, without out-of-scope notice.
            let ts_unscoped = ictl_tasks::Tasks::load(None);
            let (unscoped, _) = ts_unscoped.open("u", "test", Some("phone"), Vec::new(), None).unwrap();
            let Err(EvalError::Ask(u_ask)) =
                check_eval_gate(EvalGate::Ask(&unscoped), &safari_page, &apps, "location.href")
            else {
                panic!("unscoped task WebEval must ask");
            };
            assert!(u_ask.action.contains("com.apple.mobilesafari"), "{}", u_ask.action);
            assert!(!u_ask.action.contains("任务范围以外"), "{}", u_ask.action);
            assert!(!u_ask.detail.contains("任务范围："), "{}", u_ask.detail);
            assert!(u_ask.detail.contains("location.href"), "{}", u_ask.detail);

            // 1A: WebEval against a protected app (`com.alipay.iphoneclient`) highlights protected category in the
            // single AI-task confirmation card (without adding to scope or protected_approved), and hard-denies
            // standalone non-exempt MCP via `EvalGate::DirectGuarded`.
            let protected_apps = [app("PID:9", "Alipay", "com.alipay.iphoneclient", None)];
            let protected_page = page("PID:9", 1, "https://pay.alipay.com/confirm", "Pay");
            let Err(EvalError::Ask(prot_ask)) =
                check_eval_gate(EvalGate::Ask(&unscoped), &protected_page, &protected_apps, "document.cookie")
            else {
                panic!("protected page in AI task must ask");
            };
            assert!(prot_ask.action.contains("受保护") && prot_ask.detail.contains("隐私警告"), "{prot_ask:?}");
            assert!(!unscoped.is_protected_approved("com.alipay.iphoneclient"));

            let policy = ictl_tasks::PrivacyPolicy::default();
            let free = ictl_tasks::TaskPermit::test_free();
            let req = crate::protocol::Request::WebEval {
                target: "PID:9/1".into(),
                expression: "document.cookie".into(),
                timeout_ms: 1000,
            };
            let ictl_tasks::PrivacyGate::Check { pending, .. } = free.privacy_gate(&req, &policy, false) else {
                panic!("standalone Free WebEval must require privacy check");
            };
            let direct_denied = check_eval_gate(
                EvalGate::DirectGuarded(ictl_tasks::PageEvalPermit::test_permit(), pending),
                &protected_page,
                &protected_apps,
                "document.cookie",
            );
            assert!(
                matches!(direct_denied, Err(EvalError::Refused(crate::protocol::Response::Error { .. }))),
                "standalone non-exempt WebEval on protected host_bundle must be hard-denied: {direct_denied:?}"
            );
        });
    }

    #[test]
    fn eval_prompt_summarizes_expression_title_and_url_safely() {
        assert_eq!(summarize_snippet("  a\n\t\r  b  ", 10), "a b");
        assert_eq!(summarize_snippet("abcde", 5), "abcde");
        assert_eq!(summarize_snippet("abcde   ", 5), "abcde");
        assert_eq!(summarize_snippet("abcdef", 5), "abcde…");
        assert_eq!(summarize_snippet("abcde f", 5), "abcde…");
        assert_eq!(summarize_snippet("hi\x1b[31mred", 20), "hi [31mred");
        assert_eq!(summarize_snippet("   \n\t  ", 10), "");
        assert_eq!(format_page_desc(&page("PID:1", 1, "https://a.test", "T")), "T — https://a.test");
        assert_eq!(format_page_desc(&page("PID:1", 1, "", "Only Title")), "Only Title");
        assert_eq!(format_page_desc(&page("PID:1", 1, "https://only.url", "")), "https://only.url");
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            assert_eq!(format_page_desc(&page("PID:1", 1, "", "")), "untitled page");
        });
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

    #[test]
    fn resolve_eval_page_hides_protected_webviews_in_ambiguous_matches() {
        let app = |id: &str, name: &str, bundle: &str| App {
            id: id.into(),
            name: name.into(),
            bundle_id: bundle.into(),
            host: None,
            active: true,
        };
        let apps = [
            app("PID:1", "Safari", "com.apple.mobilesafari"),
            app("PID:2", "Alipay", "com.alipay.iphoneclient"),
            app("PID:3", "1Password", "com.1password.1password"),
        ];
        let safari1 = page("PID:1", 1, "https://docs.example.com/a", "Docs A");
        let safari2 = page("PID:1", 2, "https://docs.example.com/b", "Docs B");
        let alipay = page("PID:2", 7, "https://pay.alipay.com/secret-token-xyz", "Alipay Pay");
        let onepw = page("PID:3", 9, "https://vault.1password.com/secret-item", "Vault Item");
        let policy = ictl_tasks::PrivacyPolicy::default();
        let req = crate::protocol::Request::WebEval {
            target: "https".into(),
            expression: "document.title".into(),
            timeout_ms: 1000,
        };
        let free = ictl_tasks::TaskPermit::test_free();

        // 1. DirectGuarded (standalone MCP): 1 visible + 1 protected -> filters protected out and selects the 1 visible page.
        let mixed_one = [safari1.clone(), alipay.clone()];
        let ictl_tasks::PrivacyGate::Check { pending, .. } = free.privacy_gate(&req, &policy, false) else { panic!() };
        let picked = resolve_eval_page(
            &mixed_one,
            &apps,
            "https",
            &EvalGate::DirectGuarded(ictl_tasks::PageEvalPermit::test_permit(), pending),
            &policy,
        )
        .expect("single remaining visible page must resolve without leaking protected page");
        assert_eq!((picked.app_id.as_str(), picked.id), ("PID:1", 1));

        // 2. DirectGuarded: 2 visible + 1 protected -> lists ONLY visible pages + hidden count, ZERO protected URL/title/id.
        let mixed_two = [safari1.clone(), safari2.clone(), alipay.clone()];
        let ictl_tasks::PrivacyGate::Check { pending, .. } = free.privacy_gate(&req, &policy, false) else { panic!() };
        let Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) = resolve_eval_page(
            &mixed_two,
            &apps,
            "https",
            &EvalGate::DirectGuarded(ictl_tasks::PageEvalPermit::test_permit(), pending),
            &policy,
        ) else {
            panic!("expected refused ambiguous listing");
        };
        assert!(message.contains("Docs A") && message.contains("Docs B"), "{message}");
        assert!(
            !message.contains("secret-token-xyz") && !message.contains("Alipay") && !message.contains("PID:2/7"),
            "DirectGuarded Pick::Several leaked protected WebView: {message}"
        );
        assert!(message.contains("1") && (message.contains("受保护") || message.contains("protected")), "{message}");

        // 3. DirectGuarded: 0 visible + 2 protected -> no-match + hidden count, ZERO protected details.
        let only_prot = [alipay.clone(), onepw.clone()];
        let ictl_tasks::PrivacyGate::Check { pending, .. } = free.privacy_gate(&req, &policy, false) else { panic!() };
        let Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) = resolve_eval_page(
            &only_prot,
            &apps,
            "https",
            &EvalGate::DirectGuarded(ictl_tasks::PageEvalPermit::test_permit(), pending),
            &policy,
        ) else {
            panic!("expected refused no-match");
        };
        assert!(
            !message.contains("secret-token-xyz")
                && !message.contains("secret-item")
                && !message.contains("Alipay")
                && !message.contains("1Password"),
            "all-protected DirectGuarded leaked protected details: {message}"
        );
        assert!(message.contains("2"), "{message}");

        // 4. AI task (`EvalGate::Ask`): hides unapproved protected pages in both mixed & all-protected `Pick::Several`.
        let ts = ictl_tasks::Tasks::load(None);
        let (task, _) = ts.open("t", "test", Some("phone"), Vec::new(), None).unwrap();
        let Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) =
            resolve_eval_page(&mixed_one, &apps, "https", &EvalGate::Ask(&task), &policy)
        else {
            panic!("expected Ask ambiguous refusal");
        };
        assert!(message.contains("Docs A"), "{message}");
        assert!(
            !message.contains("secret-token-xyz") && !message.contains("Alipay") && !message.contains("PID:2/7"),
            "Ask Pick::Several leaked protected WebView: {message}"
        );
        assert!(message.contains("1"), "{message}");

        let Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) =
            resolve_eval_page(&only_prot, &apps, "https", &EvalGate::Ask(&task), &policy)
        else {
            panic!("expected Ask all-protected refusal");
        };
        assert!(
            !message.contains("secret-token-xyz")
                && !message.contains("secret-item")
                && !message.contains("PID:2/7")
                && !message.contains("PID:3/9"),
            "Ask all-protected Pick::Several leaked protected details: {message}"
        );

        // 5. Exempt (`EvalGate::Direct`): preserves full listing including protected pages.
        let Err(EvalError::Refused(crate::protocol::Response::Error { message, .. })) = resolve_eval_page(
            &mixed_one,
            &apps,
            "https",
            &EvalGate::Direct(ictl_tasks::PageEvalPermit::test_permit()),
            &policy,
        ) else {
            panic!("expected Direct ambiguous listing");
        };
        assert!(message.contains("Docs A") && message.contains("Alipay"), "{message}");
    }
}
