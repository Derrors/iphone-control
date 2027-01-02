//! A logged-in request, by its method and path: the page, the API, the picture and task streams, `/mcp`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::server::{BodyError, ConnState, Reply, RequestBody, json_reply, read_body, reply, reply_with};
use super::{
    Ctx, Head, MAX_BODY, Pass, Request, Response, SHORT, action_allowed, agent, api::*, auth, peer, percent_decode,
    post, protocol, task_events_id, task_export_id, updates,
};

pub(super) async fn route(
    ctx: Arc<Ctx>,
    conn: Arc<ConnState>,
    head: Head,
    parts: http::request::Parts,
    body: RequestBody,
    pass: Pass,
) -> Reply {
    let path = head.path.as_str();
    match (head.method.as_str(), path) {
        ("GET", "/") => {
            let csp = ctx.page_csp.clone();
            let extra = [("Content-Security-Policy", csp.as_str()), ("Vary", "Accept-Encoding")];
            // compressed once at start; a page loaded over a slow link (the LAN, a remote viewer) comes 3 times faster
            if head.gzip && !ctx.page_gz.is_empty() {
                let extra = [extra[0], extra[1], ("Content-Encoding", "gzip")];
                return reply_with(200, "text/html; charset=utf-8", ctx.page_gz.clone(), &extra);
            }
            reply_with(200, "text/html; charset=utf-8", ctx.page.clone(), &extra)
        }
        ("GET", "/stream" | "/video") => {
            let feed = match head.query("feed").filter(|id| !id.is_empty() && id.len() <= 80) {
                Some(id) => match super::FeedGuard::register(&ctx, id) {
                    Some(g) => Some(g),
                    None => return reply(409, "text/plain", "duplicate stream"),
                },
                None => None,
            };
            super::stream::picture(ctx, &head, feed).await
        }
        ("GET", "/api/events") => super::stream::state_events(ctx, &head, &pass),
        ("GET", p) if task_events_id(p).is_some() => {
            let id = task_events_id(p).unwrap_or_default();
            match protocol::task_events(&ctx.socket, id).await {
                Ok(stream) => super::stream::events(&head, stream),
                Err(m) => json_reply(404, &json!({"message": m})),
            }
        }
        ("GET", p) if task_export_id(p).is_some() => {
            let raw_id = task_export_id(p).unwrap_or_default();
            export_task(&ctx, raw_id).await
        }
        ("GET", p) if p.starts_with("/api/") => {
            let v = match &p[5..] {
                // always an answer: the page falls back to its offline demo when this one fails
                "info" => {
                    if head.query("feed_only").as_deref() == Some("1")
                        && let Some(id) = head.query("feed")
                    {
                        Ok(json!({ "feed_open": ctx.feeds.lock().unwrap_or_else(|p| p.into_inner()).contains(&id) }))
                    } else {
                        let mut v =
                            info(&ctx).await.unwrap_or_else(|m| json!({"width": null, "height": null, "warning": m}));
                        if let Some(id) = head.query("feed") {
                            v["feed_open"] = json!(ctx.feeds.lock().unwrap_or_else(|p| p.into_inner()).contains(&id));
                        }
                        // the task list, for a page that wants to pick up a task under way: with this poll instead of
                        // one of its own (absent when it couldn't be read: the page asks again next time)
                        if head.query("tasks").as_deref() == Some("1")
                            && let Ok(t) = protocol::task_list(&ctx.socket).await
                        {
                            v["tasks"] = json!(t);
                        }
                        // who the page is logged in as: a read-only token hides what it can't do
                        if let Some(w) = &pass.who {
                            v["login"] = json!({"name": w.name, "role": w.role.name()});
                        }
                        Ok(v)
                    }
                }
                "updates" => updates(&ctx).await,
                "daemon" => daemon(&ctx).await,
                "status" => status(&ctx, head.device.as_deref()).await,
                "devices" => devices(&ctx).await,
                "apps" => apps(&ctx, head.query("system").is_some_and(|v| v == "1"), head.device.as_deref()).await,
                "elements" => {
                    if !super::side_effect_get_allowed(&head, &pass) {
                        return reply(403, "text/plain", "forbidden");
                    }
                    elements(&ctx, &head.query("filter").unwrap_or_default(), pass.watches(), head.device.as_deref())
                        .await
                }
                "alert" => alert(&ctx, head.device.as_deref()).await,
                "agent/backends" => Ok(json!({"backends": agent::backends()})),
                // every task the daemon knows, also those started elsewhere (`iphone-control task run`)
                "agent/tasks" => protocol::task_list(&ctx.socket).await.map(|t| json!({"tasks": t})),
                _ => return reply(404, "text/plain", "not found"),
            };
            match v {
                Ok(v) => json_reply(200, &v),
                Err(m) => json_reply(502, &json!({"message": m})),
            }
        }
        ("POST", "/api/agent/tasks/open" | "/api/agent/tasks/finish") => {
            let b = match action_body(&ctx, &head, &pass, body).await {
                Ok(b) => b,
                Err(answered) => return *answered,
            };
            if head.path == "/api/agent/tasks/open" {
                let who = pass.who.as_ref().map_or("remote", |w| w.name.as_str()).to_owned();
                return super::stream::open_task(&ctx, &head, &b, &who).await;
            }
            let Some(token) = &head.task_token else {
                let m = ictl_l10n::tr!("结束任务要带任务口令", "Ending a task needs its token");
                return json_reply(400, &json!({"ok": false, "message": m}));
            };
            let req = Request::TaskFinish {
                ok: b["ok"].as_bool().unwrap_or(true),
                summary: b["summary"].as_str().unwrap_or_default().to_owned(),
            };
            let r = protocol::as_task(Some(token.clone()), None, protocol::call(&ctx.socket, &req, Some(SHORT))).await;
            let (code, v) = match r {
                Ok(Response::Text { .. }) => {
                    ctx.close_task_mcp_sessions(pass.task_id.as_deref(), Some(token)).await;
                    (200, json!({"ok": true}))
                }
                Ok(Response::Error { message, .. }) => (409, json!({"ok": false, "message": message})),
                Ok(Response::Image { caption, .. }) => (409, json!({"ok": false, "message": caption})),
                Err(e) => (502, json!({"ok": false, "message": e.to_string()})),
            };
            json_reply(code, &v)
        }
        ("GET" | "POST" | "DELETE", "/mcp") if ctx.mcp.is_some() => {
            // a browser says where it comes from: only the page itself. Other clients send no Origin
            if head.origin.as_deref().is_some_and(|o| !ctx.access.origin_allowed(o, ctx.port, ctx.tls.is_some())) {
                return reply(403, "text/plain", "forbidden");
            }
            // a length or chunked, not both (a request read two ways is how requests are smuggled past proxies),
            // and no other transfer coding
            if head.chunked && (head.content_length.is_some() || !head.transfer_chunked_only) {
                return reply(400, "text/plain", "bad request");
            }
            if head.method == "POST" && head.content_length.is_none() && !head.chunked {
                return reply(411, "text/plain", "length required");
            }
            if head.content_length.is_some_and(|n| n > super::mcp::MAX_BODY) {
                return reply(413, "text/plain", "too large");
            }
            let body = match read_body(body, super::mcp::MAX_BODY, super::server::BODY_TIMEOUT).await {
                Ok(b) => b,
                Err(BodyError::TooLarge) => return reply(413, "text/plain", "too large"),
                Err(BodyError::Broken) => return reply(400, "text/plain", "bad body"),
            };
            let svc = ctx.mcp.as_ref().expect("checked above");
            let mut parts = parts;
            let req_session_id = parts.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
            let session_guard = if !pass.agent
                && let Some(who) = &pass.who
            {
                ctx.prune_mcp_principals_if_reloaded();
                parts.extensions.insert(ictl_mcp::Principal(who.principal.clone()));
                true
            } else {
                false
            };
            let task_bound = head.task_token.is_some() || pass.task_id.is_some();
            if task_bound && let Some(ref sid) = req_session_id {
                ctx.bind_task_mcp_session(sid, pass.task_id.as_deref(), head.task_token.as_deref()).await;
            }
            let resp = super::mcp::serve(svc, parts, body, session_guard).await;
            if task_bound {
                let sid = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
                    .or(req_session_id);
                if let Some(sid) = sid {
                    // Atomically bind against `BoundedSessionManager`'s closed-task tombstones: if the task finished
                    // or was stopped while `/mcp` was running, `bind_task_mcp_session` refuses to record an orphan
                    // mapping and immediately closes `sid` (S4).
                    ctx.bind_task_mcp_session(&sid, pass.task_id.as_deref(), head.task_token.as_deref()).await;
                }
            }
            resp
        }
        ("POST", p) if p.starts_with("/api/") => {
            let b = match action_body(&ctx, &head, &pass, body).await {
                Ok(b) => b,
                Err(answered) => return *answered,
            };
            // controlling a task: who, for its log, and which local process (the daemon refuses the task's agent)
            let caller = if p.starts_with("/api/agent/tasks/") {
                Caller::of(&conn, pass.who.as_ref()).await
            } else {
                Caller::default()
            };
            let (code, v) = post(&ctx, &p[5..], &b, head.device.as_deref(), caller).await;
            json_reply(code, &v)
        }
        _ => reply(404, "text/plain", "not found"),
    }
}

