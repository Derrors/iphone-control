//! MCP over HTTP at `/mcp`, on the viewer's port (docs/task-control.md 7.4).
//!
//! The same tools as `iphone-control mcp` on stdio, for clients that connect by URL: an agent on another machine
//! (with `--lan`, over HTTPS), or a client that only speaks HTTP. rmcp's Streamable HTTP server does the protocol
//! (sessions, SSE); hyper reads the request (a body with a length or chunked: some clients and proxies send that)
//! and writes the answer (one without a length, an SSE stream, goes out chunked, so its end is explicit and a proxy
//! can tell it from a cut-off). One request per connection.
//!
//! Who may call it is who may open the page: the viewer checks the peer address, `Host` and `Sec-Fetch-Site` first,
//! and here a request that carries an `Origin` (a browser) must come from the page itself. Clients that aren't
//! browsers send none. The login is the page's (`super::auth`): clients send `Authorization: Bearer <token>`.
//!
//! A task's agent sends the task's token in `Iphone-Control-Task-Token` ([`ictl_protocol::TASK_TOKEN_HEADER`]),
//! as `IPHONE_CONTROL_TASK_TOKEN` does on stdio.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};

use super::server::Reply;

/// A request body bigger than this is refused (a tool call is a few KB)
pub const MAX_BODY: usize = 1024 * 1024;

