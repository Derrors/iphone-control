//! Control-page actions (`POST /api/…`) and update status (`GET /api/updates`), turned into daemon requests.

use std::path::Path;
use std::time::Duration;

use ictl_protocol::{self as protocol, Request, Response, TouchPhase};
use serde_json::{Value, json};

use super::{Ctx, routes};

/// The release cache belongs to the host user; process versions belong to this Viewer and socket.
pub(super) async fn updates(ctx: &Ctx) -> Result<Value, String> {
    // Sample before reading cached metadata: a check that finishes while this GET
    // awaits the daemon still needs one final poll to display its committed result.
    let checking = ctx.checking.try_lock().is_err();
    let lang = ictl_l10n::lang();
    let mut report = tokio::task::spawn_blocking(move || ictl_l10n::with_lang(lang, ictl_update::cached))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    ictl_update::report_daemon(&mut report, &ctx.socket).await;
    let mut v = json!(report);
    v["checking"] = json!(checking);
    v["check_error"] = json!(*ctx.check_error.lock().unwrap_or_else(|p| p.into_inner()));
    Ok(v)
}

/// Spawns one background update-check task at a time, preserving the caller's `X-Ictl-Lang` task-local scope
/// across `tokio::spawn` so `check_error` is localized to the requesting page's language.
pub(super) fn spawn_update_check<F, Fut>(ctx: &Ctx, run: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    if let Ok(guard) = ctx.checking.clone().try_lock_owned() {
        let error = ctx.check_error.clone();
        let lang = ictl_l10n::lang();
        tokio::spawn(ictl_l10n::scope(lang, async move {
            let result = run().await;
            *error.lock().unwrap_or_else(|p| p.into_inner()) = result.err();
            drop(guard);
        }));
    }
}

