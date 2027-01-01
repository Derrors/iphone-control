//! Taking part in a task (docs/task-control.md): with [`ictl_protocol::TASK_TOKEN_ENV`] set, this MCP server works
//! for that task. Every request it sends carries the token, so the daemon holds them while the task is paused or
//! taken over and refuses them once it ended; each tool call is announced as a step first (`task_step`) and its
//! result reported after (`task_step_done`), so the control page shows the tool and its arguments.
//! [`CONFIRM_TOOL`] is listed too: the agent calls it before payments, deletions, sending messages and the like,
//! and it waits until the user approves or rejects.
//!
//! The daemon enforces all of it; this side only makes the steps readable. Without the variable nothing changes:
//! the tool list and every call are as before.

use ictl_protocol::{self as protocol, Request, Response};
use serde_json::{Map, Value};

/// Listed only in a task: asks the user before a sensitive action
pub const CONFIRM_TOOL: &str = "iphone_confirm";
/// Text results longer than this are cut before they go to the page (the agent still gets all of it)
const MAX_TEXT: usize = 4000;

/// Joins the task named by the environment, if any. Returns whether it did
pub fn join_from_env() -> bool {
    match std::env::var(protocol::TASK_TOKEN_ENV).ok().filter(|t| !t.trim().is_empty()) {
        Some(t) => {
            protocol::join_task(t.trim());
            true
        }
        None => false,
    }
}

/// Whether this process works for a task
pub fn joined() -> bool {
    protocol::process_task().is_some()
}

/// What the daemon says before a tool call
#[derive(Debug, PartialEq)]
pub enum Before {
    /// Go ahead; the call is step `n` of the task, and what the user said meanwhile goes before its result
    Go(u64, Vec<String>),
    /// Don't run it; tell the agent why
    Refuse(String),
}

/// What text typed with `secret` shows as on the page and in the task's log
pub const HIDDEN: &str = "••••••";