/// `GET /api/agent/tasks/<id>/export`: renders a strictly redacted, self-contained offline HTML audit report (`2A-3`).
///
/// Allowed for `Operate` and `View` logins (refused for AI task tokens via [`super::head::Pass::may`]). Rejects active
/// tasks with `409 Conflict`, falls back to `<data_dir>/tasks/<id>.jsonl` when rotated out or daemon unreachable, and
/// explicitly preserves the request's `X-Ictl-Lang` inside `spawn_blocking`.
async fn export_task(ctx: &Arc<Ctx>, raw_id: &str) -> Reply {
    const EXPORT_STREAM_TIMEOUT: Duration = Duration::from_secs(15);
    let id = percent_decode(raw_id);
    if !ictl_tasks::replay::is_valid_task_id(&id) {
        return json_reply(400, &json!({"ok": false, "message": ictl_l10n::tr!("无效的任务 ID", "Invalid task ID")}));
    }

    let mut report_opt: Option<ictl_tasks::replay::TaskReplayReport> = None;
    let mut stream_incomplete = false;
    if let Ok(list) = protocol::task_list(&ctx.socket).await
        && let Some(info) = list.into_iter().find(|t| t.id == id)
    {
        if info.active() {
            return json_reply(
                409,
                &json!({
                    "ok": false,
                    "message": ictl_l10n::tr!(
                        "任务还在进行中，结束后才能导出审计报告",
                        "Task is still running; wait for it to finish before exporting the audit report"
                    )
                }),
            );
        }
        if let Ok(mut stream) = protocol::task_events(&ctx.socket, &id).await {
            let mut events = Vec::new();
            let drained = tokio::time::timeout(EXPORT_STREAM_TIMEOUT, async {
                while let Some(ev) = stream.next_event().await.map_err(|_| 499u16)? {
                    if events.len() >= ictl_tasks::replay::MAX_REPLAY_EVENTS {
                        return Err(413u16);
                    }
                    let done = ev.event == "done";
                    events.push(ev);
                    if done {
                        return Ok(());
                    }
                }
                // the stream ended before its terminal `done`: the connection may have been cut mid-report
                Err(499u16)
            })
            .await;
            match drained {
                Ok(Ok(())) => match ictl_tasks::replay::TaskReplayReport::from_events(&events, info.ended) {
                    Ok(rep) => report_opt = Some(rep),
                    Err(ictl_tasks::replay::ReplayError::TooLarge { .. }) => {
                        return json_reply(
                            413,
                            &json!({"ok": false, "message": ictl_l10n::tr!("任务日志超出导出上限", "Task log exceeded export size limit")}),
                        );
                    }
                    Err(e) => {
                        return json_reply(502, &json!({"ok": false, "message": e.to_string()}));
                    }
                },
                Ok(Err(413)) => {
                    return json_reply(
                        413,
                        &json!({"ok": false, "message": ictl_l10n::tr!("任务日志超出导出上限", "Task log exceeded export size limit")}),
                    );
                }
                Ok(Err(_)) => stream_incomplete = true,
                Err(_) => {
                    return json_reply(
                        504,
                        &json!({"ok": false, "message": ictl_l10n::tr!("读取任务事件流超时", "Timed out reading task event stream")}),
                    );
                }
            }
        }
    }

    let lang = ictl_l10n::lang();
    let offline_path = ctx.data_dir.join("tasks").join(format!("{id}.jsonl"));
    let rendered = tokio::task::spawn_blocking(move || {
        ictl_l10n::with_lang(lang, || {
            let report = match report_opt {
                Some(r) => r,
                None => match std::fs::symlink_metadata(&offline_path) {
                    Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                        match ictl_tasks::replay::TaskReplayReport::from_jsonl_file(&offline_path) {
                            Ok(r) => {
                                if r.task.active() {
                                    // the log itself ends before its terminal event: an "ended" attachment would lie
                                    return Err((
                                        502u16,
                                        ictl_l10n::tr!(
                                            "任务日志在结束事件前就断了，导出的报告会不完整",
                                            "The task log ends before its terminal event; the report would be incomplete"
                                        )
                                        .to_owned(),
                                    ));
                                }
                                r
                            }
                            Err(ictl_tasks::replay::ReplayError::TooLarge { .. }) => {
                                return Err((
                                    413u16,
                                    ictl_l10n::tr!("任务日志超出导出上限", "Task log exceeded export size limit")
                                        .to_owned(),
                                ));
                            }
                            Err(e) => return Err((502u16, e.to_string())),
                        }
                    }
                    _ => {
                        if stream_incomplete {
                            return Err((
                                502u16,
                                ictl_l10n::tr!(
                                    "任务事件流中途断开了，本地也没有完整日志",
                                    "The task event stream ended early and no complete local log is available"
                                )
                                .to_owned(),
                            ));
                        }
                        return Err((404u16, ictl_l10n::tr!("没有这个任务", "No such task").to_owned()));
                    }
                },
            };
            // Viewer exports are unconditionally secondary-redacted (never expose `--raw` over HTTP).
            Ok(ictl_tasks::report::render_html(&report, true))
        })
    })
    .await;

    let html = match rendered {
        Ok(Ok(html)) => html,
        Ok(Err((code, msg))) => return json_reply(code, &json!({"ok": false, "message": msg})),
        Err(e) => return json_reply(500, &json!({"ok": false, "message": e.to_string()})),
    };

    let disposition = format!("attachment; filename=\"task-{id}-report.html\"");
    // `server::with_headers` already attaches `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`,
    // `X-Frame-Options: DENY`, and `Referrer-Policy: no-referrer`; only add export-specific headers here.
    reply_with(
        200,
        "text/html; charset=utf-8",
        html,
        &[
            ("Content-Disposition", disposition.as_str()),
            ("Content-Security-Policy", ictl_tasks::report::REPORT_CSP_HEADER),
        ],
    )
}