pub(super) async fn post(
    ctx: &Ctx,
    name: &str,
    b: &Value,
    device: Option<&str>,
    caller: routes::Caller,
) -> (u16, Value) {
    let conflict = |m: String| (409, json!({"ok": false, "message": m}));
    if name == "updates/check" {
        if !b.as_object().is_some_and(serde_json::Map::is_empty) {
            return (400, json!({"message": "Expected {}"}));
        }
        spawn_update_check(ctx, || async { ictl_update::check(false).await.map(|_| ()).map_err(|e| e.to_string()) });
        return (202, json!({"checking": true}));
    }
    // how much of an H.264 stream the page has read (see `ictl_video`)
    if name == "video/ack" {
        let ok = match (b["stream"].as_str(), b["bytes"].as_u64()) {
            (Some(id), Some(n)) => ctx.acks.report(id, n),
            _ => false,
        };
        return (if ok { 200 } else { 404 }, json!({"ok": ok}));
    }
    if name == "agent/tasks" {
        let prompt = b["prompt"].as_str().unwrap_or_default();
        let backend = b["agent"].as_str().unwrap_or("claude");
        // the apps the task is limited to (bundle IDs from the page's picker); absent or empty: no limit
        let apps: Vec<String> = match &b["apps"] {
            Value::Null => Vec::new(),
            Value::Array(a) if a.iter().all(Value::is_string) => {
                a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
            }
            _ => return (400, json!({"ok": false, "message": "apps must be a list of strings"})),
        };
        let mode = match &b["mode"] {
            Value::Null => protocol::ControlMode::Drive,
            Value::String(s) => match protocol::ControlMode::parse(s) {
                Some(m) => m,
                None => {
                    return (
                        400,
                        json!({"ok": false, "message": ictl_l10n::tr!("无效的控制模式：只支持 drive / dry_run / guide / read_only", "Invalid control mode: expected drive, dry_run, guide, or read_only")}),
                    );
                }
            },
            _ => return (400, json!({"ok": false, "message": "mode must be a string"})),
        };
        return match ctx.agents.start_with_mode(prompt, backend, &apps, mode, device).await {
            Ok(id) => (200, json!({"ok": true, "id": id})),
            Err(m) => conflict(m),
        };
    }
    if let Some(rest) = name.strip_prefix("agent/tasks/")
        && let Some((id, action)) = rest.split_once('/')
    {
        return match ctx.agents.control(id, action, b, caller.by, caller.pid).await {
            Ok(()) => {
                if action == "stop" {
                    ctx.close_task_mcp_sessions(Some(id), None).await;
                }
                (200, json!({"ok": true}))
            }
            Err(m) => conflict(m),
        };
    }
    // while a task runs the daemon refuses switching devices, signing and acting (unless the user took over), and
    // says why; the page shows that message
    if name == "select" {
        let Some(device) = b["device"].as_str() else { return (400, json!({"ok": false, "message": "bad action"})) };
        let v = run_action(
            &ctx.socket,
            &Request::SelectDevice { device: device.to_owned(), source: Some("viewer".into()) },
            None,
            SHORT,
        )
        .await;
        // the page follows the device it picked (including an offline pre-selected UDID)
        if v["ok"] == true
            && let Ok(s) = ictl_protocol::daemon_snapshot(&ctx.socket).await
        {
            let next = s.device.map(|d| d.udid).or(s.pinned).unwrap_or_default();
            if !next.is_empty() {
                *ctx.udid.lock().unwrap_or_else(|p| p.into_inner()) = next;
            }
        }
        return (200, v);
    }
    let udid = device.map(str::to_owned).unwrap_or_else(|| ctx.udid());
    // not known yet (the daemon wasn't up when this started): no device check rather than one that always fails
    let udid = Some(udid.as_str()).filter(|u| !u.is_empty());
    if name == "sign" {
        // signing for the page's device: refused if the daemon has moved on to another one
        return (200, run_action(&ctx.socket, &Request::Resign { force: true }, udid, SHORT).await);
    }
    let Some(req) = action(name, b) else { return (400, json!({"ok": false, "message": "bad action"})) };
    if matches!(req, Request::TapElement { .. } | Request::Keys { .. }) {
        // The daemon resolves named elements and live keystrokes strictly on the device the page is viewing.
        let Some(target) = device.map(str::trim).filter(|id| !id.is_empty()) else {
            return conflict(ictl_l10n::tr!("请先选择设备", "Select a device first.").into());
        };
        return (200, run_action(&ctx.socket, &req, Some(target), SHORT).await);
    }
    let positional = matches!(
        req,
        Request::Tap { .. }
            | Request::LongPress { .. }
            | Request::Swipe { .. }
            | Request::Touch { phase: TouchPhase::Down | TouchPhase::Move | TouchPhase::Up, .. }
    );
    if positional {
        let (Some(target), Some(view)) = (device, b["view"].as_str().filter(|id| !id.is_empty())) else {
            return conflict(
                ictl_l10n::tr!("画面已变化，请刷新后重试", "Display changed. Refresh the viewer and try again.").into(),
            );
        };
        let reply = protocol::call_in_view(&ctx.socket, &req, Some(SHORT), target, view).await;
        return (200, action_result(&req, reply));
    }
    (200, run_action(&ctx.socket, &req, udid, SHORT).await)
}