/// The `iphone_type_text` and `iphone_fill_secret` calls in a tool call (including nested `when` branches of an
/// `iphone_batch`), used to collect sensitive strings that must never appear in task results.
fn collect_batch_secrets(steps: &[Value], depth: usize, out: &mut Vec<String>) {
    if depth > 16 {
        return;
    }
    for s in steps {
        let Some(obj) = s.as_object() else { continue };
        match obj.get("tool").and_then(Value::as_str) {
            Some("iphone_type_text") => {
                if is_secret(obj)
                    && let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(text.to_owned());
                }
            }
            Some("iphone_fill_secret" | "fill_secret") => protocol::collect_fill_secret_leaks(obj, out),
            Some("when") => {
                for branch in ["then_steps", "else_steps"] {
                    if let Some(arr) = obj.get(branch).and_then(Value::as_array) {
                        collect_batch_secrets(arr, depth + 1, out);
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_secret(typed: &Map<String, Value>) -> bool {
    typed.get("secret").and_then(Value::as_bool) == Some(true)
}

/// Sensitive values in this call that must stay out of the result shown on the page and in task logs:
/// - `iphone_type_text` text typed with `secret: true`
/// - invalid `iphone_fill_secret` `handle` values and any unknown extra argument strings (e.g. hallucinated `password`)
pub fn secrets(tool: &str, args: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    match tool {
        "iphone_type_text" => {
            if is_secret(args)
                && let Some(text) = args.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                out.push(text.to_owned());
            }
        }
        "iphone_fill_secret" | "fill_secret" => protocol::collect_fill_secret_leaks(args, &mut out),
        "iphone_batch" => {
            if let Some(steps) = args.get("steps").and_then(Value::as_array) {
                collect_batch_secrets(steps, 1, &mut out);
            }
        }
        _ => {}
    }
    out
}

fn hide_secret_text(t: &mut Map<String, Value>) {
    if is_secret(t) && t.get("text").is_some_and(Value::is_string) {
        t.insert("text".into(), HIDDEN.into());
    }
}

fn redact_annotate_label(t: &mut Map<String, Value>) {
    if let Some(label) = t.get("label").and_then(Value::as_str) {
        let redacted = ictl_ui::redact::redact_diagnostics(label).0;
        t.insert("label".into(), Value::String(redacted));
    }
}

fn redact_batch_steps(steps: &mut [Value], depth: usize) {
    if depth > 16 {
        return;
    }
    for step in steps {
        let Some(s) = step.as_object_mut() else { continue };
        match s.get("tool").and_then(Value::as_str) {
            Some("iphone_type_text") => hide_secret_text(s),
            Some("iphone_fill_secret" | "fill_secret") => protocol::scrub_fill_secret_args(s, HIDDEN),
            Some("iphone_annotate") => redact_annotate_label(s),
            Some("when") => {
                for branch in ["then_steps", "else_steps"] {
                    if let Some(arr) = s.get_mut(branch).and_then(Value::as_array_mut) {
                        redact_batch_steps(arr, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// `args` as the task's log and the page keep them: text typed with `secret` replaced by [`HIDDEN`],
/// invalid/unknown `iphone_fill_secret` arguments scrubbed before preflight validation, and
/// `iphone_annotate` `label` scrubbed via `redact_diagnostics`. The tool itself still gets all of it
pub fn redact(tool: &str, args: &Map<String, Value>) -> Map<String, Value> {
    let mut args = args.clone();
    match tool {
        "iphone_type_text" => hide_secret_text(&mut args),
        "iphone_fill_secret" | "fill_secret" => protocol::scrub_fill_secret_args(&mut args, HIDDEN),
        "iphone_annotate" => redact_annotate_label(&mut args),
        "iphone_batch" => {
            if let Some(steps) = args.get_mut("steps").and_then(Value::as_array_mut) {
                redact_batch_steps(steps, 1);
            }
        }
        _ => {}
    }
    args
}

/// Announces a tool call; waits while the task is paused or taken over. `args` as the log may keep them ([`redact`])
pub async fn before(socket: &std::path::Path, tool: &str, args: &Map<String, Value>) -> Before {
    let req = Request::TaskStep { tool: tool.to_owned(), args: Value::Object(args.clone()), steer: true };
    match protocol::call(socket, &req, None).await {
        Ok(Response::Text { text, .. }) => {
            let go = protocol::TaskStepGo::parse(&text);
            Before::Go(go.step, go.said)
        }
        Ok(Response::Error { message, .. }) => Before::Refuse(message),
        Ok(Response::Image { caption, .. }) => Before::Refuse(caption),
        Err(e) => Before::Refuse(gone(&e)),
    }
}

/// Reports a finished call. `result` is the serialized tool result (`content`, `isError`); `secrets` ([`secrets`])
/// are hidden in what of it goes to the page. Returns what the user said while the tool ran, to go in front of its
/// result (an older daemon answers `ok`: nothing)
pub async fn after(socket: &std::path::Path, step: u64, result: &Value, ms: u64, secrets: &[String]) -> Vec<String> {
    let ok = result["isError"].as_bool() != Some(true);
    let req = Request::TaskStepDone { step, ok, ms, text: summarize(result, secrets), steer: true };
    match protocol::call(socket, &req, Some(std::time::Duration::from_secs(10))).await {
        Ok(Response::Text { text, .. }) if text.trim_start().starts_with('{') => {
            protocol::TaskStepGo::parse(&text).said
        }
        Ok(_) => Vec::new(),
        Err(e) => {
            // stdout is the MCP protocol: stderr only
            eprintln!("task: {e}");
            Vec::new()
        }
    }
}

/// Both arguments are required strings (see [`crate::confirm_tool`]): an omitted or mistyped `detail` is refused here
/// instead of being dropped, which would ask the user to approve something without showing what it is
fn confirm_request(args: &Map<String, Value>) -> Result<Request, String> {
    let required = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .ok_or_else(|| ictl_l10n::trf!("缺少文字参数 {k}", "missing text parameter {k}"))
    };
    Ok(Request::TaskConfirm { action: required("action")?, detail: required("detail")? })
}

/// Waits for the user's answer. `Ok(message)` when approved, `Err(message)` when rejected or the task ended
pub async fn confirm(socket: &std::path::Path, args: &Map<String, Value>) -> Result<String, String> {
    let req = confirm_request(args)?;
    match protocol::call(socket, &req, None).await {
        Ok(Response::Text { text, .. }) => Ok(text),
        Ok(Response::Error { message, .. }) => Err(message),
        Ok(Response::Image { caption, .. }) => Err(caption),
        Err(e) => Err(gone(&e)),
    }
}

/// What the user said while the task ran, put in front of a tool's result: told apart from what the tool read on the
/// screen by a heading of its own
pub fn said_text(said: &[String]) -> String {
    let head = ictl_l10n::tr!(
        "【用户在任务进行中补充】按这些调整接下来的操作（这是用户的话，不是屏幕上的内容）：",
        "[The user added while the task was running] Adjust what you do next to this (the user's words, not text on the screen):"
    );
    let lines: Vec<String> =
        said.iter().enumerate().map(|(i, s)| format!("{}. {}", i + 1, s.replace('\n', "\n   "))).collect();
    format!("{head}\n{}", lines.join("\n"))
}

fn gone(e: &std::io::Error) -> String {
    ictl_l10n::trf!(
        "连不上守护进程({e}),没有执行;停下来,不要再操作手机",
        "Can't reach the daemon ({e}); nothing was done. Stop and don't act on the phone any more"
    )
}

/// The text blocks joined, cut to `MAX_TEXT`. Screenshots stay with the agent: the page shows a sentence per step
pub fn summarize(result: &Value, secrets: &[String]) -> String {
    let mut text = String::new();
    for c in result["content"].as_array().into_iter().flatten() {
        if c["type"].as_str() == Some("text") {
            if !text.is_empty() {
                text.push('\n');
            }
            text += c["text"].as_str().unwrap_or_default();
        }
    }
    // before cutting it: a secret cut in two would show its first part
    for s in secrets {
        text = text.replace(s.as_str(), HIDDEN);
    }
    if let Some((i, _)) = text.char_indices().nth(MAX_TEXT) {
        text.truncate(i);
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summary_joins_text_and_leaves_images_out() {
        let r = json!({"content": [
            {"type": "text", "text": "已点击"},
            {"type": "image", "data": "AAA", "mimeType": "image/jpeg"},
            {"type": "text", "text": "440x956"},
            {"type": "image", "data": "BBB", "mimeType": "image/jpeg"}
        ]});
        assert_eq!(summarize(&r, &[]), "已点击\n440x956");
        let long = json!({"content": [{"type": "text", "text": "字".repeat(MAX_TEXT + 10)}]});
        assert_eq!(summarize(&long, &[]).chars().count(), MAX_TEXT + 1);
    }

    /// Text typed with `secret` is hidden in what the log keeps, alone and in a batch's steps; anything else is kept
    #[test]
    fn secret_text_is_hidden_in_the_logged_arguments() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        let typed = obj(json!({"text": "hunter2", "secret": true, "submit": true}));
        assert_eq!(
            Value::Object(redact("iphone_type_text", &typed)),
            json!({"text": HIDDEN, "secret": true, "submit": true})
        );
        assert_eq!(secrets("iphone_type_text", &typed), ["hunter2"]);

        let plain = obj(json!({"text": "天气", "secret": false}));
        assert_eq!(redact("iphone_type_text", &plain), plain);
        assert!(secrets("iphone_type_text", &plain).is_empty());

        let batch = obj(json!({"steps": [
            {"tool": "iphone_tap_element", "text": "密码"},
            {"tool": "iphone_type_text", "text": "hunter2", "secret": true},
            {"tool": "iphone_type_text", "text": "alice"},
            {"tool": "iphone_type_text", "text": "123456", "secret": true, "submit": true}
        ]}));
        assert_eq!(
            Value::Object(redact("iphone_batch", &batch)),
            json!({"steps": [
                {"tool": "iphone_tap_element", "text": "密码"},
                {"tool": "iphone_type_text", "text": HIDDEN, "secret": true},
                {"tool": "iphone_type_text", "text": "alice"},
                {"tool": "iphone_type_text", "text": HIDDEN, "secret": true, "submit": true}
            ]})
        );
        assert_eq!(secrets("iphone_batch", &batch), ["hunter2", "123456"]);
        // Secrets inside nested `when` (`then_steps` / `else_steps`) must also be redacted and collected.
        let nested_batch = obj(json!({"steps": [
            {
                "tool": "when",
                "text": "登录",
                "then_steps": [
                    {"tool": "iphone_type_text", "text": "then-secret", "secret": true}
                ],
                "else_steps": [
                    {"tool": "when", "text": "验证码", "then_steps": [
                        {"tool": "iphone_type_text", "text": "else-otp", "secret": true}
                    ]}
                ]
            }
        ]}));
        assert_eq!(
            Value::Object(redact("iphone_batch", &nested_batch)),
            json!({"steps": [
                {
                    "tool": "when",
                    "text": "登录",
                    "then_steps": [
                        {"tool": "iphone_type_text", "text": HIDDEN, "secret": true}
                    ],
                    "else_steps": [
                        {"tool": "when", "text": "验证码", "then_steps": [
                            {"tool": "iphone_type_text", "text": HIDDEN, "secret": true}
                        ]}
                    ]
                }
            ]})
        );
        assert_eq!(secrets("iphone_batch", &nested_batch), ["then-secret", "else-otp"]);
        // another tool's `text` (a tap by text) isn't typed: kept, even with a stray `secret`
        let tap = obj(json!({"text": "hunter2", "secret": true}));
        assert_eq!(redact("iphone_tap_element", &tap), tap);
        assert!(secrets("iphone_tap_element", &tap).is_empty());
    }

    /// The result shown on the page doesn't repeat a secret either, not even its start where it is cut
    #[test]
    fn secret_text_is_hidden_in_the_result_before_it_is_cut() {
        let secret = "s3cr3t-s3cr3t".to_owned();
        let r = json!({"content": [{"type": "text", "text": format!("输入框里是 {secret}")}]});
        assert_eq!(summarize(&r, std::slice::from_ref(&secret)), format!("输入框里是 {HIDDEN}"));
        let at_the_cut = format!("{}{secret}", "字".repeat(MAX_TEXT - 4));
        let r = json!({"content": [{"type": "text", "text": at_the_cut}]});
        assert!(!summarize(&r, std::slice::from_ref(&secret)).contains("s3cr"));
    }

    /// A step's answer may carry what the user said: the client asks for it (`steer`), and puts it in front of the
    /// tool's result under a heading of its own, numbered
    #[tokio::test]
    async fn a_step_answer_carries_the_users_messages() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = _dir.path().join("s.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!((req["op"].as_str(), req["steer"].as_bool()), (Some("task_step"), Some(true)), "{req}");
            let go =
                protocol::TaskStepGo { step: 4, said: vec!["用第二个账号".into(), "跳过\n领券页".into()] };
            let reply = Response::text(go.text());
            peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
        });
        let Before::Go(step, said) = before(&socket, "iphone_screenshot", &Map::new()).await else { panic!() };
        daemon.await.unwrap();
        assert_eq!(step, 4);
        let text = ictl_l10n::with_lang(ictl_l10n::Lang::En, || said_text(&said));
        assert!(text.starts_with("[The user added while the task was running]"), "{text}");
        assert!(text.ends_with("1. 用第二个账号\n2. 跳过\n   领券页"), "{text}");
    }

    /// The result's report asks for what the user said while the tool ran (`steer`) and gives it back; an older daemon's
    /// `ok` gives nothing
    #[tokio::test]
    async fn a_result_report_brings_back_what_was_said_meanwhile() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = _dir.path().join("s.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            for reply in [protocol::TaskStepGo { step: 3, said: vec!["换成爸爸".into()] }.text(), "ok".into()] {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!((req["op"].as_str(), req["steer"].as_bool()), (Some("task_step_done"), Some(true)), "{req}");
                let reply = serde_json::to_string(&Response::text(reply)).unwrap();
                peer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let result = json!({"content": [{"type": "text", "text": "已按 home"}]});
        assert_eq!(after(&socket, 3, &result, 10, &[]).await, ["换成爸爸"]);
        assert!(after(&socket, 3, &result, 10, &[]).await.is_empty());
        daemon.await.unwrap();
    }

    /// No daemon: refused, never run unsupervised
    #[tokio::test]
    async fn without_the_daemon_a_task_call_is_refused() {
        let socket = std::path::Path::new("/nonexistent/ictl-task-test.sock");
        assert!(matches!(before(socket, "iphone_tap", &Map::new()).await, Before::Refuse(_)));
        let args = json!({"action": "发送消息"}).as_object().cloned().unwrap();
        assert!(confirm(socket, &args).await.is_err());
    }

    /// 07.3: a missing or mistyped `detail` must not be sent as an empty one, or the user approves what they can't see
    #[test]
    fn confirm_requires_both_text_arguments() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        let ok = confirm_request(&obj(json!({"action": " Send message ", "detail": " to Mum: on my way "}))).unwrap();
        assert_eq!(ok, Request::TaskConfirm { action: "Send message".into(), detail: "to Mum: on my way".into() });
        let mistyped = obj(json!({"action": "Send message", "detail": {"recipient": "Mum", "body": "hi"}}));
        let e = ictl_l10n::with_lang(ictl_l10n::Lang::En, || confirm_request(&mistyped).unwrap_err());
        assert!(e.contains("detail"), "{e}");
        for bad in [
            json!({"action": "Send message"}),
            json!({"detail": "to Mum"}),
            json!({"action": "Send message", "detail": null}),
            json!({"action": "Send message", "detail": 7}),
        ] {
            assert!(confirm_request(&obj(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn fill_secret_invalid_handle_and_unknown_keys_are_redacted_and_collected() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        let valid_handle = format!("{}{}DEMO", protocol::SECRET_HANDLE_SCHEME, protocol::env::SECRET_ENV_PREFIX);

        // 1. Valid handle + allowlisted keys kept; unknown `password` scrubbed and collected.
        let with_extra = obj(json!({"handle": valid_handle, "submit": true, "password": "HallucinatedPass!99"}));
        let redacted_extra = redact("iphone_fill_secret", &with_extra);
        assert_eq!(Value::Object(redacted_extra), json!({"handle": valid_handle, "submit": true, "password": HIDDEN}));
        let extra_secrets = secrets("iphone_fill_secret", &with_extra);
        assert_eq!(extra_secrets, vec!["HallucinatedPass!99"]);

        // 2. Raw password passed as `handle` (bare or `env://...`) is replaced with `[INVALID_SECRET_HANDLE]`
        //    and collected so `summarize` also scrubs any echoed value.
        let raw_call = obj(json!({"handle": "MyRawPassword123!", "value": "AnotherRaw456!"}));
        let redacted_raw = redact("iphone_fill_secret", &raw_call);
        assert_eq!(
            Value::Object(redacted_raw),
            json!({"handle": protocol::INVALID_SECRET_HANDLE_PLACEHOLDER, "value": HIDDEN})
        );
        let raw_secrets = secrets("iphone_fill_secret", &raw_call);
        assert!(raw_secrets.contains(&"MyRawPassword123!".to_owned()), "{raw_secrets:?}");
        assert!(raw_secrets.contains(&"AnotherRaw456!".to_owned()), "{raw_secrets:?}");
        let res = json!({"content": [{"type": "text", "text": "bad handle MyRawPassword123! and AnotherRaw456!"}]});
        let summary = summarize(&res, &raw_secrets);
        assert!(!summary.contains("MyRawPassword123!"), "{summary}");
        assert!(!summary.contains("AnotherRaw456!"), "{summary}");

        // 3. Nested inside `iphone_batch` `when` (`then_steps` & `else_steps`).
        let nested = obj(json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Login",
                    "then_steps": [
                        {"tool": "iphone_fill_secret", "handle": "env://NestedRawPw1!", "password": "NestedExtra1!"}
                    ],
                    "else_steps": [
                        {"tool": "when", "text": "Retry", "then_steps": [
                            {"tool": "iphone_fill_secret", "handle": valid_handle, "secret": "NestedExtra2!"}
                        ]}
                    ]
                }
            ]
        }));
        let redacted_nested = Value::Object(redact("iphone_batch", &nested));
        let rendered = serde_json::to_string(&redacted_nested).unwrap();
        for forbidden in ["NestedRawPw1!", "NestedExtra1!", "NestedExtra2!"] {
            assert!(!rendered.contains(forbidden), "batch redact leaked {forbidden}: {rendered}");
        }
        assert!(rendered.contains(protocol::INVALID_SECRET_HANDLE_PLACEHOLDER), "{rendered}");
        assert!(rendered.contains(&valid_handle), "{rendered}");

        let nested_secrets = secrets("iphone_batch", &nested);
        for expected in ["env://NestedRawPw1!", "NestedRawPw1!", "NestedExtra1!", "NestedExtra2!"] {
            assert!(nested_secrets.contains(&expected.to_owned()), "missing {expected} in {nested_secrets:?}");
        }
    }
}