/// Hands the request (its head and whole `body`) to `svc`; its answer streams (SSE) until it ends or the client goes
/// away. When `session_guard` is true (authenticated non-task caller), advertises [`ictl_mcp::SESSION_GUARD_HEADER`]
/// so `iphone-control mcp --url` knows server-side per-principal device memory is active across 404 session rebuilds.
pub async fn serve(
    svc: &ictl_mcp::HttpService,
    parts: http::request::Parts,
    body: Bytes,
    session_guard: bool,
) -> Reply {
    let (mut parts, body) = svc.handle(http::Request::from_parts(parts, Full::new(body))).await.into_parts();
    // how it goes over the connection is hyper's
    parts.headers.remove(http::header::CONNECTION);
    parts.headers.remove(http::header::TRANSFER_ENCODING);
    // as every answer of the viewer's
    parts.headers.insert(http::header::REFERRER_POLICY, http::HeaderValue::from_static("no-referrer"));
    // Advertise that this viewer honors `x-ictl-mode` (`2E`), so `mcp --url --mode <non-drive>` can fail closed on old viewers.
    parts.headers.insert(
        http::header::HeaderName::from_static(ictl_mcp::MODE_GUARD_HEADER),
        http::HeaderValue::from_static("1"),
    );
    if session_guard {
        parts.headers.insert(
            http::header::HeaderName::from_static(ictl_mcp::SESSION_GUARD_HEADER),
            http::HeaderValue::from_static("1"),
        );
    }
    hyper::Response::from_parts(parts, body.map_err(|never| match never {}).boxed_unsync())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One request through [`serve`]: (status, headers, body)
    async fn exchange(
        svc: &ictl_mcp::HttpService,
        body: &str,
        extra: &[(&str, &str)],
    ) -> (u16, http::HeaderMap, String) {
        let mut b = http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("Host", "127.0.0.1:8202")
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let (parts, ()) = b.body(()).unwrap().into_parts();
        let r = serve(svc, parts, Bytes::from(body.to_owned()), false).await;
        let (parts, body) = r.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        (parts.status.as_u16(), parts.headers, String::from_utf8_lossy(&body).into_owned())
    }

    /// A session: initialize, then list the tools, with and without a task's token. The tool list doesn't need the
    /// daemon, so none runs here
    #[tokio::test]
    async fn an_mcp_session_over_http() {
        let svc = ictl_mcp::http_service("/nonexistent/ctl.sock".into());
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let (status, headers, body) = exchange(&svc, init, &[]).await;
        assert_eq!(status, 200);
        assert!(body.contains("iphone"), "{body}");
        let session = headers.get("mcp-session-id").expect("a session").to_str().unwrap().to_owned();
        let sid = [("Mcp-Session-Id", session.as_str()), ("Mcp-Protocol-Version", "2025-06-18")];
        let done = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, headers, _) = exchange(&svc, done, &sid).await;
        assert_eq!(status, 202);
        assert_eq!(headers.get("referrer-policy").map(|v| v.to_str().unwrap()), Some("no-referrer"));

        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let (_, _, body) = exchange(&svc, list, &sid).await;
        assert!(body.contains("iphone_tap") && !body.contains("iphone_confirm"), "a plain client: no confirm tool");
        let with_task = [sid[0], sid[1], ("Iphone-Control-Task-Token", "abc")];
        let (_, _, body) = exchange(&svc, list, &with_task).await;
        assert!(body.contains("iphone_confirm"), "a task's agent gets the confirm tool: {body}");
    }

    #[tokio::test]
    async fn http_principal_device_persists_across_restarts_isolates_sessions_and_prunes_orphans() {
        use ictl_protocol::{self as protocol, Response};
        use serde_json::{Value, json};
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = temp.path().join("daemon.sock");
        let state_path = temp.path().join("mcp-devices.json");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();

        let current_device = Arc::new(Mutex::new(("PHONE-A".to_owned(), "iPhone".to_owned(), "usb:1".to_owned())));
        let current_srv = current_device.clone();
        let daemon = tokio::spawn(async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let op = if req["op"] == protocol::ON_ENDPOINT {
                    req["request"]["op"].as_str().unwrap().to_owned()
                } else {
                    req["op"].as_str().unwrap().to_owned()
                };
                let (udid, name, ep) = current_srv.lock().unwrap().clone();
                let reply = match op.as_str() {
                    "daemon" => {
                        Response::text(json!({"device": {"udid": udid, "name": name}, "endpoint_id": ep}).to_string())
                    }
                    "status" => Response::text(format!("Ready on {udid}"))
                        .with_device(Some(protocol::ResponseDevice { udid, name })),
                    "select_device" => Response::text("Switched"),
                    "tap" => Response::text(format!("Tapped {udid}")),
                    "alert_check" => Response::text(""),
                    other => Response::error(format!("unexpected op {other}")),
                };
                let _ = peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await;
            }
        });

        async fn post_mcp(
            svc: &ictl_mcp::HttpService,
            principal: Option<&str>,
            sid: Option<&str>,
            body: Value,
        ) -> (u16, Option<String>, Option<Value>) {
            let mut b = http::Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("Host", "127.0.0.1:8202")
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream");
            if let Some(s) = sid {
                b = b.header("Mcp-Session-Id", s).header("Mcp-Protocol-Version", "2025-06-18");
            }
            let (mut parts, ()) = b.body(()).unwrap().into_parts();
            if let Some(p) = principal {
                parts.extensions.insert(ictl_mcp::Principal(p.to_owned()));
            }
            let r = serve(svc, parts, Bytes::from(body.to_string()), principal.is_some()).await;
            let (parts, body) = r.into_parts();
            let status = parts.status.as_u16();
            let resp_sid = parts.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
            let bytes = body.collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&bytes);
            let json_msg = if text.trim().is_empty() {
                None
            } else if text.contains("data:") {
                text.lines()
                    .filter_map(|l| l.strip_prefix("data:").map(str::trim))
                    .filter(|d| !d.is_empty())
                    .find_map(|d| serde_json::from_str::<Value>(d).ok())
            } else {
                serde_json::from_str::<Value>(&text).ok()
            };
            (status, resp_sid, json_msg)
        }

        async fn open_session(svc: &ictl_mcp::HttpService, principal: &str) -> String {
            let init = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}
            });
            let (st, sid, _) = post_mcp(svc, Some(principal), None, init).await;
            assert_eq!(st, 200);
            let sid = sid.expect("session id");
            let (st2, _, _) = post_mcp(
                svc,
                Some(principal),
                Some(&sid),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            )
            .await;
            assert_eq!(st2, 202);
            sid
        }

        // 1. Instance #1: Session 1 (fp-p1) observes PHONE-A -> persisted with 0600 permissions.
        {
            let (svc1, _store1) = ictl_mcp::http_service_with_state(socket.clone(), Some(state_path.clone()));
            let s1 = open_session(&svc1, "fp-p1").await;
            let (_, _, r) = post_mcp(
                &svc1,
                Some("fp-p1"),
                Some(&s1),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "iphone_status", "arguments": {}}}),
            )
            .await;
            assert_ne!(r.unwrap()["result"]["isError"], true);
            assert!(state_path.is_file());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777, 0o600);
            }

            // 2. Concurrent Session 2 (same principal fp-p1) selects & observes IPAD-B.
            // Session 1 retains its independent PHONE-A belief and blocks iphone_tap!
            let s2 = open_session(&svc1, "fp-p1").await;
            *current_device.lock().unwrap() = ("IPAD-B".into(), "iPad".into(), "usb:2".into());
            let _ = post_mcp(
                &svc1,
                Some("fp-p1"),
                Some(&s2),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "iphone_select_device", "arguments": {"device": "IPAD-B"}}}),
            )
            .await;
            let _ = post_mcp(
                &svc1,
                Some("fp-p1"),
                Some(&s2),
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "iphone_status", "arguments": {}}}),
            )
            .await;

            let (_, _, s1_blocked) = post_mcp(
                &svc1,
                Some("fp-p1"),
                Some(&s1),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}}),
            )
            .await;
            let s1_blocked = s1_blocked.unwrap();
            assert_eq!(s1_blocked["result"]["isError"], true, "{s1_blocked}");
            assert_eq!(s1_blocked["result"]["structuredContent"]["delivery"], "not_sent");
            assert_eq!(s1_blocked["result"]["structuredContent"]["stage"], "preflight");
            let s1_msg = s1_blocked["result"]["content"][0]["text"].as_str().unwrap();
            assert!(s1_msg.contains("PHONE-A") && s1_msg.contains("IPAD-B"), "{s1_msg}");
            assert!(
                !s1_msg.contains("该令牌上次操作的设备是") && !s1_msg.contains("last acted on"),
                "same-session switch must use active-session wording, not inherited wording: {s1_msg}"
            );
        }

        // 3. Simulate full viewer restart: Instance #2 loads `mcp-devices.json` (fp-p1 -> IPAD-B).
        // Daemon switches to PHONE-C; direct third-party HTTP client initializes & calls iphone_tap -> blocked!
        *current_device.lock().unwrap() = ("PHONE-C".into(), "iPhone C".into(), "usb:3".into());
        let (svc2, store2) = ictl_mcp::http_service_with_state(socket.clone(), Some(state_path.clone()));
        let s3 = open_session(&svc2, "fp-p1").await;
        let (_, _, blocked) = post_mcp(
            &svc2,
            Some("fp-p1"),
            Some(&s3),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}}),
        )
        .await;
        let blocked = blocked.unwrap();
        assert_eq!(blocked["result"]["isError"], true, "{blocked}");
        assert_eq!(blocked["result"]["structuredContent"]["delivery"], "not_sent");
        assert_eq!(blocked["result"]["structuredContent"]["stage"], "preflight");
        let msg = blocked["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            msg.contains("IPAD-B")
                && msg.contains("PHONE-C")
                && msg.contains("iphone_status")
                && msg.contains("iphone_select_device")
                && (msg.contains("该令牌上次操作的设备是") || msg.contains("last acted on")),
            "inherited switch error must use distinct inherited wording, name both devices, and give actionable recovery tools: {msg}"
        );

        // 4. Brand-new principal fp-p2 has no prior history and acts on PHONE-C without false refusal.
        let s4 = open_session(&svc2, "fp-p2").await;
        let (_, _, ok_p2) = post_mcp(
            &svc2,
            Some("fp-p2"),
            Some(&s4),
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}}),
        )
        .await;
        assert_ne!(ok_p2.unwrap()["result"]["isError"], true);

        // 4b. Reusing another principal's session ID with a different token is refused before reaching the daemon.
        let (_, _, hijack) = post_mcp(
            &svc2,
            Some("fp-p1"),
            Some(&s4),
            json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}}),
        )
        .await;
        let hijack = hijack.unwrap();
        assert_eq!(hijack["result"]["isError"], true, "{hijack}");
        assert_eq!(hijack["result"]["structuredContent"]["delivery"], "not_sent");
        assert_eq!(hijack["result"]["structuredContent"]["stage"], "preflight");

        // 5. Pruning orphaned principals removes rotated/deleted fp-p1 from both memory and disk.
        let active: HashSet<String> = ["fp-p2".to_owned()].into_iter().collect();
        store2.retain(&active);
        let disk: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert!(disk.get("fp-p1").is_none() && disk.get("fp-p2").is_some(), "{disk}");

        daemon.abort();
    }

    /// M22: Streamable HTTP `/mcp` honors `X-Ictl-Mode` (`guide` / `dry_run` / `read_only`) by wrapping daemon calls
    /// in `op: "mode_guarded"`, advertises `x-iphone-control-mode-guard: 1`, and fails closed (`isError: true`,
    /// `delivery: "not_sent"`, `stage: "preflight"`) on invalid header values without ever hitting the daemon.
    #[tokio::test]
    async fn http_mcp_enforces_control_mode_header_and_rejects_invalid_mode() {
        use ictl_protocol::{self as protocol, Response};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let socket = temp.path().join("daemon.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let seen_taps: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = seen_taps.clone();
        let daemon = tokio::spawn(async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                let mut line = String::new();
                if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let raw: Value = serde_json::from_str(&line).unwrap();
                let inner_op = if raw["op"] == protocol::MODE_GUARDED {
                    raw["request"]["op"].as_str()
                } else {
                    raw["op"].as_str()
                };
                let reply = if inner_op == Some("daemon") {
                    Response::text(
                        json!({"device": {"udid": "U-HTTP-2E", "name": "iPhone"}, "endpoint_id": "usb:1"}).to_string(),
                    )
                } else {
                    seen_srv.lock().unwrap().push(raw);
                    Response::text_with(
                        "[DRY-RUN] tap",
                        protocol::Outcome {
                            dry_run: true,
                            delivery: Some(protocol::Delivery::NotSent),
                            screen_gen: Some(3),
                            ..Default::default()
                        },
                    )
                };
                let _ = peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await;
            }
        });

        let svc = ictl_mcp::http_service(socket);
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let (status, headers, _) = exchange(&svc, init, &[]).await;
        assert_eq!(status, 200);
        assert_eq!(headers.get(ictl_mcp::MODE_GUARD_HEADER).and_then(|v| v.to_str().ok()), Some("1"));
        let sid = headers.get("mcp-session-id").unwrap().to_str().unwrap().to_owned();
        let base = [("Mcp-Session-Id", sid.as_str()), ("Mcp-Protocol-Version", "2025-06-18")];
        let (st_done, _, _) = exchange(&svc, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &base).await;
        assert_eq!(st_done, 202);

        let parse_rpc = |body: &str| -> Value {
            body.lines()
                .filter_map(|l| l.strip_prefix("data:").map(str::trim))
                .filter(|d| !d.is_empty())
                .find_map(|d| serde_json::from_str::<Value>(d).ok())
                .unwrap_or_else(|| serde_json::from_str::<Value>(body).unwrap_or(Value::Null))
        };

        // 1. Valid `X-Ictl-Mode` values forward `op: "mode_guarded"` with exact mode to daemon.
        for (idx, mode_str) in ["dry_run", "guide", "read_only"].into_iter().enumerate() {
            let call = json!({
                "jsonrpc": "2.0",
                "id": 10 + idx,
                "method": "tools/call",
                "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}
            })
            .to_string();
            let hdrs = [base[0], base[1], (protocol::CONTROL_MODE_HEADER, mode_str)];
            let (st, resp_hdrs, _) = exchange(&svc, &call, &hdrs).await;
            assert_eq!(st, 200);
            assert_eq!(resp_hdrs.get(ictl_mcp::MODE_GUARD_HEADER).and_then(|v| v.to_str().ok()), Some("1"));
        }
        {
            let recorded = seen_taps.lock().unwrap();
            assert_eq!(recorded.len(), 3, "{recorded:?}");
            for (i, want) in ["dry_run", "guide", "read_only"].into_iter().enumerate() {
                assert_eq!(recorded[i]["op"], protocol::MODE_GUARDED, "call {i}: {}", recorded[i]);
                assert_eq!(recorded[i]["mode"], want, "call {i}: {}", recorded[i]);
                assert_eq!(recorded[i]["request"]["op"], "tap");
            }
        }

        // 2. Invalid `X-Ictl-Mode: invalid` fails closed before reaching the daemon.
        let bad_call = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {"name": "iphone_tap", "arguments": {"x": 10, "y": 20}}
        })
        .to_string();
        let bad_hdrs = [base[0], base[1], (protocol::CONTROL_MODE_HEADER, "invalid")];
        let (st_bad, _, body_bad) = exchange(&svc, &bad_call, &bad_hdrs).await;
        assert_eq!(st_bad, 200);
        let parsed = parse_rpc(&body_bad);
        assert_eq!(parsed["result"]["isError"], true, "{parsed}");
        assert_eq!(parsed["result"]["structuredContent"]["delivery"], "not_sent");
        assert_eq!(parsed["result"]["structuredContent"]["stage"], "preflight");
        assert_eq!(seen_taps.lock().unwrap().len(), 3, "invalid mode header must never reach daemon");

        daemon.abort();
    }
}