/// Maps a page action to the daemon request it stands for
pub(super) fn action(name: &str, b: &Value) -> Option<Request> {
    let num = |k: &str| b.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
    let text = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_owned);
    Some(match name {
        "tap" => Request::Tap { x: num("x")?, y: num("y")?, count: 1 },
        "long_press" => Request::LongPress { x: num("x")?, y: num("y")?, seconds: num("seconds")?.clamp(0.3, 5.0) },
        "swipe" => Request::Swipe {
            from: (num("x1")?, num("y1")?),
            to: (num("x2")?, num("y2")?),
            seconds: num("seconds")?.clamp(0.05, 3.0),
            hold: 0.0,
        },
        "type" => {
            Request::TypeText { text: text("text")?, submit: b.get("submit").and_then(Value::as_bool).unwrap_or(false) }
        }
        "keys" => {
            let arr = b.get("keys")?.as_array()?;
            if !(1..=protocol::MAX_KEYS).contains(&arr.len()) {
                return None;
            }
            let keys: Vec<protocol::KeyChord> = arr
                .iter()
                .map(|item| serde_json::from_value::<protocol::KeyChord>(item.clone()).ok())
                .collect::<Option<Vec<_>>>()?;
            if !keys.iter().all(protocol::KeyChord::is_valid) {
                return None;
            }
            Request::Keys { keys }
        }
        "button" => Request::PressButton { button: text("button")? },
        "touch" => Request::Touch {
            phase: match b.get("phase")?.as_str()? {
                "prepare" => TouchPhase::Prepare,
                "down" => TouchPhase::Down,
                "move" => TouchPhase::Move,
                "up" => TouchPhase::Up,
                _ => return None,
            },
            x: num("x").unwrap_or(0.0),
            y: num("y").unwrap_or(0.0),
        },
        "launch_app" => Request::LaunchApp { app: text("app")?.trim().to_owned() },
        "terminate_app" => Request::TerminateApp { app: text("app")?.trim().to_owned() },
        "open_url" => Request::OpenUrl { url: text("url")?.trim().to_owned() },
        "tap_element" | "wait_for" => {
            let selector = selector_of(b)?;
            let text = match b.get("text") {
                Some(v) => v.as_str()?.to_owned(),
                None => String::new(),
            };
            if text.is_empty() && !selector.has_structure() {
                return None;
            }
            if name == "tap_element" {
                let index = match b.get("index") {
                    Some(v) => usize::try_from(v.as_u64()?).ok()?,
                    None => 0,
                };
                Request::TapElement { text, index, max_age_ms: 0, scroll: None, selector, method: Default::default() }
            } else {
                let timeout = if b.get("timeout").is_some() { num("timeout")? } else { 5.0 };
                let timeout_ms = (timeout.clamp(0.5, 30.0) * 1000.0) as u64;
                match b.get("state") {
                    None => Request::WaitFor { text, timeout_ms, selector },
                    Some(v) => match v.as_str()? {
                        "appeared" => Request::WaitFor { text, timeout_ms, selector },
                        "disappeared" => Request::WaitForDisappearance { text, timeout_ms, selector },
                        _ => return None,
                    },
                }
            }
        }
        _ => return None,
    })
}

fn selector_of(b: &Value) -> Option<protocol::ElementSelector> {
    let field = |key: &str| match b.get(key) {
        None => Some(""),
        Some(v) => v.as_str(),
    };
    let kind = field("kind")?.trim();
    let id = field("id")?;
    let mode = match b.get("match").map_or(Some("auto"), Value::as_str)? {
        "exact" => protocol::MatchMode::Exact,
        "contains" => protocol::MatchMode::Contains,
        "auto" => protocol::MatchMode::Auto,
        _ => return None,
    };
    Some(protocol::ElementSelector {
        kind: (!kind.is_empty()).then(|| kind.to_owned()),
        id: (!id.is_empty()).then(|| id.to_owned()),
        mode,
        within: protocol::ElementSelector::scope_arg("within", b.get("within")).ok()?,
        within_kind: protocol::ElementSelector::scope_arg("within_kind", b.get("within_kind")).ok()?,
    })
}

/// Sends one action to the daemon; `udid` limits it to the viewer's device (see the module docs)
/// How long a page action may take; signing and installing WDA has its own, longer limit in the daemon
pub(super) const SHORT: Duration = Duration::from_secs(120);

/// An action from the page: the person sees the screen ([`protocol::WATCHED`])
async fn run_action(socket: &Path, req: &Request, udid: Option<&str>, timeout: Duration) -> Value {
    action_result(req, protocol::call_watched(socket, req, Some(req.client_timeout(timeout)), udid).await)
}

pub(super) fn action_result(req: &Request, result: Result<Response, impl std::fmt::Display>) -> Value {
    match result {
        // tapping by text that found nothing is an ordinary answer for the agent, a failure for the page
        Ok(Response::Text { text, outcome, .. }) => {
            let missed = matches!(req, Request::TapElement { .. }) && outcome.is_some_and(|o| o.tapped_nothing);
            json!({"ok": !missed, "message": text})
        }
        Ok(Response::Image { caption, .. }) => json!({"ok": true, "message": caption}),
        Ok(Response::Error { message, retry_as_gesture, .. }) => json!({"ok": false, "message": message,
            "retry_as_gesture": retry_as_gesture && matches!(req, Request::Touch { phase: TouchPhase::Down, .. })}),
        Err(e) => json!({"ok": false, "message": e.to_string()}),
    }
}