/// An action's JSON body (`POST /api/…`), once it may be sent from where it comes ([`action_allowed`]); otherwise
/// the answer (refused, too large, not JSON)
async fn action_body(ctx: &Ctx, head: &Head, pass: &Pass, body: RequestBody) -> Result<Value, Box<Reply>> {
    if !action_allowed(head, &ctx.access, ctx.port, ctx.tls.is_some(), pass.program()) {
        return Err(Box::new(reply(403, "text/plain", "forbidden")));
    }
    if head.content_length.unwrap_or(0) > MAX_BODY {
        return Err(Box::new(reply(413, "text/plain", "too large")));
    }
    let bad = || Box::new(json_reply(400, &json!({"ok": false, "message": "bad request"})));
    let bytes = match read_body(body, MAX_BODY, super::server::BODY_TIMEOUT).await {
        Ok(b) => b,
        Err(BodyError::TooLarge) => return Err(Box::new(reply(413, "text/plain", "too large"))),
        Err(BodyError::Broken) => return Err(bad()),
    };
    serde_json::from_slice::<Value>(&bytes).map_err(|_| bad())
}

/// Who controls a task from the page: the token's name for its log, and the local process when it is one
#[derive(Default)]
pub(super) struct Caller {
    pub by: String,
    pub pid: Option<u32>,
}

impl Caller {
    /// `who`: the token it logged in with, by name in the task's log
    async fn of(conn: &ConnState, who: Option<&auth::Who>) -> Self {
        let (peer, local) = (conn.peer, conn.local);
        // reads every process's open files: not on the runtime's threads
        let pid = tokio::task::spawn_blocking(move || peer::local_client(peer, local)).await.ok().flatten();
        let mut by = who.map_or_else(|| "viewer".to_owned(), |w| format!("viewer:{}", w.name));
        if !peer.ip().to_canonical().is_loopback() {
            by = format!("{by} {}", peer.ip());
        }
        Self { by, pid }
    }
}
