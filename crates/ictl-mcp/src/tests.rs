use super::*;

fn args(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

#[test]
fn list_devices_keeps_old_output_unless_links_are_requested() {
    for (input, links) in [(json!({}), false), (json!({"links": true}), true), (json!({"links": false}), false)] {
        assert_eq!(to_request("iphone_list_devices", &args(input)).unwrap(), Request::ListDevices { links });
    }
}

#[tokio::test]
async fn a_batch_pins_actions_and_readbacks_across_a_wait() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None);
    let run = || {
        let args = json!({"then":"screenshot","steps":[{"tool":"iphone_press_button","button":"home"},
            {"tool":"wait","seconds":0.01},{"tool":"iphone_tap","x":1,"y":2},{"tool":"iphone_type_text","text":"unexpected"}]});
        server.call_tool_inner(
            CallToolRequestParams::new("iphone_batch").with_arguments(args.as_object().unwrap().clone()),
        )
    };
    let daemon = async {
        // The first daemon can't guarantee endpoint admission: zero steps must reach it.
        for op in ["old_daemon", "daemon", "press_button", "tap", "settle", "screenshot"] {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let response = if req["op"] == "daemon" {
                assert!(matches!(op, "old_daemon" | "daemon"), "{req}");
                let mut snapshot = json!({"device":{"udid":"A"}});
                if op == "daemon" {
                    snapshot["endpoint_id"] = "first".into();
                }
                Response::text(snapshot.to_string())
            } else {
                assert_eq!(req["op"], protocol::ON_ENDPOINT);
                assert_eq!(req["endpoint"], "first");
                assert_eq!(req["request"]["op"], op);
                assert_eq!(req[protocol::EXPECT_UDID], "A");
                if op == "press_button" { Response::text("home") } else { Response::error("changed endpoint") }
            };
            peer.write_all(format!("{}\n", json!(response)).as_bytes()).await.unwrap();
        }
    };
    let client = async {
        for _ in 0..2 {
            let CallToolResponse::Complete(result) = run().await.unwrap() else { panic!() };
            assert_eq!(result.is_error, Some(true));
        }
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn a_single_task_or_standalone_action_keeps_its_attachment_through_readback() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None);
    let call = |name, arguments: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            result
        }
    };
    let tap = json!({"x":1,"y":2,"then":"elements"});
    let actions = async {
        for _ in 0..3 {
            let refused = call("iphone_tap", tap.clone()).await;
            assert_eq!(refused.is_error, Some(true));
            let data = refused.structured_content.unwrap();
            assert_eq!(data["delivery"], "not_sent");
            assert_eq!(data["stage"], "preflight");
        }
        let tapped = protocol::as_task(Some("token".into()), Some(42), call("iphone_tap", tap)).await;
        let data = tapped.structured_content.unwrap();
        assert_eq!(data["delivery"], "sent");
        assert_eq!(data["stage"], "readback");
        assert_eq!(data["readback"], json!({"settle":"failed","screen":"failed"}));
        call("iphone_press_button", json!({"button":"home","then":"screenshot"})).await;
        call("iphone_open_url", json!({"url":"https://example.com"})).await;
    };
    let daemon = async {
        let snapshot = |fields: Value| {
            let mut fields = fields;
            fields["device"] = json!({"udid":"A"});
            Response::text(fields.to_string())
        };
        let ready = || snapshot(json!({"endpoint_id":"usb:1"}));
        let changed = || Response::error("connection changed");
        for (op, in_task, reply) in [
            ("daemon", false, snapshot(json!({"endpoint_id":null}))),
            ("daemon", false, snapshot(json!({"handoff":"wifi"}))),
            ("daemon", false, snapshot(json!({"connection_issue":"asleep"}))),
            ("daemon", true, ready()),
            ("tap", true, Response::text("Tapped")),
            ("settle", true, changed()),
            ("list_elements", true, changed()),
            ("daemon", false, ready()),
            ("press_button", false, Response::text("Home")),
            ("settle", false, changed()),
            ("screenshot", false, changed()),
            ("daemon", false, ready()),
            ("open_url", false, Response::text("Opened")),
            ("alert_check", false, changed()),
        ] {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if in_task {
                assert_eq!(req[protocol::TASK], "token");
                assert_eq!(req[protocol::TASK_STEP], 42);
            } else {
                assert!(req.get(protocol::TASK).is_none());
            }
            if op == "daemon" {
                assert_eq!(req["op"], op, "only a snapshot may reach an unavailable attachment");
            } else {
                assert_eq!(req["op"], protocol::ON_ENDPOINT);
                assert_eq!(req["endpoint"], "usb:1");
                assert_eq!(req[protocol::EXPECT_UDID], "A");
                assert_eq!(req["request"]["op"], op);
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(daemon, actions) }).await.unwrap();
}

#[tokio::test]
async fn input_delivery_is_independent_of_field_and_screen_readback() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let server = McpServer::new(socket.clone(), false, None);
    let call = |name, args: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
        let server = &server;
        async move {
            let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            result
        }
    };
    let tap = json!({"x": 1, "y": 2});
    let unavailable = call("iphone_tap", tap.clone()).await;
    let data = unavailable.structured_content.unwrap();
    assert_eq!(data["delivery"], "not_sent");
    assert_eq!(data["stage"], "connect");

    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let exchanges = [
        ("tap", None), // request reached daemon, reply lost
        ("tap", Some(Response::text("Tapped"))),
        ("settle", Some(Response::text("Settled"))),
        ("screenshot", Some(Response::error("controlled device changed to phone-B"))),
        ("tap", Some(Response::text("Tapped"))),
        ("settle", Some(Response::error("lost settle"))),
        (
            "list_elements",
            Some(Response::text_data(
                "items",
                Default::default(),
                Some(protocol::Data::Elements {
                    elements: vec![],
                    matched_count: Some(3),
                    truncated: Some(true),
                    incomplete: None,
                    incomplete_reason: None,
                    sparse_tree: None,
                }),
            )),
        ),
        (
            "type_text",
            Some(Response::text_with("Typed", protocol::Outcome { field_verified: Some(false), ..Default::default() })),
        ),
        ("alert_check", Some(Response::text(""))),
        (
            "type_text",
            Some(Response::text_with(
                "Typed",
                protocol::Outcome { field_verified: Some(false), paste_prompt_unconfirmed: true, ..Default::default() },
            )),
        ),
        ("type_text", Some(Response::error("field mismatch").with_failure(Delivery::Sent, FailureStage::Readback))),
        (
            "tap_element",
            Some(Response::text_with("No match", protocol::Outcome { tapped_nothing: true, ..Default::default() })),
        ),
        ("alert_check", Some(Response::text(""))),
    ];
    let daemon = async {
        let mut first_snapshot = true;
        for (op, reply) in exchanges {
            let mut peer = loop {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                if request["op"] == "daemon" {
                    // Old daemon snapshot: only the controlled device's UDID is needed.
                    let snapshot = if std::mem::take(&mut first_snapshot) {
                        Response::text(r#"{"device":null}"#)
                    } else {
                        Response::text(r#"{"device":{"udid":"phone-A"}}"#)
                    };
                    peer.write_all(format!("{}\n", json!(snapshot)).as_bytes()).await.unwrap();
                    continue;
                }
                assert_eq!(request["op"], op);
                assert_eq!(request[protocol::EXPECT_UDID], "phone-A", "{request}");
                break peer;
            };
            if let Some(reply) = reply {
                peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
            }
        }
    };
    let actions = async {
        let missing = call("iphone_tap", tap.clone()).await;
        let data = missing.structured_content.unwrap();
        assert_eq!(data["delivery"], "not_sent");
        assert_eq!(data["stage"], "preflight");

        let lost = call("iphone_tap", tap).await;
        assert_eq!(lost.is_error, Some(true));
        let data = lost.structured_content.unwrap();
        assert_eq!(data["delivery"], "unknown");
        assert_eq!(data["stage"], "reply");

        let tapped = call("iphone_tap", json!({"x":1,"y":2,"then":"screenshot"})).await;
        assert_ne!(tapped.is_error, Some(true));
        let data = tapped.structured_content.unwrap();
        assert_eq!(data["delivery"], "sent");
        assert_eq!(data["stage"], "readback");
        assert_eq!(data["readback"], json!({"settle":"ok", "screen":"failed"}));

        let listed = call("iphone_tap", json!({"x":1,"y":2,"then":"elements"})).await;
        assert_ne!(listed.is_error, Some(true));
        let data = listed.structured_content.unwrap();
        assert_eq!(data["delivery"], "sent");
        assert_eq!(data["readback"], json!({"settle":"failed", "screen":"ok"}));
        assert_eq!(data["matched_count"], 3);
        assert_eq!(data["truncated"], true);

        let text = json!({"text":"x"});
        let typed = call("iphone_type_text", text.clone()).await.structured_content.unwrap();
        assert_eq!(typed["delivery"], "sent");
        assert_eq!(typed["readback"]["field"], "unverified");
        assert!(
            typed.get("paste_prompt_unconfirmed").is_none(),
            "normal typed output must omit paste_prompt_unconfirmed"
        );
        let unconfirmed = call("iphone_type_text", text.clone()).await.structured_content.unwrap();
        assert_eq!(unconfirmed["delivery"], "sent");
        assert_eq!(unconfirmed["readback"]["field"], "unverified");
        assert!(
            unconfirmed["readback"].get("alert").is_none(),
            "unconfirmed blind paste must skip trailing alert_check: {unconfirmed}"
        );
        assert_eq!(unconfirmed["paste_prompt_unconfirmed"], true);
        let mismatch = call("iphone_type_text", text.clone()).await;
        assert_eq!(mismatch.is_error, Some(true));
        let data = mismatch.structured_content.unwrap();
        assert_eq!(data["delivery"], "sent");
        assert_eq!(data["readback"]["field"], "failed");

        let missed = call("iphone_tap_element", text).await;
        assert_ne!(missed.is_error, Some(true));
        assert_eq!(missed.structured_content.unwrap()["delivery"], "not_sent");
    };
    tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(daemon, actions) }).await.unwrap();
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{3000}'..='\u{303f}' | '\u{4e00}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}'))
}

/// With IPHONE_CONTROL_LANG=en nothing the agent reads up front is Chinese: instructions, tool
/// descriptions, titles and parameter docs (only examples of Chinese input may stay)
#[test]
fn delivery_hints_do_not_repeat_punctuation_or_existing_screen_guidance() {
    ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
        let mut message = "Focus changed. Inspect the screen.".to_owned();
        add_delivery_hint(&mut message, Delivery::Sent);
        assert_eq!(message, "Focus changed. Inspect the screen. Input was sent.");
    });
    ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        let mut message = "请求超时，请先截图确认。".to_owned();
        add_delivery_hint(&mut message, Delivery::Unknown);
        assert_eq!(message, "请求超时，请先截图确认。输入可能已送达。");
    });
}

#[test]
fn english_tool_definitions_have_no_chinese() {
    use ictl_l10n::{Lang, with_lang};
    with_lang(Lang::En, || {
        assert!(!has_cjk(instructions()), "{}", instructions());
        for t in tools_with(true) {
            let json = serde_json::to_string(&t).unwrap();
            assert!(!has_cjk(&json), "{}: {json}", t.name);
        }
    });
    with_lang(Lang::Zh, || assert!(has_cjk(instructions())));
}

/// scroll 是可选的：不给就和以前一样只看当前屏幕；方向只认 down / up，次数 1 到上限
#[test]
fn tap_element_scroll_search_is_optional_and_checked() {
    let req = |v: Value| to_request("iphone_tap_element", &args(v));
    let plain = req(json!({"text": "隐私"})).unwrap();
    assert_eq!(
        plain,
        Request::TapElement {
            text: "隐私".into(),
            index: 0,
            max_age_ms: 0,
            scroll: None,
            selector: protocol::ElementSelector::default(),
            method: protocol::TapMethod::Auto,
        }
    );
    let down = req(json!({"text": "隐私", "scroll": "down"})).unwrap();
    let s = |down, max| Some(protocol::ScrollSearch { down, max });
    assert_eq!(
        down,
        Request::TapElement {
            text: "隐私".into(),
            index: 0,
            max_age_ms: 0,
            scroll: s(true, 8),
            selector: protocol::ElementSelector::default(),
            method: protocol::TapMethod::Auto,
        }
    );
    let up = req(json!({"text": "隐私", "scroll": "up", "max_scrolls": 3})).unwrap();
    assert_eq!(
        up,
        Request::TapElement {
            text: "隐私".into(),
            index: 0,
            max_age_ms: 0,
            scroll: s(false, 3),
            selector: protocol::ElementSelector::default(),
            method: protocol::TapMethod::Auto,
        }
    );
    let filtered = req(json!({
        "text": "搜索",
        "kind": "Button",
        "id": "search.go",
        "match": "exact",
        "within": " Alice ",
        "within_kind": " Cell "
    }))
    .unwrap();
    assert_eq!(
        filtered,
        Request::TapElement {
            text: "搜索".into(),
            index: 0,
            max_age_ms: 0,
            scroll: None,
            selector: protocol::ElementSelector {
                kind: Some("Button".into()),
                id: Some("search.go".into()),
                mode: protocol::MatchMode::Exact,
                within: Some("Alice".into()),
                within_kind: Some("Cell".into()),
            },
            method: protocol::TapMethod::Auto,
        }
    );
    assert!(
        check_args(
            "iphone_tap_element",
            &args(json!({"text": "Delete", "within": "Alice", "within_kind": "Cell"})),
            &[],
            true
        )
        .is_ok()
    );
    assert!(
        check_args(
            "iphone_wait_for",
            &args(json!({"text": "Saved", "within": "Profile", "within_kind": "Sheet"})),
            &[],
            true
        )
        .is_ok()
    );
    assert!(req(json!({"text": "x", "within": 123})).is_err());
    assert!(req(json!({"text": "x", "within_kind": true})).is_err());
    assert!(req(json!({"text": "x", "match": "regex"})).is_err());
    for bad in [
        json!({"text": "x", "scroll": "left"}),
        json!({"text": "x", "scroll": "down", "max_scrolls": 0}),
        json!({"text": "x", "scroll": "down", "max_scrolls": 16}),
        json!({"text": "x", "scroll": true}),
    ] {
        assert!(req(bad).is_err());
    }
    // reused in a batch, the scroll search stays
    let steps = batch_steps(&args(
        json!({"reuse_elements": true, "steps": [{"tool": "iphone_tap_element", "text": "x", "scroll": "down"}]}),
    ));
    assert!(matches!(&steps.unwrap()[0], Step::Request { req: Request::TapElement { scroll: Some(_), .. }, .. }));
}

/// hold defaults to 0 (a plain swipe, same request as before) and is passed through when given
#[test]
fn swipe_hold_defaults_to_zero() {
    let plain = to_request("iphone_swipe", &args(json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4}))).unwrap();
    assert_eq!(plain, Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.0 });
    let held = json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "seconds": 0.7, "hold": 0.6});
    let held = to_request("iphone_swipe", &args(held)).unwrap();
    assert_eq!(held, Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.7, hold: 0.6 });
    assert!(
        to_request("iphone_swipe", &args(json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "hold": "x"})))
            .is_err()
    );
}

/// A misspelt button or an impossible gesture duration is refused in any step, before the first one runs
#[tokio::test]
async fn batch_preflight_checks_button_names_and_gesture_durations() {
    use tokio::io::AsyncBufReadExt;
    let bad = |step: Value| batch_steps(&args(json!({"steps": [{"tool": "iphone_tap", "x": 100, "y": 200}, step]})));
    let e = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        bad(json!({"tool": "iphone_press_button", "button": "hom"})).unwrap_err()
    });
    assert!(e.contains("第 2 步") && e.contains("button"), "{e}");
    for step in [
        json!({"tool": "iphone_swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "hold": -1}),
        json!({"tool": "iphone_swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "seconds": 9, "hold": 2}),
        json!({"tool": "iphone_swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "seconds": 11}),
        json!({"tool": "iphone_long_press", "x": 1, "y": 2, "seconds": 11}),
    ] {
        assert!(bad(step.clone()).is_err(), "{step}");
    }
    // every button the phone takes still passes, and a gesture at the limit is fine
    for b in ["home", "lock", "volume_up", "volume-up", "volume_down", "volume-down"] {
        assert!(bad(json!({"tool": "iphone_press_button", "button": b})).is_ok(), "{b}");
    }
    assert!(
        bad(json!({"tool": "iphone_swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "seconds": 4, "hold": 6}))
            .is_ok()
    );
    // a templated value gets the same rules once resolved
    let vars = |v: &str| std::collections::BTreeMap::from([("b".to_owned(), v.to_owned())]);
    assert!(
        resolve_request_step("iphone_press_button", &args(json!({"button": "{{b}}"})), false, &vars("hom")).is_err()
    );
    assert!(
        resolve_request_step("iphone_press_button", &args(json!({"button": "{{b}}"})), false, &vars("home")).is_ok()
    );

    // and the batch sends nothing at all when a later step is invalid
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_bg = seen.clone();
    let daemon = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            seen_bg.lock().unwrap().push(line);
        }
    });
    let server = McpServer::new(socket, false, None);
    let req = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
        "steps": [
            {"tool": "iphone_tap", "x": 100, "y": 200},
            {"tool": "iphone_press_button", "button": "hom"}
        ]
    })));
    let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
    assert_eq!(result.is_error, Some(true));
    daemon.abort();
    assert!(seen.lock().unwrap().is_empty(), "no step may run: {:?}", seen.lock().unwrap());
}

/// The MCP schema enum for `iphone_press_button` matches the shared `Button` definition and passes protocol preflight.
#[test]
fn button_schema_enum_matches_shared_button_definition() {
    let tool = crate::schema::tools().into_iter().find(|t| t.name == "iphone_press_button").expect("tool exists");
    let schema = serde_json::Value::Object((*tool.input_schema).clone());
    let enum_vals: Vec<&str> = schema["properties"]["button"]["enum"]
        .as_array()
        .expect("button enum")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(enum_vals, protocol::Button::CANONICAL_NAMES);
    for &b in protocol::Button::CANONICAL_NAMES {
        assert!(protocol::Button::parse(b).is_some(), "{b}");
        assert!(protocol::Request::PressButton { button: b.into() }.check_required_text().is_ok(), "{b}");
    }
}

/// A malformed `then_region` is refused before the action it would have taken is sent
#[tokio::test]
async fn a_malformed_then_region_sends_nothing() {
    use tokio::io::AsyncBufReadExt;
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_bg = seen.clone();
    let daemon = tokio::spawn(async move {
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            seen_bg.lock().unwrap().push(line);
        }
    });
    let server = McpServer::new(socket, false, None);
    // a null (or anything else) in a five-item region used to be dropped, shifting [10, 20, 30, 40] into place
    for region in [json!([10, null, 20, 30, 40]), json!([10, 20, 30, 40, 50]), json!([10, "w", 20, 30])] {
        let req = CallToolRequestParams::new("iphone_tap").with_arguments(args(json!({
            "x": 80, "y": 100, "then": "screenshot", "then_region": region
        })));
        let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
        assert_eq!(result.is_error, Some(true), "{region}");
        let sc = result.structured_content.unwrap();
        assert_eq!(sc["delivery"], "not_sent", "{region}: {sc}");
        assert_eq!(sc["stage"], "preflight", "{region}: {sc}");
    }
    daemon.abort();
    assert!(seen.lock().unwrap().is_empty(), "the tap must not be sent: {:?}", seen.lock().unwrap());
}

/// one_gesture 把全是坐标点击的批量并成一个 TapSequence；混了别的步骤就报错，一步都不执行
#[test]
fn one_gesture_turns_taps_into_one_sequence() {
    let steps = batch_steps(&args(json!({"one_gesture": true, "steps": [
        {"tool": "iphone_tap", "x": 60, "y": 548},
        {"tool": "iphone_tap", "x": 23, "y": 548.5}
    ]})));
    let req = Request::TapSequence { points: vec![(60.0, 548.0), (23.0, 548.5)] };
    assert_eq!(steps, Ok(vec![Step::Request { tool: "iphone_tap".into(), req }]));
    for other in [
        json!({"tool": "iphone_tap_element", "text": "1"}),
        json!({"tool": "wait", "seconds": 0.1}),
        json!({"tool": "iphone_type_text", "text": "1"}),
    ] {
        let steps = json!({"one_gesture": true, "steps": [{"tool": "iphone_tap", "x": 1, "y": 2}, other]});
        assert!(batch_steps(&args(steps)).is_err());
    }
    // without it a batch of taps stays step by step
    let steps = batch_steps(&args(json!({"steps": [{"tool": "iphone_tap", "x": 1, "y": 2}]}))).unwrap();
    assert_eq!(
        steps,
        vec![Step::Request { tool: "iphone_tap".into(), req: Request::Tap { x: 1.0, y: 2.0, count: 1 } }]
    );
    // a step's count can't go into one gesture: an error, not one tap
    let steps = json!({"one_gesture": true, "steps": [{"tool": "iphone_tap", "x": 1, "y": 2, "count": 2}]});
    assert!(batch_steps(&args(steps)).is_err());
}

/// iphone_tap 不带 count 是点一下；count 要是 1 到 MAX_TAP_COUNT 的整数，给错了报错、不点，不悄悄改成 1
#[test]
fn tap_count_defaults_to_one_and_rejects_out_of_range() {
    let tap = |v: Value| to_request("iphone_tap", &args(v));
    assert_eq!(tap(json!({"x": 1, "y": 2})), Ok(Request::Tap { x: 1.0, y: 2.0, count: 1 }));
    assert_eq!(tap(json!({"x": 1, "y": 2, "count": 5})), Ok(Request::Tap { x: 1.0, y: 2.0, count: 5 }));
    for bad in [json!(0), json!(11), json!(2.5), json!(-1), json!("two")] {
        assert!(tap(json!({"x": 1, "y": 2, "count": bad})).is_err(), "{bad}");
    }
    // a batch step takes it too
    let steps = batch_steps(&args(json!({"steps": [{"tool": "iphone_tap", "x": 1, "y": 2, "count": 2}]})));
    let req = Request::Tap { x: 1.0, y: 2.0, count: 2 };
    assert_eq!(steps, Ok(vec![Step::Request { tool: "iphone_tap".into(), req }]));
}

#[test]
fn scroll_collection_is_bounded_and_changes_the_viewport() {
    let req = |v| {
        let args = args(v);
        check_args("iphone_scroll_collect", &args, &[], true)?;
        to_request("iphone_scroll_collect", &args)
    };
    let r = req(json!({"scroll": "up", "max_scrolls": 1, "filter": "Cell", "until": "General", "limit": 3})).unwrap();
    assert_eq!(
        r,
        Request::ScrollCollect(protocol::ScrollCollect {
            down: false,
            max_scrolls: 1,
            filter: "Cell".into(),
            until: "General".into(),
            limit: 3,
            x: None,
        })
    );
    // an iPad split view's sidebar
    let Request::ScrollCollect(scan) = req(json!({"x": 160})).unwrap() else { panic!() };
    assert_eq!(scan.x, Some(160.0));
    assert!(r.is_device_action());
    assert!(req(json!({})).is_ok());
    for bad in [
        json!({"scroll":"left"}),
        json!({"max_scrolls":0}),
        json!({"max_scrolls":16}),
        json!({"limit":0}),
        json!({"limit":151}),
        json!({"limit":2.5}),
        json!({"x":-1}),
        json!({"x":"sidebar"}),
        json!({"max_scroll":2}),
    ] {
        assert!(req(bad.clone()).is_err(), "{bad}");
    }
    let result = to_result(Response::text_data(
        "row limit reached",
        Default::default(),
        Some(protocol::Data::ScrollCollection {
            stop_reason: protocol::ScrollStop::Limit,
            scrolls: 2,
            rows: vec![protocol::ScrollRow {
                kind: "Cell".into(),
                label: "One".into(),
                name: "".into(),
                value: "".into(),
            }],
            matched: None,
        }),
    ));
    let data = result.structured_content.unwrap();
    assert_eq!(data["stop_reason"], "limit");
    assert_eq!(data["rows"][0]["label"], "One");
    assert!(data["matched"].is_null());
}

#[test]
fn alert_check_after_actions_but_not_buttons_or_reads() {
    assert!(wants_alert_check(&Request::Swipe { from: (0.0, 0.0), to: (1.0, 1.0), seconds: 0.3, hold: 0.0 }));
    assert!(wants_alert_check(&Request::LaunchApp { app: "微信".into() }));
    assert!(!wants_alert_check(&Request::PressButton { button: "home".into() }));
    assert!(!wants_alert_check(&Request::TerminateApp { app: "微信".into() }));
    assert!(!wants_alert_check(&Request::Status));
}

#[test]
fn toolkit_tools_plus_wait_for_batch_and_devices() {
    let names: Vec<_> = tools().iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names.len(), 22);
    // the developer tools only with IPHONE_CONTROL_DEV_TOOLS
    let dev: Vec<_> = tools_with(true).iter().skip(22).map(|t| t.name.to_string()).collect();
    assert_eq!(dev, DEV_TOOLS);
    assert_eq!(tools_with(false).len(), 22);
    for n in [
        "iphone_status",
        "iphone_screenshot",
        "iphone_scroll_collect",
        "iphone_tap_element",
        "iphone_pinch",
        "iphone_fill_secret",
        "iphone_annotate",
        "iphone_open_url",
        "iphone_wait_auth",
        "iphone_list_devices",
        "iphone_select_device",
    ] {
        assert!(names.contains(&n.to_owned()), "{n}");
    }
    for t in tools_with(true).into_iter().filter(|t| t.name != "iphone_batch") {
        let no_required = t.input_schema.get("required").unwrap().as_array().unwrap().is_empty();
        assert_eq!(to_request(&t.name, &Map::new()).is_ok(), no_required, "{}", t.name);
    }
}

/// 注解与工具实际行为一致：看界面的只读，改界面的不是；每个参数都有说明
#[test]
fn annotations_and_param_docs() {
    for t in tools_with(true) {
        let a = t.annotations.as_ref().unwrap_or_else(|| panic!("{} 没有注解", t.name));
        assert!(a.title.is_some(), "{}", t.name);
        let probe = || {
            let props = t.input_schema["properties"].as_object().unwrap();
            let mut m = Map::new();
            for k in t.input_schema["required"].as_array().unwrap() {
                let k = k.as_str().unwrap();
                let v = match props[k]["type"].as_str() {
                    Some("number") => json!(1),
                    Some("array") => json!([{"tool": "wait", "seconds": 0}]),
                    _ if k == "button" => json!("home"),
                    _ if k == "kind" => json!("clear"),
                    _ => json!("x"),
                };
                m.insert(k.to_owned(), v);
            }
            m
        };
        let read_only = match to_request(&t.name, &probe()) {
            Ok(r) => !r.is_device_action(),
            Err(_) => false, // iphone_batch
        };
        assert_eq!(a.read_only_hint, Some(read_only), "{}", t.name);
        for (k, v) in t.input_schema["properties"].as_object().unwrap() {
            let d = v["description"].as_str().unwrap_or_default();
            assert!(!d.is_empty(), "{}.{k} 缺少说明", t.name);
        }
    }
}

#[test]
fn defaults_match_toolkit() {
    assert_eq!(
        to_request("iphone_list_elements", &Map::new()).unwrap(),
        Request::ListElements { filter: String::new(), limit: 150, max_age_ms: 0, keep_locked: false }
    );
    assert_eq!(
        to_request("iphone_swipe", &args(json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4}))).unwrap(),
        Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.0 }
    );
    assert_eq!(
        to_request("iphone_long_press", &args(json!({"x": 1, "y": 2}))).unwrap(),
        Request::LongPress { x: 1.0, y: 2.0, seconds: 1.0 }
    );
    assert_eq!(
        to_request("iphone_type_text", &args(json!({"text": "设置"}))).unwrap(),
        Request::TypeText { text: "设置".into(), submit: false }
    );
}

#[test]
fn then_is_offered_on_actions_only() {
    let has_then = |name: &str| {
        let t = tools().into_iter().find(|t| t.name == name).unwrap();
        t.input_schema["properties"].get("then").is_some()
    };
    for n in
        ["iphone_tap", "iphone_tap_element", "iphone_swipe", "iphone_type_text", "iphone_launch_app", "iphone_batch"]
    {
        assert!(has_then(n), "{n}");
    }
    for n in ["iphone_status", "iphone_screenshot", "iphone_list_elements", "iphone_wait_for"] {
        assert!(!has_then(n), "{n}");
    }
    let then = |v: Value| parse_then(&args(v)).map(|o| o.then);
    assert_eq!(parse_then(&Map::new()).unwrap(), ThenOpts { then: Then::None, settle_ms: THEN_SETTLE_MS });
    assert_eq!(then(json!({"then": "elements", "then_filter": "设置"})).unwrap(), Then::Elements("设置".into()));
    assert_eq!(then(json!({"then": "screenshot"})).unwrap(), Then::Screenshot(None));
    assert_eq!(
        then(json!({"then": "screenshot", "then_region": [0, 295, 430, 460]})).unwrap(),
        Then::Screenshot(Some((0.0, 295.0, 430.0, 460.0)))
    );
    assert!(then(json!({"then": "screenshot", "then_region": [0, 1, 2]})).is_err());
    assert!(then(json!({"then": "screenshot", "then_region": [0, 1, 0, 5]})).is_err());
    assert!(then(json!({"then": "video"})).is_err());
    assert_eq!(parse_then(&args(json!({"then": "screenshot", "then_settle": 5}))).unwrap().settle_ms, 5000);
    assert!(parse_then(&args(json!({"then_settle": 30}))).is_err());
}

/// #158: an argument the tool doesn't take is refused, not dropped (a wait for disappearance ran as a wait for
/// appearance and answered at once)
#[test]
fn unknown_arguments_are_refused() {
    // an argument from another version (here: misspelt) is refused and the tool's own are listed
    let e = check_args("iphone_wait_for", &args(json!({"text": "飞行模式", "until": "disappeared"})), &[], true)
        .unwrap_err();
    assert!(e.contains("until") && e.contains("state") && e.contains("timeout"), "{e}");
    assert!(check_args("iphone_wait_for", &args(json!({"text": "x", "state": "disappeared"})), &[], true).is_ok());
    assert!(check_args("iphone_type_text", &args(json!({"text": "", "replace": true})), &[], true).is_ok());
    // misspelt
    assert!(check_args("iphone_type_text", &args(json!({"text": "a", "sumbit": true})), &[], true).is_err());
    // every documented argument, then on an action, null for a default
    assert!(
        check_args(
            "iphone_type_text",
            &args(json!({"text": "a", "submit": true, "then": "elements",
        "then_filter": "x", "then_settle": 1})),
            &[],
            true
        )
        .is_ok()
    );
    assert!(check_args("iphone_list_elements", &args(json!({"limit": null})), &[], true).is_ok());
    // then only where the schema lists it
    assert!(check_args("iphone_screenshot", &args(json!({"then": "elements"})), &[], true).is_err());
    assert!(check_args("iphone_status", &args(json!({})), &[], true).is_ok());
    assert!(check_args("iphone_batch", &args(json!({"steps": [], "then": "screenshot"})), &[], true).is_ok());
    // developer tools and the confirm tool have their own; a tool this server doesn't know is left alone
    assert!(check_args("iphone_web_eval", &args(json!({"expression": "1", "timeout": 2})), &[], true).is_ok());
    assert!(check_args(task::CONFIRM_TOOL, &args(json!({"action": "a", "detail": "b", "x": 1})), &[], false).is_err());
    assert!(check_args("no_such_tool", &args(json!({"x": 1})), &[], true).is_ok());
}

#[test]
fn batch_steps_refuse_unknown_arguments() {
    let bad = |step: Value| {
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || batch_steps(&args(json!({"steps": [step]}))).unwrap_err())
    };
    let e = bad(json!({"tool": "iphone_wait_for", "text": "x", "until": "disappeared"}));
    assert!(e.contains("第 1 步") && e.contains("until"), "{e}");
    // a step's then would be ignored (the batch's then applies): refused, not dropped
    assert!(bad(json!({"tool": "iphone_tap", "x": 1, "y": 2, "then": "elements"})).contains("then"));
    assert!(bad(json!({"tool": "wait", "seconds": 1, "secs": 2})).contains("secs"));
}

#[test]
fn element_lists_declare_their_output_schema() {
    let tools = standard_tools();
    let declared: Vec<_> = tools.iter().filter(|t| t.output_schema.is_some()).map(|t| &*t.name).collect();
    assert_eq!(declared, ["iphone_list_elements"]);
    let schema = tools.iter().find(|t| t.name == "iphone_list_elements").and_then(|t| t.output_schema.clone());
    assert_eq!(schema.unwrap()["required"], json!(["elements"]));
}

#[test]
fn batch_steps_are_checked_before_anything_runs() {
    let steps = batch_steps(&args(json!({"steps": [
        {"tool": "iphone_tap_element", "text": "One"},
        {"tool": "wait", "seconds": 0.5},
        {"tool": "iphone_tap", "x": 1, "y": 2},
        {"tool": "iphone_wait_for", "text": "完成", "timeout": 3}
    ]})))
    .unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[1], Step::Wait(std::time::Duration::from_millis(500)));
    assert_eq!(
        steps[3],
        Step::Request {
            tool: "iphone_wait_for".into(),
            req: Request::WaitFor {
                text: "完成".into(),
                timeout_ms: 3000,
                selector: protocol::ElementSelector::default()
            }
        }
    );
    // 第 2 步参数错：一步都不执行，报出是第几步
    let e = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        batch_steps(&args(json!({"steps": [{"tool": "iphone_tap", "x": 1, "y": 2}, {"tool": "iphone_tap", "x": 1}]})))
            .unwrap_err()
    });
    assert!(e.contains("第 2 步"), "{e}");
    // 看界面的工具、未知工具、批量套批量都不行
    for bad in ["iphone_screenshot", "iphone_batch", "rm"] {
        assert!(batch_steps(&args(json!({"steps": [{"tool": bad}]}))).is_err(), "{bad}");
    }
    assert!(batch_steps(&args(json!({"steps": [{"tool": "wait", "seconds": 9}]}))).is_err());
    assert!(batch_steps(&args(json!({"steps": []}))).is_err());
    let many: Vec<Value> = (0..21).map(|_| json!({"tool": "wait", "seconds": 0})).collect();
    assert!(batch_steps(&args(json!({"steps": many}))).is_err());
}

#[test]
fn reuse_elements_only_affects_tap_element_steps() {
    let scoped = batch_steps(&args(json!({"reuse_elements": true, "steps": [
        {"tool":"iphone_tap_element","text":"Delete","within":"Alice"},
        {"tool":"iphone_tap_element","text":"Cancel","within_kind":"Alert"}
    ]})))
    .unwrap();
    assert!(
        scoped.iter().all(|step| matches!(step, Step::Request { req: Request::TapElement { max_age_ms: 0, .. }, .. }))
    );
    let steps = |reuse: bool| {
        batch_steps(&args(json!({"reuse_elements": reuse, "steps": [
            {"tool": "iphone_tap_element", "text": "One"},
            {"tool": "iphone_tap", "x": 1, "y": 2}
        ]})))
        .unwrap()
    };
    assert_eq!(
        steps(true)[0],
        Step::Request {
            tool: "iphone_tap_element".into(),
            req: Request::TapElement {
                text: "One".into(),
                index: 0,
                max_age_ms: BATCH_REUSE_MS,
                scroll: None,
                selector: protocol::ElementSelector::default(),
                method: protocol::TapMethod::Auto,
            }
        }
    );
    assert!(matches!(&steps(false)[0], Step::Request { req: Request::TapElement { max_age_ms: 0, .. }, .. }));
    assert_eq!(steps(true)[1], steps(false)[1]);
}

#[test]
fn missed_tap_is_read_from_outcome() {
    let missed = protocol::Outcome { tapped_nothing: true, ..Default::default() };
    assert!(tap_missed(Some(&missed)));
    assert!(!tap_missed(Some(&protocol::Outcome::default())));
    assert!(!tap_missed(None));
}

#[test]
fn wait_for_timeout_is_bounded() {
    assert_eq!(
        to_request("iphone_wait_for", &args(json!({"text": "x"}))).unwrap(),
        Request::WaitFor { text: "x".into(), timeout_ms: 5000, selector: protocol::ElementSelector::default() }
    );
    assert_eq!(
        to_request("iphone_wait_for", &args(json!({"text": "", "id": "spinner", "state": "disappeared"}))).unwrap(),
        Request::WaitForDisappearance {
            text: String::new(),
            timeout_ms: 5000,
            selector: protocol::ElementSelector { id: Some("spinner".into()), ..Default::default() },
        }
    );
    assert_eq!(
        to_request(
            "iphone_wait_for",
            &args(json!({"text": "Saved", "within": "Alice", "within_kind": "Sheet", "timeout": 3}))
        )
        .unwrap(),
        Request::WaitFor {
            text: "Saved".into(),
            timeout_ms: 3000,
            selector: protocol::ElementSelector {
                within: Some("Alice".into()),
                within_kind: Some("Sheet".into()),
                ..Default::default()
            },
        }
    );
    assert!(to_request("iphone_wait_for", &args(json!({"text": "x", "timeout": 60}))).is_err());
}

#[test]
fn text_replacement_is_forwarded_only_when_requested() {
    let changed = to_request("iphone_type_text", &args(json!({"text": "蓝牙", "replace": true}))).unwrap();
    assert_eq!(serde_json::to_value(changed).unwrap()["op"], "replace_text");
    let default = to_request("iphone_type_text", &args(json!({"text": "蓝牙"}))).unwrap();
    assert_eq!(serde_json::to_value(default).unwrap()["op"], "type_text");
}

#[test]
fn wait_for_accepts_disappeared_and_rejects_unknown_state() {
    let req = to_request("iphone_wait_for", &args(json!({"text": "设置", "state": "disappeared"}))).unwrap();
    assert_eq!(serde_json::to_value(req).unwrap()["op"], "wait_for_disappearance");
    assert!(to_request("iphone_wait_for", &args(json!({"text": "设置", "state": "any"}))).is_err());
}

#[test]
fn element_limit_is_reported_in_structured_content() {
    let reply: Response = serde_json::from_value(json!({
        "kind": "text", "text": "one element, 16 more",
        "data": {
            "type": "elements",
            "elements": [{"type":"Button","label":"设置","x":16,"y":16,"width":44,"height":44}],
            "matched_count": 17, "truncated": true
        }
    }))
    .unwrap();
    let result = serde_json::to_value(to_result(reply)).unwrap();
    assert_eq!(result["structuredContent"]["elements"].as_array().unwrap().len(), 1);
    assert_eq!(result["structuredContent"]["matched_count"], 17);
    assert_eq!(result["structuredContent"]["truncated"], true);
}

#[test]
fn wrong_typed_parameters_are_errors_not_defaults() {
    let args = |v: Value| v.as_object().unwrap().clone();
    assert!(to_request("iphone_tap_element", &args(json!({"text": "设置", "index": -1}))).is_err());
    assert!(to_request("iphone_list_elements", &args(json!({"limit": 1.5}))).is_err());
    assert!(to_request("iphone_swipe", &args(json!({"from_x": 1, "from_y": 2, "to_x": "x", "to_y": 4}))).is_err());
    // 写成字符串的数字照收（toolkit 的 pydantic 也收）
    assert_eq!(
        to_request("iphone_tap_element", &args(json!({"text": "设置", "index": "2"}))).unwrap(),
        Request::TapElement {
            text: "设置".into(),
            index: 2,
            max_age_ms: 0,
            scroll: None,
            selector: protocol::ElementSelector::default(),
            method: protocol::TapMethod::Auto,
        }
    );
    assert_eq!(
        to_request("iphone_list_elements", &args(json!({"limit": null}))).unwrap(),
        Request::ListElements { filter: String::new(), limit: 150, max_age_ms: 0, keep_locked: false }
    );
}

#[test]
fn screenshot_region_needs_all_four() {
    assert_eq!(
        to_request("iphone_screenshot", &Map::new()).unwrap(),
        Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }
    );
    assert_eq!(
        to_request("iphone_screenshot", &args(json!({"x": 0, "y": 55, "width": 430, "height": 40}))).unwrap(),
        Request::Screenshot {
            region: Some((0.0, 55.0, 430.0, 40.0)),
            max_age_ms: 0,
            grid: false,
            mark_last_tap: false
        }
    );
    assert_eq!(
        to_request("iphone_screenshot", &args(json!({"grid": true, "mark_last_tap": true}))).unwrap(),
        Request::Screenshot { region: None, max_age_ms: 0, grid: true, mark_last_tap: true }
    );
    assert_eq!(
        to_request(
            "iphone_screenshot",
            &args(json!({"x": 10, "y": 20, "width": 100, "height": 80, "grid": true, "mark_last_tap": false}))
        )
        .unwrap(),
        Request::Screenshot {
            region: Some((10.0, 20.0, 100.0, 80.0)),
            max_age_ms: 0,
            grid: true,
            mark_last_tap: false
        }
    );
    assert!(to_request("iphone_screenshot", &args(json!({"grid": "maybe"}))).is_err());
    assert!(to_request("iphone_screenshot", &args(json!({"mark_last_tap": 1}))).is_err());
    assert_eq!(
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            to_request("iphone_screenshot", &args(json!({"x": 10, "y": 10}))).unwrap_err()
        }),
        "放大区域要同时给出 x、y、width、height"
    );
}

/// 回归用例 #17：预期内的错误要作为工具错误、带可读文字返回
#[test]
fn errors_become_tool_errors_with_text() {
    let r = to_result(Response::error("button 只能是 home / volume_up / volume_down / lock"));
    assert_eq!(r.is_error, Some(true));
    assert!(matches!(&r.content[0], ContentBlock::Text(t) if t.text.contains("button 只能是")));
    let img = to_result(Response::image("AAAA".into(), "430x932 点".into(), None));
    assert_eq!(img.content.len(), 2);
    assert!(img.structured_content.is_none());
    let with_geo = to_result(Response::image(
        "AAAA".into(),
        "430x932 点".into(),
        Some(protocol::ImageGeometry {
            width: 430,
            height: 932,
            point_width: 430.0,
            point_height: 932.0,
            region: protocol::ImageRegion { x: 0.0, y: 0.0, width: 430.0, height: 932.0 },
            coordinate_scale: 1.0,
        }),
    ));
    let sc = with_geo.structured_content.unwrap();
    assert_eq!(sc["type"], "screenshot");
    assert_eq!(sc["point_width"], 430.0);
    assert_eq!(sc["coordinate_scale"], 1.0);
    assert!(to_request("iphone_nope", &Map::new()).is_err());

    assert!(!wants_alert_check(&Request::ElementAt { x: 10.0, y: 20.0 }));
    let hit = to_result(Response::text_data(
        "Button \"Wi-Fi\" @(195,142) 358x44 pid=42",
        Default::default(),
        Some(protocol::Data::Element {
            element: Some(Box::new(protocol::HitElementData {
                element: protocol::ElementData {
                    kind: "Button".into(),
                    label: "Wi-Fi".into(),
                    x: 16.0,
                    y: 120.0,
                    width: 358.0,
                    height: 44.0,
                },
                name: "WIFI".into(),
                value: String::new(),
                pid: Some(42),
                object_id: Some(7),
                traits: Some(1),
                enabled: Some(true),
            })),
            absence_unverified: false,
        }),
    ));
    let hit_sc = hit.structured_content.unwrap();
    assert_eq!(hit_sc["type"], "element");
    assert_eq!(hit_sc["element"]["type"], "Button");
    assert_eq!(hit_sc["element"]["pid"], 42);
    let empty_hit = to_result(Response::text_data(
        "No element found at (10, 20)",
        Default::default(),
        Some(protocol::Data::Element { element: None, absence_unverified: false }),
    ));
    let empty_sc = empty_hit.structured_content.unwrap();
    assert_eq!(empty_sc["type"], "element");
    assert!(empty_sc["element"].is_null());
}

#[tokio::test]
async fn then_screenshot_reuses_settled_frame_only_when_settle_succeeded() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None);
    let call = |arguments: Value| {
        let req = CallToolRequestParams::new("iphone_tap").with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            result
        }
    };
    let daemon = async {
        let ready = || Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string());
        let img = || Response::image("AAAA".into(), "430x932".into(), None);
        let steps = [
            // 1. settle succeeds -> screenshot carries max_age_ms = THEN_SETTLE_MS
            ("daemon", None, ready()),
            ("tap", None, Response::text("Tapped")),
            ("settle", None, Response::text("Picture still")),
            ("screenshot", Some(THEN_SETTLE_MS), img()),
            // 2. settle fails -> screenshot omits max_age_ms (0) so a fresh frame is fetched
            ("daemon", None, ready()),
            ("tap", None, Response::text("Tapped")),
            ("settle", None, Response::error("settle failed")),
            ("screenshot", Some(0), img()),
        ];
        for (op, expect_max_age, reply) in steps {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if op == "daemon" {
                assert_eq!(req["op"], "daemon");
            } else {
                assert_eq!(req["request"]["op"], op);
                if let Some(expected) = expect_max_age {
                    if expected == 0 {
                        assert!(req["request"].get("max_age_ms").is_none(), "expected omitted max_age_ms: {req}");
                    } else {
                        assert_eq!(req["request"]["max_age_ms"], expected, "{req}");
                    }
                }
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };
    let client = async {
        let ok = call(json!({"x": 10, "y": 20, "then": "screenshot"})).await;
        assert_ne!(ok.is_error, Some(true));
        let after_fail = call(json!({"x": 10, "y": 20, "then": "screenshot"})).await;
        assert_ne!(after_fail.is_error, Some(true));
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn silent_device_switch_blocks_actions_until_observed_or_selected() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None);
    let call = |name: &'static str, arguments: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            result
        }
    };
    let snap = |udid: &str, name: &str, ep: &str| {
        Response::text(json!({"device": {"udid": udid, "name": name}, "endpoint_id": ep}).to_string())
    };
    let dev_a = protocol::ResponseDevice { udid: "PHONE-A".into(), name: "iPhone".into() };
    let dev_b = protocol::ResponseDevice { udid: "IPAD-B".into(), name: "iPad".into() };
    let daemon = async {
        // Expected daemon requests:
        // 1. iphone_screenshot on A (tagged with ResponseDevice -> zero extra daemon IPC!) -> binds A
        // 2. daemon switched to B; iphone_tap -> daemon snapshot returns B -> REFUSED (no tap sent!)
        // 3. iphone_batch -> daemon snapshot returns B -> REFUSED (no steps sent!)
        // 4. iphone_screenshot on B (tagged with ResponseDevice -> zero extra daemon IPC!) -> warns & rebinds to B
        // 5. iphone_tap on B -> daemon snapshot returns B -> ALLOWED, tap + alert_check sent to B
        // 6. daemon switched back to A; iphone_list_devices (legacy untagged reply -> falls back to daemon snapshot)
        //    -> warns & rebinds to A
        // 7. iphone_select_device("IPAD-B") -> clears session binding (and sends source="mcp")
        // 8. iphone_tap on B -> daemon snapshot returns B -> ALLOWED, tap + alert_check sent to B
        let exchanges = [
            ("screenshot", Response::image("AAAA".into(), "430x932".into(), None).with_device(Some(dev_a.clone()))),
            ("daemon", snap("IPAD-B", "iPad", "usb:2")),
            ("daemon", snap("IPAD-B", "iPad", "usb:2")),
            ("screenshot", Response::image("BBBB".into(), "744x1133".into(), None).with_device(Some(dev_b.clone()))),
            ("daemon", snap("IPAD-B", "iPad", "usb:2")),
            ("tap", Response::text("Tapped B")),
            ("alert_check", Response::text("")),
            ("list_devices", Response::text("iPhone (controlling)\niPad")),
            ("daemon", snap("PHONE-A", "iPhone", "wifi:3")),
            ("select_device", Response::text("Switched to iPad")),
            ("daemon", snap("IPAD-B", "iPad", "usb:4")),
            ("tap", Response::text("Tapped B again")),
            ("alert_check", Response::text("")),
        ];
        for (expected_op, reply) in exchanges {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = if req["op"] == protocol::ON_ENDPOINT {
                req["request"]["op"].as_str().unwrap()
            } else {
                req["op"].as_str().unwrap()
            };
            assert_eq!(op, expected_op, "unexpected request: {req}");
            if op == "select_device" {
                assert_eq!(req["source"], "mcp", "MCP select_device must report source=mcp: {req}");
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };
    let client = async {
        // 1. First observation binds the session to PHONE-A without warning (and without an extra daemon IPC)
        let shot_a = call("iphone_screenshot", json!({})).await;
        assert_ne!(shot_a.is_error, Some(true));
        assert!(matches!(&shot_a.content[1], ContentBlock::Text(t) if t.text == "430x932"));

        // 2. Daemon silently switched to IPAD-B -> tap is refused before reaching daemon
        let blocked_tap = call("iphone_tap", json!({"x": 100, "y": 200})).await;
        assert_eq!(blocked_tap.is_error, Some(true));
        let data = blocked_tap.structured_content.unwrap();
        assert_eq!(data["delivery"], "not_sent");
        assert_eq!(data["stage"], "preflight");
        assert!(
            matches!(&blocked_tap.content[0], ContentBlock::Text(t) if t.text.contains("PHONE-A") && t.text.contains("IPAD-B"))
        );

        // 3. Batch is also refused without sending any step, because refusal did not overwrite session binding
        let blocked_batch = call("iphone_batch", json!({"steps": [{"tool": "iphone_tap", "x": 1, "y": 2}]})).await;
        assert_eq!(blocked_batch.is_error, Some(true));
        assert!(
            matches!(&blocked_batch.content[0], ContentBlock::Text(t) if t.text.contains("PHONE-A") && t.text.contains("IPAD-B"))
        );

        // 4. Observing the new device reports the switch and rebinds the session to IPAD-B
        let shot_b = call("iphone_screenshot", json!({})).await;
        assert_ne!(shot_b.is_error, Some(true));
        assert!(
            matches!(&shot_b.content[1], ContentBlock::Text(t) if t.text.contains("PHONE-A") && t.text.contains("IPAD-B") && t.text.contains("744x1133"))
        );

        // 5. Subsequent action on IPAD-B is now allowed
        let tap_b = call("iphone_tap", json!({"x": 50, "y": 60})).await;
        assert_ne!(tap_b.is_error, Some(true));

        // 6. iphone_list_devices (with legacy untagged response) falls back to Request::Daemon, notices switch and rebinds to PHONE-A
        let listed = call("iphone_list_devices", json!({})).await;
        assert_ne!(listed.is_error, Some(true));
        assert!(
            matches!(&listed.content[0], ContentBlock::Text(t) if t.text.contains("IPAD-B") && t.text.contains("PHONE-A"))
        );

        // 7. Explicit iphone_select_device clears session binding so acting on IPAD-B works immediately
        let sel = call("iphone_select_device", json!({"device": "IPAD-B"})).await;
        assert_ne!(sel.is_error, Some(true));
        let tap_b2 = call("iphone_tap", json!({"x": 10, "y": 20})).await;
        assert_ne!(tap_b2.is_error, Some(true));
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn alert_checked_outcome_skips_redundant_alert_check_in_single_and_batch_calls() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None);
    let call = |name: &'static str, arguments: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(result) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            result
        }
    };
    let checked = protocol::Outcome { alert_checked: true, ..Default::default() };
    let unconfirmed_paste =
        protocol::Outcome { field_verified: Some(false), paste_prompt_unconfirmed: true, ..Default::default() };
    let unchecked = protocol::Outcome::default();
    let snap =
        || Response::text(json!({"device": {"udid": "PHONE-A", "name": "iPhone"}, "endpoint_id": "usb:1"}).to_string());
    let daemon = async {
        // Expected daemon requests in exact order (each action first queries `daemon` for session device binding):
        // 1. iphone_launch_app (alert_checked=true)  -> NO trailing alert_check
        // 2. iphone_launch_app (alert_checked=false) -> MUST send trailing alert_check
        // 3. iphone_open_url   (alert_checked=true)  -> NO trailing alert_check
        // 4. iphone_batch ending with launch_app (alert_checked=true)  -> NO trailing alert_check
        // 5. iphone_batch ending with launch_app (alert_checked=false) -> MUST send trailing alert_check
        // 6. iphone_batch ending with type_text (paste_prompt_unconfirmed=true) -> NO trailing alert_check
        let exchanges = [
            ("daemon", snap()),
            ("launch_app", Response::text_with("Launched A", checked.clone())),
            ("daemon", snap()),
            ("launch_app", Response::text_with("Launched B", unchecked.clone())),
            ("alert_check", Response::text("")),
            ("daemon", snap()),
            ("open_url", Response::text_with("Opened URL", checked.clone())),
            ("daemon", snap()),
            ("launch_app", Response::text_with("Batch launched A", checked)),
            ("daemon", snap()),
            ("launch_app", Response::text_with("Batch launched B", unchecked)),
            ("alert_check", Response::text("")),
            ("daemon", snap()),
            ("type_text", Response::text_with("Typed unconfirmed", unconfirmed_paste)),
        ];
        for (expected_op, reply) in exchanges {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = if req["op"] == protocol::ON_ENDPOINT {
                req["request"]["op"].as_str().unwrap()
            } else {
                req["op"].as_str().unwrap()
            };
            assert_eq!(op, expected_op, "unexpected daemon request: {req}");
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };
    let client = async {
        let r1 = call("iphone_launch_app", json!({"app": "com.example.a"})).await;
        assert_ne!(r1.is_error, Some(true));
        let r2 = call("iphone_launch_app", json!({"app": "com.example.b"})).await;
        assert_ne!(r2.is_error, Some(true));
        let r3 = call("iphone_open_url", json!({"url": "https://example.com"})).await;
        assert_ne!(r3.is_error, Some(true));
        let r4 = call("iphone_batch", json!({"steps": [{"tool": "iphone_launch_app", "app": "com.example.a"}]})).await;
        assert_ne!(r4.is_error, Some(true));
        let r5 = call("iphone_batch", json!({"steps": [{"tool": "iphone_launch_app", "app": "com.example.b"}]})).await;
        assert_ne!(r5.is_error, Some(true));
        let r6 = call("iphone_batch", json!({"steps": [{"tool": "iphone_type_text", "text": "x"}]})).await;
        assert_ne!(r6.is_error, Some(true));
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[test]
fn http_service_configures_extended_session_and_sse_keep_alive() {
    let svc = http_service(PathBuf::from("/tmp/ictl-test.sock"));
    assert_eq!(svc.config.sse_keep_alive, Some(HTTP_SSE_KEEP_ALIVE));
    assert!(svc.config.allowed_hosts.is_empty());
    let mgr = http_session_manager();
    assert_eq!(mgr.inner.session_config.keep_alive, Some(HTTP_SESSION_KEEP_ALIVE));
    assert!(mgr.inner.session_config.keep_alive.unwrap() >= Duration::from_secs(3600));
    assert_eq!(MAX_HTTP_SESSIONS, 64);
}

#[tokio::test]
async fn bounded_session_manager_evicts_lru_at_cap_and_closes_task_sessions() {
    use rmcp::transport::streamable_http_server::session::SessionManager;

    let (_, _, sessions) = http_service_with_sessions(PathBuf::from("/tmp/ictl-test.sock"), None, 2);
    assert_eq!(sessions.max_sessions(), 2);

    // Create 2 sessions (fills cap) via the underlying SessionManager trait.
    let mgr = BoundedSessionManager::new(2);
    let (s1, _t1) = mgr.create_session().await.unwrap();
    let (s2, _t2) = mgr.create_session().await.unwrap();
    assert_eq!(mgr.active_sessions().await, 2);
    assert!(mgr.has_session(&s1).await.unwrap());
    assert!(mgr.has_session(&s2).await.unwrap());

    // Touch s1 so s2 becomes the least-recently-used session.
    mgr.bind_task(s1.as_ref(), "id:task-1");
    mgr.touch(&s1);

    // Creating s3 must evict s2 (LRU), keeping s1 active and capping total count at 2.
    let (s3, _t3) = mgr.create_session().await.unwrap();
    assert_eq!(mgr.active_sessions().await, 2);
    assert!(mgr.has_session(&s1).await.unwrap(), "touched MRU session must survive eviction");
    assert!(!mgr.has_session(&s2).await.unwrap(), "LRU session must be evicted when cap is reached");
    assert!(mgr.has_session(&s3).await.unwrap());

    // Closing task-1 immediately tears down s1 while leaving unbound s3 intact.
    assert_eq!(mgr.close_task_sessions("id:task-1").await, 1);
    assert!(!mgr.has_session(&s1).await.unwrap());
    assert!(mgr.has_session(&s3).await.unwrap());
    assert_eq!(mgr.active_sessions().await, 1);
    assert_eq!(mgr.close_task_sessions("id:task-1").await, 0, "idempotent second close");
}

/// S4: a quiet task-bound `/mcp` session (e.g. waiting on `iphone_confirm`) survives 64 ordinary sessions churning
/// past `MAX_HTTP_SESSIONS`; when all slots are task-bound, eviction falls back to global LRU; and closing a task
/// tombstones its key so a late `bind_task` / `bind_task_keys` returns `false` without creating an orphan entry.
#[tokio::test]
async fn bounded_session_manager_protects_task_sessions_from_ordinary_eviction_and_rejects_closed_task_bind() {
    use rmcp::transport::streamable_http_server::session::SessionManager;

    let mgr = BoundedSessionManager::new(MAX_HTTP_SESSIONS);
    let (task_sid, _t_task) = mgr.create_session().await.unwrap();
    assert!(mgr.bind_task(task_sid.as_ref(), "id:active-task"));

    // Create 64 ordinary unbound sessions while `task_sid` stays completely silent (oldest `last_used`).
    let mut ordinary = Vec::new();
    for _ in 0..MAX_HTTP_SESSIONS {
        let (sid, _t) = mgr.create_session().await.unwrap();
        ordinary.push(sid);
    }
    assert_eq!(mgr.active_sessions().await, MAX_HTTP_SESSIONS);
    assert!(
        mgr.has_session(&task_sid).await.unwrap(),
        "quiet task-bound session must survive 64 ordinary sessions churning past MAX_HTTP_SESSIONS"
    );
    assert!(
        !mgr.has_session(&ordinary[0]).await.unwrap(),
        "oldest ordinary session must be evicted instead of the task-bound session"
    );
    assert!(mgr.has_session(ordinary.last().unwrap()).await.unwrap());

    // When EVERY session is bound to an active task, eviction falls back to global LRU across task sessions.
    let small = BoundedSessionManager::new(2);
    let (tb1, _t1) = small.create_session().await.unwrap();
    assert!(small.bind_task(tb1.as_ref(), "id:t1"));
    let (tb2, _t2) = small.create_session().await.unwrap();
    assert!(small.bind_task(tb2.as_ref(), "id:t2"));
    let (tb3, _t3) = small.create_session().await.unwrap();
    assert_eq!(small.active_sessions().await, 2);
    assert!(!small.has_session(&tb1).await.unwrap(), "all-task cap fallback must evict globally oldest task session");
    assert!(small.has_session(&tb2).await.unwrap());
    assert!(small.has_session(&tb3).await.unwrap());

    // Tombstone check: closing a task BEFORE a racing bind_task_keys rejects the late bind atomically (no partial key),
    // and closing by one key (`id:t2`) also tombstones sibling keys (`tok:t2`) bound on the closed session.
    assert!(small.bind_task_keys(tb2.as_ref(), &["id:t2".into(), "tok:t2".into()]));
    assert_eq!(small.close_task_sessions("id:t2").await, 1);
    assert!(!small.bind_task(tb3.as_ref(), "tok:t2"), "sibling task key must also be tombstoned on close");

    assert_eq!(small.close_task_sessions("id:t-ended").await, 0);
    assert!(
        !small.bind_task_keys(tb3.as_ref(), &["id:t-ended".into(), "tok:hash-ended".into()]),
        "binding to an already-closed task key must be refused"
    );
    assert!(small.close_session_by_id(tb3.as_ref()).await);
    assert!(!small.has_session(&tb3).await.unwrap());
}

#[tokio::test]
async fn call_tool_in_task_cancellation_emits_step_done_and_preserves_said() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let temp = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&temp).unwrap();

    let (tool_started_tx, tool_started_rx) = tokio::sync::oneshot::channel::<()>();
    let (step_done_tx, step_done_rx) = tokio::sync::oneshot::channel::<Value>();
    let daemon = tokio::spawn(async move {
        let mut started_tx = Some(tool_started_tx);
        let mut done_tx = Some(step_done_tx);
        let mut held_conns = Vec::new();
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            let mut reader = BufReader::new(&mut peer);
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            match req["op"].as_str() {
                Some("task_step") => {
                    let go = json!({"step": 7, "said": ["别点确认按钮"]}).to_string();
                    let reply = format!("{}\n", serde_json::to_string(&Response::text(go)).unwrap());
                    peer.write_all(reply.as_bytes()).await.unwrap();
                }
                Some("status") => {
                    // Stall until the MCP call is cancelled.
                    if let Some(tx) = started_tx.take() {
                        let _ = tx.send(());
                    }
                    held_conns.push(peer);
                }
                Some("task_step_done") => {
                    if let Some(tx) = done_tx.take() {
                        let _ = tx.send(req);
                    }
                    let more = json!({"step": 7, "said": ["顺便看下电量"]}).to_string();
                    let reply = format!("{}\n", serde_json::to_string(&Response::text(more)).unwrap());
                    peer.write_all(reply.as_bytes()).await.unwrap();
                    break;
                }
                _ => {}
            }
        }
        held_conns
    });

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        tool_started_rx.await.unwrap();
        let _ = cancel_tx.send(());
    });

    let server = McpServer::new(temp.clone(), true, None);
    let params = CallToolRequestParams::new("iphone_status");
    let resp = protocol::as_task(
        Some("tok-cancel".into()),
        None,
        server.call_tool_in_task_until(params, async {
            let _ = cancel_rx.await;
        }),
    )
    .await
    .unwrap();

    let CallToolResponse::Complete(res) = resp else {
        panic!("expected Complete response");
    };
    assert_eq!(res.is_error, Some(true));
    let texts: Vec<&str> = res.content.iter().filter_map(|c| c.as_text().map(|t| t.text.as_str())).collect();
    assert!(
        texts.first().is_some_and(|t| t.contains("别点确认按钮") && t.contains("顺便看下电量")),
        "cancelled tool result must prepend preserved `said` from before and after cancellation: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("调用已取消") || t.contains("Call cancelled")),
        "cancelled tool result must still carry cancellation text: {texts:?}"
    );

    let done_req = tokio::time::timeout(Duration::from_secs(2), step_done_rx).await.unwrap().unwrap();
    assert_eq!(done_req["step"], 7);
    assert_eq!(done_req["ok"], false);
    assert_eq!(done_req["steer"], true);
    assert_eq!(done_req["task"], "tok-cancel");

    daemon.abort();
}

/// A task's `iphone_type_text` with `secret`: announced to the daemon (the task's log, the viewer) with the text
/// hidden, and its result reported without it; the tool itself still types the real text
#[tokio::test]
async fn call_tool_in_task_hides_secret_text_from_the_tasks_log() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let temp = _dir.path().join("s.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&temp).unwrap();
    let daemon = tokio::spawn(async move {
        let (mut step, mut typed) = (None, Vec::new());
        while let Ok((mut peer, _)) = listener.accept().await {
            let mut line = String::new();
            if BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match req["op"].as_str() {
                Some("task_step") => {
                    step = Some(req.clone());
                    Response::text(json!({"step": 3, "said": []}).to_string())
                }
                Some("task_step_done") => {
                    let reply = format!("{}\n", serde_json::to_string(&Response::text("ok")).unwrap());
                    peer.write_all(reply.as_bytes()).await.unwrap();
                    return (step, req, typed);
                }
                // the action itself (and whatever the call asks first): fails, quoting what it typed
                _ => {
                    typed.push(req.clone());
                    Response::error("输入框里是 hunter2,不是要输入的内容")
                }
            };
            let reply = format!("{}\n", serde_json::to_string(&reply).unwrap());
            peer.write_all(reply.as_bytes()).await.unwrap();
        }
        panic!("the daemon's listener closed")
    });

    let server = McpServer::new(temp.clone(), true, None);
    let params = CallToolRequestParams::new("iphone_type_text")
        .with_arguments(json!({"text": "hunter2", "secret": true}).as_object().cloned().unwrap());
    let resp =
        protocol::as_task(Some("tok".into()), None, server.call_tool_in_task_until(params, std::future::pending()))
            .await
            .unwrap();
    let CallToolResponse::Complete(res) = resp else { panic!("expected Complete response") };
    let texts: Vec<&str> = res.content.iter().filter_map(|c| c.as_text().map(|t| t.text.as_str())).collect();
    assert!(texts.iter().any(|t| t.contains("hunter2")), "the agent still gets the whole result: {texts:?}");

    let (step, done, typed) = tokio::time::timeout(Duration::from_secs(5), daemon).await.unwrap().unwrap();
    let step = step.expect("the call was announced");
    assert_eq!(step["args"], json!({"text": task::HIDDEN, "secret": true}), "{step}");
    assert!(!done.to_string().contains("hunter2"), "{done}");
    assert!(done["text"].as_str().unwrap().contains(task::HIDDEN), "{done}");
    assert!(!typed.is_empty(), "the tool ran");
    // what the phone is asked to type is the real text
    let args = json!({"text": "hunter2", "secret": true}).as_object().cloned().unwrap();
    assert_eq!(to_request("iphone_type_text", &args), Ok(Request::TypeText { text: "hunter2".into(), submit: false }));
}

#[test]
fn requires_session_device_matches_every_pinned_tool() {
    for tool in tools_with(true) {
        let name = tool.name.as_ref();
        let takes_then = ARG_NAMES.get(name).is_some_and(|args| args.iter().any(|a| a == "then"));
        let expected_pinned = takes_then
            || matches!(
                name,
                "iphone_batch"
                    | "iphone_scroll_collect"
                    | "iphone_annotate"
                    | "iphone_install_app"
                    | "iphone_uninstall_app"
                    | "iphone_pull"
                    | "iphone_push"
                    | "iphone_web_eval"
            );
        assert_eq!(requires_session_device(name), expected_pinned, "requires_session_device mismatch for tool {name}");
        let is_select = name == "iphone_select_device";
        let is_observe = observes_device_tool(name);
        let roles = usize::from(expected_pinned) + usize::from(is_observe) + usize::from(is_select);
        assert_eq!(roles, 1, "tool {name} must belong to exactly one of pinned / observing / select_device");
    }
    assert!(!requires_session_device(task::CONFIRM_TOOL));
    assert!(!observes_device_tool(task::CONFIRM_TOOL));
}

#[test]
fn batch_rejects_one_gesture_combined_with_stop_on_app_change() {
    let err = batch_steps(&args(json!({
        "one_gesture": true,
        "stop_on_app_change": true,
        "steps": [
            {"tool": "iphone_tap", "x": 10, "y": 20},
            {"tool": "iphone_tap", "x": 30, "y": 40}
        ]
    })))
    .unwrap_err();
    assert!(err.contains("one_gesture") && err.contains("stop_on_app_change"), "{err}");
}

fn in_front(app: &str) -> Response {
    Response::text_with(
        format!("Foreground app: {app}"),
        protocol::Outcome { foreground_app: Some(app.into()), ..Default::default() },
    )
}

/// Runs one guarded batch against a daemon that expects exactly these requests, in order: the operation, the
/// `expect_app` it carries, and the answer. Returns whether it failed, its text, and the requests as sent
async fn guarded_batch(steps: Value, script: Vec<(&str, Option<&str>, Response)>) -> (bool, String, Vec<Value>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = dir.path().join("guard.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);
    let daemon = async {
        let device = Response::text(json!({"device": {"udid": "A"}, "endpoint_id": "usb:1"}).to_string());
        let mut sent = Vec::new();
        for (op, expect_app, reply) in std::iter::once(("daemon", None, device)).chain(script) {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let inner = if req["op"] == protocol::ON_ENDPOINT { req["request"].clone() } else { req.clone() };
            assert_eq!(inner["op"], op, "{req}");
            assert_eq!(req.get(protocol::EXPECT_APP).and_then(Value::as_str), expect_app, "{req}");
            sent.push(inner);
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
        sent
    };
    let client = async {
        let params = CallToolRequestParams::new("iphone_batch")
            .with_arguments(args(json!({"stop_on_app_change": true, "steps": steps})));
        let CallToolResponse::Complete(res) = server.call_tool_inner(params).await.unwrap() else { panic!() };
        (res.is_error == Some(true), res.content[0].as_text().unwrap().text.clone())
    };
    let (sent, (failed, text)) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
    (failed, text, sent)
}

/// The app is looked at before a wait too, without unlocking a phone that locked itself meanwhile; and the answer
/// keeps the daemon's word that it unlocked the phone at the start
#[tokio::test]
async fn a_guarded_wait_looks_without_unlocking_and_stops_when_the_app_changed() {
    let unlocked = Response::text_with(
        "Foreground app: A (the phone was locked and was unlocked first, which took 7.1 s)",
        protocol::Outcome { foreground_app: Some("A".into()), ..Default::default() },
    );
    let (failed, text, sent) = guarded_batch(
        json!([
            {"tool": "iphone_tap", "x": 1, "y": 1},
            {"tool": "wait", "seconds": 0.01},
            {"tool": "wait", "seconds": 0.01},
            {"tool": "iphone_tap", "x": 2, "y": 2}
        ]),
        vec![
            ("foreground_app", None, unlocked),
            ("tap", Some("A"), Response::text("Tapped")),
            ("foreground_app", None, in_front("A")),
            ("foreground_app", None, in_front("B")),
            ("alert_check", None, Response::text("")),
        ],
    )
    .await;
    assert!(failed, "{text}");
    assert!(text.contains("7.1 s") && text.contains("2. wait") && !text.contains("3. wait"), "{text}");
    assert!(sent[1].get("keep_locked").is_none(), "the start may unlock: {}", sent[1]);
    assert!([3, 4].iter().all(|&i| sent[i]["keep_locked"] == true), "{sent:?}");
}

/// After ending an app the batch goes on in the one the daemon saw come to the front; it doesn't look by itself, when
/// the phone may still name the app that ended
#[tokio::test]
async fn a_guarded_batch_goes_on_in_the_app_left_after_quitting_one() {
    let quit = Response::text_with(
        "Terminated A",
        protocol::Outcome { foreground_app: Some("com.apple.springboard".into()), ..Default::default() },
    );
    let (failed, text, _) = guarded_batch(
        json!([
            {"tool": "iphone_terminate_app", "app": "A"},
            {"tool": "wait", "seconds": 0.01},
            {"tool": "iphone_tap", "x": 1, "y": 1}
        ]),
        vec![
            ("foreground_app", None, in_front("A")),
            ("terminate_app", Some("A"), quit),
            ("tap", Some("com.apple.springboard"), Response::text("Tapped")),
            ("alert_check", None, Response::text("")),
        ],
    )
    .await;
    assert!(!failed, "{text}");
}

/// Stopped at a launch that never came to the front: an alert may be why, and nobody has looked for one yet
#[tokio::test]
async fn a_guarded_batch_stopped_at_a_slow_launch_still_reports_an_alert() {
    let slow = Response::text_with(
        "Launched A, but it didn't come to the foreground",
        protocol::Outcome { app_switch_unconfirmed: true, ..Default::default() },
    );
    let (failed, text, _) = guarded_batch(
        json!([{"tool": "iphone_launch_app", "app": "A"}, {"tool": "iphone_tap", "x": 1, "y": 1}]),
        vec![
            ("foreground_app", None, in_front("com.apple.springboard")),
            ("launch_app", None, slow),
            ("alert_check", None, Response::text("\nAn alert is in the way")),
        ],
    )
    .await;
    assert!(failed && text.contains("An alert is in the way"), "{text}");
}

#[tokio::test]
async fn batch_stop_on_app_change_aborts_on_unexpected_switch_and_attaches_then() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("batch-guard.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    let daemon = async {
        // Expected exchange: daemon snapshot -> baseline foreground_app ->
        // step 1 tap (with expect_app=Preferences) ->
        // step 2 tap (with expect_app=Preferences, refused under lock because Safari is front!) ->
        // settle -> screenshot (step 3 NEVER sent!)
        let script: [(&str, Option<&str>, Response); 6] = [
            ("daemon", None, Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string())),
            ("foreground_app", None, in_front("com.apple.Preferences")),
            ("tap", Some("com.apple.Preferences"), Response::text("Tapped (100,200)")),
            (
                "tap",
                Some("com.apple.Preferences"),
                Response::error(
                    "Foreground app changed to com.apple.mobilesafari (was com.apple.Preferences); action not sent",
                )
                .with_failure(Delivery::NotSent, FailureStage::Preflight),
            ),
            ("settle", None, Response::text("Settled")),
            ("screenshot", None, Response::image("AAAA".into(), "430x932 points".into(), None)),
        ];
        for (expected_op, expected_app, reply) in script {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = if req["op"] == "daemon" {
                req["op"].as_str().unwrap()
            } else {
                assert_eq!(req["op"], protocol::ON_ENDPOINT);
                req["request"]["op"].as_str().unwrap()
            };
            assert_eq!(op, expected_op, "unexpected request order: {req}");
            assert_eq!(req.get(protocol::EXPECT_APP).and_then(Value::as_str), expected_app, "{req}");
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        let params = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
            "stop_on_app_change": true,
            "then": "screenshot",
            "steps": [
                {"tool": "iphone_tap", "x": 100, "y": 200},
                {"tool": "iphone_tap", "x": 120, "y": 240},
                {"tool": "iphone_type_text", "text": "never-typed"}
            ]
        })));
        let CallToolResponse::Complete(res) = server.call_tool_inner(params).await.unwrap() else { panic!() };
        assert_eq!(res.is_error, Some(true));
        let first_text = res.content[0].as_text().unwrap().text.as_str();
        assert!(first_text.contains("com.apple.mobilesafari"), "{first_text}");
        assert!(first_text.contains("com.apple.Preferences"), "{first_text}");
        assert!(res.content.iter().any(|c| c.as_image().is_some()), "then=screenshot should attach image");
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn batch_stop_on_app_change_refreshes_baseline_after_explicit_app_switch() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("batch-refresh.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    let daemon = async {
        // Flow:
        // 1. daemon snapshot
        // 2. initial baseline: SpringBoard
        // 3. step 1: launch_app("Settings") -> returns confirmed outcome.foreground_app = Preferences (0 extra RTT!)
        // 4. step 2: tap(100, 200) with expect_app=Preferences
        // 5. step 3: press_button("home") with expect_app=Preferences -> returns confirmed outcome.foreground_app = SpringBoard
        // 6. step 4: wait(0.01) (skips redundant pre-wait query; clears skip flag)
        // 7. step 5: tap(50, 50) with expect_app=SpringBoard (checked under lock after wait)
        // 8. alert_check (for trailing tap)
        let launched = Response::text_with(
            "Launched com.apple.Preferences",
            protocol::Outcome { foreground_app: Some("com.apple.Preferences".into()), ..Default::default() },
        );
        let homed = Response::text_with(
            "Pressed home",
            protocol::Outcome { foreground_app: Some("com.apple.springboard".into()), ..Default::default() },
        );
        let script: [(&str, Option<&str>, Response); 7] = [
            ("daemon", None, Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string())),
            ("foreground_app", None, in_front("com.apple.springboard")),
            ("launch_app", None, launched),
            ("tap", Some("com.apple.Preferences"), Response::text("Tapped (100,200)")),
            ("press_button", Some("com.apple.Preferences"), homed),
            ("tap", Some("com.apple.springboard"), Response::text("Tapped (50,50)")),
            ("alert_check", None, Response::text("")),
        ];
        for (expected_op, expected_app, reply) in script {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = if req["op"] == "daemon" {
                req["op"].as_str().unwrap()
            } else {
                assert_eq!(req["op"], protocol::ON_ENDPOINT);
                req["request"]["op"].as_str().unwrap()
            };
            assert_eq!(op, expected_op, "unexpected request: {req}");
            assert_eq!(req.get(protocol::EXPECT_APP).and_then(Value::as_str), expected_app, "{req}");
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        let params = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "iphone_launch_app", "app": "com.apple.Preferences"},
                {"tool": "iphone_tap", "x": 100, "y": 200},
                {"tool": "iphone_press_button", "button": "home"},
                {"tool": "wait", "seconds": 0.01},
                {"tool": "iphone_tap", "x": 50, "y": 50}
            ]
        })));
        let CallToolResponse::Complete(res) = server.call_tool_inner(params).await.unwrap() else { panic!() };
        assert_ne!(res.is_error, Some(true), "{res:?}");
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn batch_stop_on_app_change_stops_on_unconfirmed_switch_and_never_unlocks_after_lock() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("batch-edge.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    // 1. Unconfirmed LaunchApp (blocked by alert / slow) must abort before step 2 instead of refreshing baseline.
    let daemon = async {
        let blocked = Response::text_with(
            "Launched com.apple.Preferences, but blocked by alert",
            protocol::Outcome { alert_reported: true, app_switch_unconfirmed: true, ..Default::default() },
        );
        let script = [
            // Batch 1: unconfirmed launch aborts before tap
            ("daemon", Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string())),
            ("foreground_app", in_front("com.apple.springboard")),
            ("launch_app", blocked),
            // Batch 2: [press_button("lock"), wait(0.01)] must make ZERO foreground_app calls (never unlocks!)
            ("daemon", Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string())),
            ("press_button", Response::text("Locked")),
            // Batch 3: [press_button("lock"), wait(0.01), tap] must stop before tap without sending it!
            ("daemon", Response::text(json!({"device":{"udid":"A"},"endpoint_id":"usb:1"}).to_string())),
            ("press_button", Response::text("Locked")),
        ];
        for (expected_op, reply) in script {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let op = if req["op"] == "daemon" {
                req["op"].as_str().unwrap()
            } else {
                assert_eq!(req["op"], protocol::ON_ENDPOINT);
                req["request"]["op"].as_str().unwrap()
            };
            assert_eq!(op, expected_op, "unexpected request: {req}");
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        let p1 = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "iphone_launch_app", "app": "com.apple.Preferences"},
                {"tool": "iphone_tap", "x": 100, "y": 200}
            ]
        })));
        let CallToolResponse::Complete(r1) = server.call_tool_inner(p1).await.unwrap() else { panic!() };
        assert_eq!(r1.is_error, Some(true), "unconfirmed app switch must stop batch: {r1:?}");

        let p2 = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "iphone_press_button", "button": "lock"},
                {"tool": "wait", "seconds": 0.01}
            ]
        })));
        let CallToolResponse::Complete(r2) = server.call_tool_inner(p2).await.unwrap() else { panic!() };
        assert_ne!(r2.is_error, Some(true), "lock + wait must succeed without unlocking: {r2:?}");

        let p3 = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "iphone_press_button", "button": "lock"},
                {"tool": "wait", "seconds": 0.01},
                {"tool": "iphone_tap", "x": 50, "y": 50}
            ]
        })));
        let CallToolResponse::Complete(r3) = server.call_tool_inner(p3).await.unwrap() else { panic!() };
        assert_eq!(r3.is_error, Some(true), "post-lock tap must be refused without sending: {r3:?}");
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[test]
fn explicit_invalid_scopes_never_become_global_searches() {
    for key in ["within", "within_kind"] {
        for v in [json!("  "), json!(null), json!(true), json!(123)] {
            let a = args(json!({"text":"Delete", (key):v}));
            for tool in ["iphone_tap_element", "iphone_wait_for"] {
                assert!(to_request(tool, &a).is_err());
            }
        }
    }
}

#[test]
fn iphone_app_logs_parses_after_seq_defaults_since_zero_and_exposes_structured_content() {
    // 1. Omitting `after_seq` keeps default `since_secs = 60`.
    let req_window = to_request("iphone_app_logs", &args(json!({}))).unwrap();
    assert_eq!(
        req_window,
        Request::AppLogs {
            process: String::new(),
            grep: String::new(),
            since_secs: 60,
            limit: 100,
            errors_only: false,
            after_seq: None,
        }
    );

    // 2. Passing `after_seq` without `since` sets `since_secs = 0` and preserves full u64 precision (> 2^53).
    let big_seq: u64 = 9_007_199_254_740_993;
    let req_cursor = to_request("iphone_app_logs", &args(json!({"after_seq": big_seq, "limit": 25}))).unwrap();
    assert_eq!(
        req_cursor,
        Request::AppLogs {
            process: String::new(),
            grep: String::new(),
            since_secs: 0,
            limit: 25,
            errors_only: false,
            after_seq: Some(big_seq),
        }
    );

    // 3. Explicit `since` alongside `after_seq` is respected.
    let req_both = to_request("iphone_app_logs", &args(json!({"after_seq": 10, "since": 30}))).unwrap();
    assert_eq!(
        req_both,
        Request::AppLogs {
            process: String::new(),
            grep: String::new(),
            since_secs: 30,
            limit: 100,
            errors_only: false,
            after_seq: Some(10),
        }
    );

    // 4. Negative or fractional `after_seq` is rejected.
    assert!(to_request("iphone_app_logs", &args(json!({"after_seq": -1}))).is_err());
    assert!(to_request("iphone_app_logs", &args(json!({"after_seq": 1.5}))).is_err());

    // 5. `to_result` attaches `Data::AppLogs` as `structured_content`.
    let resp = Response::Text {
        text: "1 lines match after seq 10 (cursor=11):".into(),
        outcome: None,
        data: Some(protocol::Data::AppLogs(Box::new(protocol::AppLogsData {
            cursor: 11,
            dropped: 0,
            more: false,
            cursor_reset: false,
            started_now: false,
            lines: vec![protocol::AppLogLine {
                seq: 11,
                age_secs: 1,
                process: "Safari".into(),
                pid: 42,
                level: "error".into(),
                subsystem: Some("com.apple.WebKit".into()),
                message: "timeout".into(),
            }],
        }))),
        device: None,
    };
    let result = to_result(resp);
    let sc = result.structured_content.expect("structuredContent for Data::AppLogs");
    assert_eq!(sc["type"], "app_logs");
    assert_eq!(sc["cursor"], 11);
    assert_eq!(sc["lines"][0]["seq"], 11);
}

#[test]
fn expect_args_validation_schema_and_batch_step_isolation() {
    // 1. Valid & invalid `expect_screen_gen`
    assert_eq!(parse_expect_screen_gen(&Map::new()).unwrap(), None);
    assert_eq!(parse_expect_screen_gen(&args(json!({"expect_screen_gen": 1}))).unwrap(), Some(1));
    assert_eq!(parse_expect_screen_gen(&args(json!({"expect_screen_gen": "7"}))).unwrap(), Some(7));
    for bad in [json!(0), json!(-1), json!(1.5), json!("abc"), json!(""), json!(true), json!(null)] {
        assert!(
            parse_expect_screen_gen(&args(json!({"expect_screen_gen": bad}))).is_err(),
            "must reject expect_screen_gen={bad}"
        );
    }

    // 2. Valid & invalid `expect_text` / `expect_disappeared` / `expect_timeout`
    assert_eq!(parse_expect(&Map::new()).unwrap(), ExpectOpts::default());
    let both = parse_expect(&args(json!({
        "expect_text": "Settings",
        "expect_disappeared": "Loading",
        "expect_timeout": 0
    })))
    .unwrap();
    assert_eq!(both.expect_text.as_deref(), Some("Settings"));
    assert_eq!(both.expect_disappeared.as_deref(), Some("Loading"));
    assert_eq!(both.timeout_ms, 0);

    for key in ["expect_text", "expect_disappeared"] {
        for bad in [json!(""), json!("   "), json!(null), json!(42), json!(true)] {
            assert!(parse_expect(&args(json!({ (key): bad }))).is_err(), "must reject {key}={bad}");
        }
    }
    for bad in [json!(-0.1), json!(30.1), json!("abc"), json!(null), json!(true)] {
        assert!(parse_expect(&args(json!({"expect_timeout": bad}))).is_err(), "must reject expect_timeout={bad}");
    }

    // 3. #158 guard: ALL 4 new top-level expect_* args MUST be rejected inside `iphone_batch` steps.
    for (k, v) in [
        ("expect_screen_gen", json!(3)),
        ("expect_text", json!("Done")),
        ("expect_disappeared", json!("Spinner")),
        ("expect_timeout", json!(2)),
    ] {
        for step in [
            json!({"tool": "iphone_tap", "x": 10, "y": 20, (k): v}),
            json!({"tool": "iphone_tap_element", "text": "OK", (k): v}),
            json!({"tool": "iphone_launch_app", "app": "com.apple.Preferences", (k): v}),
        ] {
            let err = batch_steps(&args(json!({"steps": [step]}))).unwrap_err();
            assert!(err.contains(k), "batch step must reject {k}: {err}");
        }
    }

    // 4. `elements_output_schema` exposes optional `screen_gen` without adding it to `required`.
    let els_schema = elements_output_schema();
    assert_eq!(els_schema["properties"]["screen_gen"]["type"], "integer");
    assert_eq!(els_schema["required"], json!(["elements"]));

    // 5. `to_result` attaches `screen_gen` only when present on Text / Image responses.
    let img_sg = to_result(Response::image("AA==".into(), "cap".into(), None).with_screen_gen(9));
    assert_eq!(img_sg.structured_content, Some(json!({"type": "screenshot", "screen_gen": 9})));
    let txt_sg = to_result(Response::text("ready").with_screen_gen(10));
    assert_eq!(txt_sg.structured_content, Some(json!({"screen_gen": 10})));
    let txt_plain = to_result(Response::text("ready"));
    assert!(txt_plain.structured_content.is_none());
}

#[tokio::test]
async fn stale_screen_and_preflight_structured_content_cover_all_with_then_tools() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("stale.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    let call = |name, arguments: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(r) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            r
        }
    };

    // Preflight invalid expect_* on non-input `with_then` tool (`iphone_launch_app`) and `iphone_batch`
    let bad_launch = call("iphone_launch_app", json!({"app": "Settings", "expect_screen_gen": 0})).await;
    assert_eq!(bad_launch.is_error, Some(true));
    let sc = bad_launch.structured_content.unwrap();
    assert_eq!(sc["delivery"], "not_sent");
    assert_eq!(sc["stage"], "preflight");

    let bad_batch =
        call("iphone_batch", json!({"steps": [{"tool": "iphone_tap", "x": 1, "y": 2, "expect_text": "bad"}]})).await;
    assert_eq!(bad_batch.is_error, Some(true));
    let sc = bad_batch.structured_content.unwrap();
    assert_eq!(sc["delivery"], "not_sent");
    assert_eq!(sc["stage"], "preflight");
    assert_eq!(sc["batch"]["total_steps"], 0);
    assert_eq!(sc["batch"]["steps"], json!([]));

    let snap = Response::text(json!({"device": {"udid": "A"}, "endpoint_id": "usb:1"}).to_string());
    let daemon = async {
        // 1. iphone_tap(expect_screen_gen=14, then="elements") -> stale_screen(15), ZERO then calls!
        // 2. iphone_launch_app(expect_screen_gen=14) -> stale_screen(15) (non-input with_then tool!)
        for (expected_inner_op, reply) in [
            ("daemon", snap.clone()),
            ("tap", Response::error("Screen changed (current screen_gen=15, expected 14)").with_stale_screen(15)),
            ("daemon", snap),
            (
                "launch_app",
                Response::error("Screen changed (current screen_gen=15, expected 14)").with_stale_screen(15),
            ),
        ] {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if expected_inner_op == "daemon" {
                assert_eq!(req["op"], "daemon");
            } else {
                assert_eq!(req["op"], protocol::SCREEN_GUARDED, "{req}");
                assert_eq!(req["endpoint"], "usb:1");
                assert_eq!(req["screen_gen"], 14);
                assert_eq!(req["request"]["op"], expected_inner_op);
                assert!(req.get(protocol::EXPECT_SCREEN_GEN).is_none(), "must not duplicate top-level key: {req}");
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        for (tool, a) in [
            ("iphone_tap", json!({"x": 10, "y": 20, "expect_screen_gen": 14, "then": "elements"})),
            ("iphone_launch_app", json!({"app": "com.apple.Preferences", "expect_screen_gen": 14})),
        ] {
            let res = call(tool, a).await;
            assert_eq!(res.is_error, Some(true), "{tool}");
            let sc = res.structured_content.expect("stale_screen must include structuredContent");
            assert_eq!(sc["delivery"], "not_sent");
            assert_eq!(sc["stage"], "preflight");
            assert_eq!(sc["stale_screen"], true);
            assert_eq!(sc["screen_gen"], 15);
            assert_eq!(sc["expected_screen_gen"], 14);
            assert_eq!(sc["readback"], json!({"settle": "not_requested", "screen": "not_requested"}));
        }
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn post_action_expect_assertions_cover_pass_fail_combo_and_tapped_nothing() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("expect.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    let call = |name, arguments: Value| {
        let req = CallToolRequestParams::new(name).with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(r) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            r
        }
    };

    let snap = Response::text(json!({"device": {"udid": "A"}, "endpoint_id": "usb:1"}).to_string());
    let els_reply = Response::text_data(
        "Button: Wi-Fi",
        protocol::Outcome { screen_gen: Some(22), ..Default::default() },
        Some(protocol::Data::Elements {
            elements: vec![protocol::ElementData {
                kind: "Button".into(),
                label: "Wi-Fi".into(),
                x: 0.0,
                y: 0.0,
                width: 80.0,
                height: 44.0,
            }],
            matched_count: Some(1),
            truncated: Some(false),
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: None,
        }),
    );
    let missed_reply = Response::text_with(
        "No element matching Missing",
        protocol::Outcome { tapped_nothing: true, screen_gen: Some(30), ..Default::default() },
    );

    let daemon = async {
        // Case 1: iphone_tap + expect_disappeared + expect_text + then=elements ->
        //   daemon -> tap(sg=21) -> wait_for_disappearance -> wait_for(sg=22) -> list_elements(max_age_ms=500) (NO settle!)
        // Case 2: iphone_launch_app + expect_text -> fails WaitFor ->
        //   daemon -> launch_app(sg=25) -> wait_for(Error) -> alert_check -> is_error=true, delivery="sent", stage="readback"
        // Case 3: iphone_tap_element (tapped_nothing) + expect_text + then=elements ->
        //   daemon -> tap_element(tapped_nothing, sg=30) -> list_elements (NO wait_for, NO settle!)
        // Case 4: iphone_type_text(text="", submit=false) + expect_text -> fails WaitFor ->
        //   daemon -> type_text(sg=31) -> wait_for(Error) -> alert_check -> delivery="not_sent", stage="readback"
        let script: Vec<(&str, Response)> = vec![
            ("daemon", snap.clone()),
            ("tap", Response::text("Tapped").with_screen_gen(21)),
            ("wait_for_disappearance", Response::text("Disappeared: Loading").with_screen_gen(21)),
            ("wait_for", Response::text("Appeared: Wi-Fi").with_screen_gen(22)),
            ("list_elements", els_reply.clone()),
            ("daemon", snap.clone()),
            ("launch_app", Response::text("Launched Settings").with_screen_gen(25)),
            ("wait_for", Response::error("Timed out waiting for Settings")),
            ("alert_check", Response::text("").with_screen_gen(25)),
            ("daemon", snap.clone()),
            ("tap_element", missed_reply),
            ("list_elements", els_reply),
            ("daemon", snap),
            ("type_text", Response::text("Nothing typed").with_screen_gen(31)),
            ("wait_for", Response::error("Timed out waiting for Done")),
            ("alert_check", Response::text("").with_screen_gen(31)),
        ];
        for (i, (expected_op, reply)) in script.into_iter().enumerate() {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let inner = if req["op"] == protocol::ON_ENDPOINT { &req["request"] } else { &req };
            assert_eq!(inner["op"], expected_op, "step {i}: {req}");
            if i == 4 {
                assert_eq!(inner["max_age_ms"], 500, "then=elements after passed expect must use max_age_ms=500");
            }
            if i == 2 || i == 3 {
                assert!(inner["timeout_ms"].as_u64().unwrap() <= 2000, "shared timeout budget <= 2000ms: {inner}");
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        // Case 1: pass combo + then=elements
        let r1 = call(
            "iphone_tap",
            json!({
                "x": 10, "y": 20,
                "expect_disappeared": "Loading",
                "expect_text": "Wi-Fi",
                "expect_timeout": 2,
                "then": "elements"
            }),
        )
        .await;
        assert_ne!(r1.is_error, Some(true), "{r1:?}");
        let sc1 = r1.structured_content.unwrap();
        assert_eq!(sc1["delivery"], "sent");
        assert_eq!(sc1["screen_gen"], 22);
        assert_eq!(
            sc1["expectation"],
            json!({"passed": true, "expect_text": "Wi-Fi", "expect_disappeared": "Loading"})
        );
        assert_eq!(sc1["readback"]["settle"], "not_requested");
        assert_eq!(sc1["readback"]["screen"], "ok");

        // Case 2: non-input `with_then` tool (`iphone_launch_app`) expect fail -> delivery="sent", stage="readback"
        let r2 = call("iphone_launch_app", json!({"app": "com.apple.Preferences", "expect_text": "Settings"})).await;
        assert_eq!(r2.is_error, Some(true));
        let sc2 = r2.structured_content.unwrap();
        assert_eq!(sc2["delivery"], "sent");
        assert_eq!(sc2["stage"], "readback");
        assert_eq!(sc2["screen_gen"], 25);
        assert_eq!(sc2["expectation"]["passed"], false);
        assert_eq!(sc2["expectation"]["expect_text"], "Settings");
        assert!(sc2["expectation"]["reason"].as_str().unwrap().contains("Timed out"));

        // Case 3: tapped_nothing + expect_text -> skips WaitFor, is_error=true, delivery="not_sent", skipped="tapped_nothing"
        let r3 =
            call("iphone_tap_element", json!({"text": "Missing", "expect_text": "Next", "then": "elements"})).await;
        assert_eq!(r3.is_error, Some(true));
        let sc3 = r3.structured_content.unwrap();
        assert_eq!(sc3["delivery"], "not_sent");
        assert_eq!(sc3["stage"], "preflight");
        assert_eq!(sc3["expectation"], json!({"passed": false, "expect_text": "Next", "skipped": "tapped_nothing"}));
        assert_eq!(sc3["readback"]["screen"], "ok");

        // Case 4: empty TypeText(submit=false) + expect fail -> preserves delivery="not_sent"
        let r4 = call("iphone_type_text", json!({"text": "", "submit": false, "expect_text": "Done"})).await;
        assert_eq!(r4.is_error, Some(true));
        let sc4 = r4.structured_content.unwrap();
        assert_eq!(sc4["delivery"], "not_sent");
        assert_eq!(sc4["stage"], "readback");
        assert_eq!(sc4["expectation"]["passed"], false);
    };

    tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn iphone_batch_unified_delivery_unknown_hard_stop_and_edge_cases() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("batch-1d.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket, false, None);

    let call_batch = |arguments: Value| {
        let req = CallToolRequestParams::new("iphone_batch").with_arguments(args(arguments));
        let server = &server;
        async move {
            let CallToolResponse::Complete(r) = server.call_tool_inner(req).await.unwrap() else { panic!() };
            r
        }
    };

    let snap = Response::text(json!({"device": {"udid": "A"}, "endpoint_id": "usb:1"}).to_string());
    let daemon = async {
        let script: Vec<(&str, Option<u64>, Response)> = vec![
            // Batch 1: step 1 tap(Sent) -> step 2 tap(Error w/o failure -> Unknown) -> step 3 NEVER sent! -> alert_check
            ("daemon", None, snap.clone()),
            ("tap", None, Response::text("Tapped 1").with_screen_gen(2)),
            ("tap", None, Response::error("WDA dropped mid-action")),
            ("alert_check", None, Response::text("").with_screen_gen(2)),
            // Batch 2: step 1 tap(Sent) -> step 2 ReplaceText(Text w/ delivery=Unknown) -> step 3 NEVER sent! -> alert_check
            ("daemon", None, snap.clone()),
            ("tap", None, Response::text("Tapped 1").with_screen_gen(3)),
            (
                "replace_text",
                None,
                Response::text_with(
                    "Replace unknown",
                    protocol::Outcome { delivery: Some(Delivery::Unknown), screen_gen: Some(4), ..Default::default() },
                ),
            ),
            ("alert_check", None, Response::text("").with_screen_gen(4)),
            // Batch 3: step 1 launch_app(Sent) -> step 2 wait_for(Error -> NotSent, step_error NOT delivery_unknown!) -> alert_check
            ("daemon", None, snap.clone()),
            ("launch_app", None, Response::text("Launched").with_screen_gen(5)),
            ("wait_for", None, Response::error("Timed out waiting for Foo")),
            ("alert_check", None, Response::text("").with_screen_gen(5)),
            // Batch 4: one_gesture=true with 2 taps -> 1 TapSequence, total_steps=1, one_gesture=true
            ("daemon", None, snap.clone()),
            ("tap_sequence", None, Response::text("Tapped 2 points").with_screen_gen(6)),
            ("alert_check", None, Response::text("").with_screen_gen(6)),
            // Batch 5: all-wait batch with expect_screen_gen=5 -> guarded Status -> stale_screen(6)
            ("daemon", None, snap.clone()),
            ("status", Some(5), Response::error("Screen changed").with_stale_screen(6)),
            // Batch 6a: stop_on_app_change + stale expect_screen_gen=5 -> baseline ForegroundApp rejects with
            //           stale_screen(7) BEFORE unlocking, sending zero steps and zero `then` readback!
            ("daemon", None, snap.clone()),
            ("foreground_app", Some(5), Response::error("Screen changed").with_stale_screen(7)),
            // Batch 6b: stop_on_app_change + valid expect_screen_gen=6 -> baseline ForegroundApp checks 6,
            //           auto-unlocks (advancing screen_gen to 7), and carries 7 forward to step 1 tap!
            ("daemon", None, snap.clone()),
            ("foreground_app", Some(6), in_front("com.apple.Preferences").with_screen_gen(7)),
            ("tap", Some(7), Response::text("Tapped after unlock").with_screen_gen(8)),
            ("alert_check", None, Response::text("").with_screen_gen(8)),
            // Batch 7: 2 steps succeed, post-batch expect_text fails -> delivery="sent", stage="readback", stopped_reason="expect_failed"
            ("daemon", None, snap.clone()),
            ("tap", None, Response::text("Tapped 1").with_screen_gen(8)),
            ("tap", None, Response::text("Tapped 2").with_screen_gen(9)),
            ("wait_for", None, Response::error("Timed out waiting for Receipt")),
            ("alert_check", None, Response::text("").with_screen_gen(9)),
            // Batch 8: step 1 Sent + step 2 tap_missed (NotSent) -> step 3 skipped!
            ("daemon", None, snap.clone()),
            ("tap", None, Response::text("Tapped 1").with_screen_gen(10)),
            (
                "tap_element",
                None,
                Response::text_with(
                    "No element matching Missing",
                    protocol::Outcome { tapped_nothing: true, screen_gen: Some(10), ..Default::default() },
                ),
            ),
            // Batch 9 (Must-Fix #3): preflight-failed iphone_launch_app -> delivery="not_sent", stage="preflight",
            //                        stopped_reason="step_error" (NOT delivery_unknown!)
            ("daemon", None, snap.clone()),
            (
                "launch_app",
                None,
                Response::error("No app named \"NoSuchApp\"").with_failure(Delivery::NotSent, FailureStage::Preflight),
            ),
            ("alert_check", None, Response::text("").with_screen_gen(10)),
            // Batch 10 (Must-Fix #4): step 1 tap_missed with then="elements" must skip Settle and go straight to ListElements.
            ("daemon", None, snap),
            (
                "tap_element",
                None,
                Response::text_with(
                    "No element matching MissingFirst",
                    protocol::Outcome { tapped_nothing: true, screen_gen: Some(10), ..Default::default() },
                ),
            ),
            (
                "list_elements",
                None,
                Response::text_data(
                    "Button \"OK\"",
                    protocol::Outcome { screen_gen: Some(10), ..Default::default() },
                    Some(protocol::Data::Elements {
                        elements: vec![],
                        matched_count: Some(0),
                        truncated: Some(false),
                        incomplete: None,
                        incomplete_reason: None,
                        sparse_tree: None,
                    }),
                ),
            ),
        ];
        for (i, (expected_op, expected_sg, reply)) in script.into_iter().enumerate() {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if let Some(sg) = expected_sg {
                assert_eq!(req["op"], protocol::SCREEN_GUARDED, "script {i}: {req}");
                assert_eq!(req["screen_gen"], sg, "script {i}: {req}");
                assert_eq!(req["request"]["op"], expected_op, "script {i}: {req}");
            } else {
                let inner = if req["op"] == protocol::ON_ENDPOINT { &req["request"] } else { &req };
                assert_eq!(inner["op"], expected_op, "script {i}: {req}");
            }
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
    };

    let client = async {
        // Batch 1: Delivery::Unknown on Error hard-stops at step 2
        let r1 = call_batch(json!({
            "steps": [
                {"tool": "iphone_tap", "x": 1, "y": 1},
                {"tool": "iphone_tap", "x": 2, "y": 2},
                {"tool": "iphone_tap", "x": 3, "y": 3}
            ]
        }))
        .await;
        assert_eq!(r1.is_error, Some(true));
        let sc1 = r1.structured_content.unwrap();
        assert_eq!(sc1["delivery"], "unknown");
        assert_eq!(sc1["batch"]["total_steps"], 3);
        assert_eq!(sc1["batch"]["completed_steps"], 1);
        assert_eq!(sc1["batch"]["failed_step"], 2);
        assert_eq!(sc1["batch"]["skipped_steps"], 1);
        assert_eq!(sc1["batch"]["stopped_reason"], "delivery_unknown");
        assert_eq!(sc1["batch"]["steps"].as_array().unwrap().len(), 2);

        // Batch 2: Delivery::Unknown on Response::Text (ReplaceText) also hard-stops
        let r2 = call_batch(json!({
            "steps": [
                {"tool": "iphone_tap", "x": 1, "y": 1},
                {"tool": "iphone_type_text", "text": "abc", "replace": true},
                {"tool": "iphone_tap", "x": 3, "y": 3}
            ]
        }))
        .await;
        assert_eq!(r2.is_error, Some(true));
        let sc2 = r2.structured_content.unwrap();
        assert_eq!(sc2["delivery"], "unknown");
        assert_eq!(sc2["batch"]["failed_step"], 2);
        assert_eq!(sc2["batch"]["skipped_steps"], 1);
        assert_eq!(sc2["batch"]["stopped_reason"], "delivery_unknown");

        // Batch 3: WaitFor timeout has step delivery=not_sent & stopped_reason=step_error, aggregate delivery=sent
        let r3 = call_batch(json!({
            "steps": [
                {"tool": "iphone_launch_app", "app": "com.apple.Preferences"},
                {"tool": "iphone_wait_for", "text": "Foo"},
                {"tool": "iphone_tap", "x": 3, "y": 3}
            ]
        }))
        .await;
        assert_eq!(r3.is_error, Some(true));
        let sc3 = r3.structured_content.unwrap();
        assert_eq!(sc3["delivery"], "sent");
        assert_eq!(sc3["batch"]["stopped_reason"], "step_error");
        assert_eq!(sc3["batch"]["steps"][0]["delivery"], "sent");
        assert_eq!(sc3["batch"]["steps"][1]["delivery"], "not_sent");

        // Batch 4: one_gesture=true reports total_steps=1 and one_gesture=true
        let r4 = call_batch(json!({
            "one_gesture": true,
            "steps": [
                {"tool": "iphone_tap", "x": 10, "y": 20},
                {"tool": "iphone_tap", "x": 30, "y": 40}
            ]
        }))
        .await;
        assert_ne!(r4.is_error, Some(true));
        let sc4 = r4.structured_content.unwrap();
        assert_eq!(sc4["delivery"], "sent");
        assert_eq!(sc4["screen_gen"], 6);
        assert_eq!(sc4["batch"]["total_steps"], 1);
        assert_eq!(sc4["batch"]["completed_steps"], 1);
        assert_eq!(sc4["batch"]["one_gesture"], true);

        // Batch 5: all-wait batch honors expect_screen_gen via guarded Status
        let r5 = call_batch(json!({
            "expect_screen_gen": 5,
            "steps": [{"tool": "wait", "seconds": 0.01}]
        }))
        .await;
        assert_eq!(r5.is_error, Some(true));
        let sc5 = r5.structured_content.unwrap();
        assert_eq!(sc5["delivery"], "not_sent");
        assert_eq!(sc5["stage"], "preflight");
        assert_eq!(sc5["stale_screen"], true);
        assert_eq!(sc5["screen_gen"], 6);
        assert_eq!(sc5["expected_screen_gen"], 5);
        assert_eq!(sc5["batch"]["stopped_reason"], "stale_screen");
        assert_eq!(sc5["batch"]["skipped_steps"], 1);

        // Batch 6a (Must-Fix #4): stop_on_app_change + stale expect_screen_gen=5 rejects at baseline ForegroundApp
        //           before unlocking, with zero steps sent and zero `then` readback.
        let r6a = call_batch(json!({
            "stop_on_app_change": true,
            "expect_screen_gen": 5,
            "then": "elements",
            "steps": [{"tool": "iphone_tap", "x": 10, "y": 20}]
        }))
        .await;
        assert_eq!(r6a.is_error, Some(true));
        let sc6a = r6a.structured_content.unwrap();
        assert_eq!(sc6a["delivery"], "not_sent");
        assert_eq!(sc6a["stage"], "preflight");
        assert_eq!(sc6a["stale_screen"], true);
        assert_eq!(sc6a["screen_gen"], 7);
        assert_eq!(sc6a["expected_screen_gen"], 5);
        assert!(sc6a["batch"].get("failed_step").is_none(), "baseline stale_screen has no failed_step: {sc6a}");
        assert_eq!(sc6a["batch"]["completed_steps"], 0);
        assert_eq!(sc6a["batch"]["skipped_steps"], 1);
        assert_eq!(sc6a["batch"]["stopped_reason"], "stale_screen");
        assert_eq!(sc6a["readback"]["screen"], "not_requested");

        // Batch 6b (Must-Fix #4): stop_on_app_change + valid expect_screen_gen=6 -> baseline ForegroundApp unlocks
        //           (returning screen_gen=7) and carries 7 forward to step 1 tap!
        let r6b = call_batch(json!({
            "stop_on_app_change": true,
            "expect_screen_gen": 6,
            "steps": [{"tool": "iphone_tap", "x": 10, "y": 20}]
        }))
        .await;
        assert_ne!(r6b.is_error, Some(true), "{r6b:?}");
        let sc6b = r6b.structured_content.unwrap();
        assert_eq!(sc6b["delivery"], "sent");
        assert_eq!(sc6b["screen_gen"], 8);
        assert_eq!(sc6b["batch"]["completed_steps"], 1);
        assert_eq!(sc6b["batch"]["skipped_steps"], 0);

        // Batch 7: post-batch expect_text failure sets stage="readback", stopped_reason="expect_failed", delivery="sent"
        let r7 = call_batch(json!({
            "expect_text": "Receipt",
            "steps": [
                {"tool": "iphone_tap", "x": 10, "y": 20},
                {"tool": "iphone_tap", "x": 30, "y": 40}
            ]
        }))
        .await;
        assert_eq!(r7.is_error, Some(true));
        let sc7 = r7.structured_content.unwrap();
        assert_eq!(sc7["delivery"], "sent");
        assert_eq!(sc7["stage"], "readback");
        assert_eq!(sc7["screen_gen"], 9);
        assert_eq!(sc7["expectation"]["passed"], false);
        assert_eq!(sc7["batch"]["completed_steps"], 2);
        assert_eq!(sc7["batch"]["skipped_steps"], 0);
        assert_eq!(sc7["batch"]["stopped_reason"], "expect_failed");

        // Batch 8: step 1 Sent + step 2 tap_missed (NotSent) -> aggregate delivery="sent", stopped_reason="tap_missed"
        let r8 = call_batch(json!({
            "steps": [
                {"tool": "iphone_tap", "x": 1, "y": 1},
                {"tool": "iphone_tap_element", "text": "Missing"},
                {"tool": "iphone_tap", "x": 3, "y": 3}
            ]
        }))
        .await;
        assert_eq!(r8.is_error, Some(true));
        let sc8 = r8.structured_content.unwrap();
        assert_eq!(sc8["delivery"], "sent");
        assert_eq!(sc8["stage"], "preflight");
        assert_eq!(sc8["batch"]["completed_steps"], 1);
        assert_eq!(sc8["batch"]["failed_step"], 2);
        assert_eq!(sc8["batch"]["skipped_steps"], 1);
        assert_eq!(sc8["batch"]["stopped_reason"], "tap_missed");
        assert_eq!(sc8["batch"]["steps"][1]["status"], "missed");
        assert_eq!(sc8["batch"]["steps"][1]["delivery"], "not_sent");

        // Batch 9 (Must-Fix #3): preflight-failed iphone_launch_app -> delivery="not_sent", stage="preflight",
        //                        stopped_reason="step_error" (NOT delivery_unknown!).
        let r9 = call_batch(json!({
            "steps": [{"tool": "iphone_launch_app", "app": "NoSuchApp"}]
        }))
        .await;
        assert_eq!(r9.is_error, Some(true));
        let sc9 = r9.structured_content.unwrap();
        assert_eq!(sc9["delivery"], "not_sent");
        assert_eq!(sc9["stage"], "preflight");
        assert_eq!(sc9["batch"]["stopped_reason"], "step_error");
        assert_eq!(sc9["batch"]["failed_step"], 1);
        assert_eq!(sc9["batch"]["steps"][0]["delivery"], "not_sent");
        let txt9 = r9.content[0].as_text().unwrap().text.as_str();
        assert!(
            !txt9.contains("输入可能已送达") && !txt9.contains("may have reached"),
            "preflight launch_app failure must not warn about unknown delivery: {txt9}"
        );

        // Batch 10 (Must-Fix #4): step 1 tap_missed with then="elements" skips Settle and reads elements directly.
        let r10 = call_batch(json!({
            "then": "elements",
            "steps": [{"tool": "iphone_tap_element", "text": "MissingFirst"}]
        }))
        .await;
        assert_eq!(r10.is_error, Some(true));
        let sc10 = r10.structured_content.unwrap();
        assert_eq!(sc10["delivery"], "not_sent");
        assert_eq!(sc10["batch"]["stopped_reason"], "tap_missed");
        assert_eq!(sc10["readback"]["settle"], "not_requested");
        assert_eq!(sc10["readback"]["screen"], "ok");
    };

    tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn iphone_wait_auth_validation_binding_and_screen_gen() {
    use serde_json::{Map, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    // 1. Schema & binding classification.
    let tool = tools().into_iter().find(|t| t.name == "iphone_wait_auth").expect("iphone_wait_auth listed");
    assert_eq!(tool.annotations.as_ref().and_then(|a| a.read_only_hint), Some(true));
    assert!(observes_device_tool("iphone_wait_auth"));
    assert!(!requires_session_device("iphone_wait_auth"));
    assert!(!BATCH_TOOLS.contains(&"iphone_wait_auth"));

    // 2. Argument validation.
    let mut m = Map::new();
    m.insert("reason".into(), json!("Complete Face ID"));
    assert_eq!(
        to_request("iphone_wait_auth", &m).unwrap(),
        Request::WaitAuth { reason: "Complete Face ID".into(), timeout_ms: 120_000, expect_text: None }
    );
    m.insert("timeout".into(), json!(300));
    m.insert("expect_text".into(), json!("Balance"));
    assert_eq!(
        to_request("iphone_wait_auth", &m).unwrap(),
        Request::WaitAuth {
            reason: "Complete Face ID".into(),
            timeout_ms: 300_000,
            expect_text: Some("Balance".into()),
        }
    );

    // Reject blank reason, >200 char reason, out-of-range timeout, blank/non-string expect_text.
    for bad in [
        json!({"reason": "   "}),
        json!({"reason": "a".repeat(201)}),
        json!({"reason": "Face ID", "timeout": 5}),
        json!({"reason": "Face ID", "timeout": 601}),
        json!({"reason": "Face ID", "expect_text": "  "}),
        json!({"reason": "Face ID", "expect_text": 123}),
    ] {
        let obj = bad.as_object().unwrap();
        assert!(to_request("iphone_wait_auth", obj).is_err(), "must reject {bad}");
    }

    // 3. End-to-end MCP tool call propagates `screen_gen` in `structuredContent` and observes device binding.
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let sock = dir.path().join("ctl.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();

    let daemon = tokio::spawn(async move {
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
        let env = ictl_protocol::RequestEnvelope::from_slice(line.as_bytes()).unwrap();
        assert_eq!(
            env.request,
            Request::WaitAuth {
                reason: "Confirm Face ID".into(),
                timeout_ms: 45_000,
                expect_text: Some("Done".into()),
            }
        );
        let resp = Response::text("Manual authentication completed (2.0 s)")
            .with_device(Some(ictl_protocol::ResponseDevice { udid: "PHONE-AUTH".into(), name: "iPhone".into() }))
            .with_screen_gen(42);
        let mut out = serde_json::to_string(&resp).unwrap();
        out.push('\n');
        peer.write_all(out.as_bytes()).await.unwrap();
    });

    let srv = McpServer::new(sock, false, None);
    let mut args = Map::new();
    args.insert("reason".into(), json!("Confirm Face ID"));
    args.insert("timeout".into(), json!(45));
    args.insert("expect_text".into(), json!("Done"));
    let CallToolResponse::Complete(res) =
        srv.call_tool_inner(CallToolRequestParams::new("iphone_wait_auth").with_arguments(args)).await.unwrap()
    else {
        panic!("expected Complete")
    };
    daemon.await.unwrap();

    assert_ne!(res.is_error, Some(true), "unexpected error: {res:?}");
    let sc = res.structured_content.expect("structuredContent with screen_gen");
    assert_eq!(sc["screen_gen"], 42);
}

#[test]
fn batch_v2_preflight_quotas_depth_templates_and_one_gesture_exclusivity() {
    use serde_json::json;

    // 1. Batch-only primitives are in BATCH_TOOLS, never listed as standalone MCP tools.
    for prim in ["assert", "when", "read_field"] {
        assert!(BATCH_TOOLS.contains(&prim), "{prim} must be in BATCH_TOOLS");
        assert!(tools_with(true).iter().all(|t| t.name != prim), "{prim} must not be exposed as standalone tool");
    }

    // 2. Expanded node quota (BATCH_MAX_STEPS = 20): 20 expanded nodes pass, 21 fail.
    let nineteen_waits: Vec<Value> = (0..19).map(|_| json!({"tool": "wait", "seconds": 0})).collect();
    let ok_20 = batch_steps(&args(json!({"steps": [
        {"tool": "when", "text": "Banner", "then_steps": nineteen_waits}
    ]})))
    .expect("1 when + 19 leaves = 20 expanded nodes must pass");
    assert_eq!(count_steps(&ok_20), BATCH_MAX_STEPS);

    let twenty_waits: Vec<Value> = (0..20).map(|_| json!({"tool": "wait", "seconds": 0})).collect();
    let err_21 = batch_steps(&args(json!({"steps": [
        {"tool": "when", "text": "Banner", "then_steps": twenty_waits}
    ]})))
    .unwrap_err();
    assert!(err_21.contains("20"), "expected max steps error: {err_21}");

    // Split across then_steps + else_steps still counts every expanded node.
    let ten_a: Vec<Value> = (0..10).map(|_| json!({"tool": "wait", "seconds": 0})).collect();
    let ten_b: Vec<Value> = (0..10).map(|_| json!({"tool": "wait", "seconds": 0})).collect();
    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "when", "text": "Banner", "then_steps": ten_a, "else_steps": ten_b}
        ]})))
        .is_err(),
        "1 when + 10 then + 10 else = 21 must fail"
    );

    // 3. Max nesting depth (BATCH_MAX_DEPTH = 3): depth 3 leaves pass, depth 4 fails.
    let depth_3_ok = batch_steps(&args(json!({"steps": [
        {"tool": "when", "text": "L1", "then_steps": [
            {"tool": "when", "text": "L2", "then_steps": [
                {"tool": "iphone_tap", "x": 10, "y": 20}
            ]}
        ]}
    ]})))
    .expect("depth 3 leaves must be accepted");
    assert_eq!(count_steps(&depth_3_ok), 3);

    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "when", "text": "L1", "then_steps": [
                {"tool": "when", "text": "L2", "then_steps": [
                    {"tool": "when", "text": "L3", "then_steps": [
                        {"tool": "iphone_tap", "x": 10, "y": 20}
                    ]}
                ]}
            ]}
        ]})))
        .is_err(),
        "depth 4 leaves must be rejected"
    );

    // 4. Max vars (BATCH_MAX_VARS = 16) and var name regex `^[A-Za-z_][A-Za-z0-9_]{0,31}$`.
    let mut sixteen_vars: Vec<Value> =
        (0..16).map(|i| json!({"tool": "read_field", "text": "X", "into": format!("v_{i}")})).collect();
    // Re-writing an existing var name doesn't consume a 17th slot.
    sixteen_vars.push(json!({"tool": "read_field", "text": "X", "into": "v_0"}));
    assert!(batch_steps(&args(json!({"steps": sixteen_vars}))).is_ok());

    let seventeen_vars: Vec<Value> =
        (0..17).map(|i| json!({"tool": "read_field", "text": "X", "into": format!("v_{i}")})).collect();
    assert!(batch_steps(&args(json!({"steps": seventeen_vars}))).is_err(), "17 distinct vars must be rejected");

    for ok_name in ["a", "_x1", &"A".repeat(32)] {
        assert!(is_valid_var_name(ok_name), "{ok_name} should be valid");
    }
    for bad_name in ["", "1abc", "a-b", "a b", "{{x}}", &"a".repeat(33), "变量"] {
        assert!(!is_valid_var_name(bad_name), "{bad_name} should be invalid");
        assert!(
            batch_steps(&args(json!({"steps": [{"tool": "read_field", "text": "X", "into": bad_name}]}))).is_err(),
            "must reject invalid var name {bad_name:?}"
        );
    }

    // 5. Default value > 1024 chars is rejected statically.
    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "read_field", "text": "X", "into": "v", "required": false, "default": "a".repeat(BATCH_MAX_VAR_CHARS)}
        ]})))
        .is_ok()
    );
    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "read_field", "text": "X", "into": "v", "required": false, "default": "a".repeat(BATCH_MAX_VAR_CHARS + 1)}
        ]})))
        .is_err()
    );

    // 6. Primitive argument validation & unknown-arg guard (#158).
    for bad_step in [
        json!({"tool": "assert", "text": "   "}),
        json!({"tool": "assert", "text": "OK", "state": "appeared"}),
        json!({"tool": "assert", "text": "OK", "timeout": 10.1}),
        json!({"tool": "assert", "text": "OK", "timeout": -0.1}),
        json!({"tool": "assert", "text": "OK", "index": 1, "timeout": 1.0}),
        json!({"tool": "assert", "text": "OK", "then": "elements"}),
        json!({"tool": "assert", "text": "OK", "expect_text": "nope"}),
        json!({"tool": "when", "text": "OK", "timeout": 1.0, "then_steps": [{"tool": "wait", "seconds": 0}]}),
        json!({"tool": "when", "text": "OK", "then_steps": []}),
        json!({"tool": "when", "text": "OK", "then_steps": [{"tool": "wait", "seconds": 0}], "else_steps": []}),
        json!({"tool": "when", "text": "OK", "then_steps": [{"tool": "wait", "seconds": 0}], "else_steps": null}),
        json!({"tool": "when", "text": "OK", "state": "disappeared", "then_steps": [{"tool": "wait", "seconds": 0}]}),
        json!({"tool": "read_field", "text": "OK", "into": "x", "field": "unknown_field"}),
        json!({"tool": "read_field", "text": "  ", "into": "x"}),
        json!({"tool": "read_field", "id": "   ", "into": "x"}),
        json!({"tool": "assert", "id": "   "}),
        json!({"tool": "read_field", "text": "OK", "into": "x", "extra": 1}),
    ] {
        assert!(batch_steps(&args(json!({"steps": [bad_step]}))).is_err(), "must reject {bad_step}");
    }
    // Whitespace-only `id` trims to `None` so `selector.is_empty()` stays accurate when `text` is present.
    let trimmed_tap = to_request("iphone_tap_element", &args(json!({"text": "OK", "id": "   "}))).unwrap();
    assert!(
        matches!(trimmed_tap, Request::TapElement { ref selector, .. } if selector.id.is_none() && selector.is_empty()),
        "whitespace-only id must normalize to None: {trimmed_tap:?}"
    );
    // `kind` or `id` alone with omitted `text` is allowed for assert / when / read_field.
    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "assert", "id": "submit_btn"},
            {"tool": "read_field", "kind": "TextField", "into": "val"},
            {"tool": "when", "kind": "Alert", "then_steps": [{"tool": "iphone_tap_element", "text": "OK"}]}
        ]})))
        .is_ok()
    );

    // 7. Template syntax, lexical declaration, numeric slot exactness, and static arg validation.
    for bad_tpl in [
        // Unclosed / empty / nested / invalid identifier
        json!([{"tool": "read_field", "text": "X", "into": "a"}, {"tool": "iphone_type_text", "text": "{{a"}]),
        json!([{"tool": "read_field", "text": "X", "into": "a"}, {"tool": "iphone_type_text", "text": "{{}}"}]),
        json!([{"tool": "read_field", "text": "X", "into": "a"}, {"tool": "iphone_type_text", "text": "{{a{{b}}"}]),
        json!([{"tool": "read_field", "text": "X", "into": "a"}, {"tool": "iphone_type_text", "text": "{{a-b}}"}]),
        json!([{"tool": "read_field", "text": "X", "into": "a"}, {"tool": "iphone_type_text", "text": "{{ a }}"}]),
        // Undeclared / later-declared / self-referential / sibling else referencing then-only var
        json!([{"tool": "iphone_type_text", "text": "{{missing}}"}]),
        json!([{"tool": "iphone_type_text", "text": "{{later}}"}, {"tool": "read_field", "text": "X", "into": "later"}]),
        json!([{"tool": "read_field", "text": "{{self_ref}}", "into": "self_ref"}]),
        json!([{"tool": "read_field", "text": "X", "into": "self_def", "required": false, "default": "{{self_def}}"}]),
        json!([{"tool": "when", "text": "A",
            "then_steps": [{"tool": "read_field", "text": "X", "into": "only_then"}],
            "else_steps": [{"tool": "iphone_type_text", "text": "{{only_then}}"}]
        }]),
        // Numeric slot with prefix/suffix/expression is rejected
        json!([{"tool": "read_field", "text": "X", "into": "cx"}, {"tool": "iphone_tap", "x": "{{cx}}+10", "y": 100}]),
        json!([{"tool": "read_field", "text": "X", "into": "cx"}, {"tool": "iphone_tap", "x": " {{cx}} ", "y": 100}]),
        json!([{"tool": "read_field", "text": "X", "into": "cx"}, {"tool": "iphone_tap", "x": "{{cx}}{{cx}}", "y": 100}]),
        // Static-only enum/bool fields refuse templates
        json!([{"tool": "read_field", "text": "X", "into": "st"}, {"tool": "assert", "text": "OK", "state": "{{st}}"}]),
        json!([{"tool": "read_field", "text": "X", "into": "f"}, {"tool": "iphone_type_text", "text": "hi", "submit": "{{f}}"}]),
        // Static validation still runs on templated steps (e.g. out-of-range count, unknown key)
        json!([{"tool": "read_field", "text": "X", "into": "cx"}, {"tool": "iphone_tap", "x": "{{cx}}", "y": 100, "count": 99}]),
        json!([{"tool": "read_field", "text": "X", "into": "cx"}, {"tool": "iphone_tap", "x": "{{cx}}", "y": 100, "bogus": 1}]),
    ] {
        assert!(batch_steps(&args(json!({"steps": bad_tpl}))).is_err(), "must reject template case: {bad_tpl}");
    }

    // Valid: `read_field` in `when.then_steps` IS lexically visible to later sibling step (runtime handles unbound_var).
    assert!(
        batch_steps(&args(json!({"steps": [
            {"tool": "when", "text": "VIP", "then_steps": [
                {"tool": "read_field", "text": "Code", "into": "vip_code"}
            ]},
            {"tool": "iphone_type_text", "text": "{{vip_code}}"}
        ]})))
        .is_ok()
    );

    // 8. `one_gesture: true` strictly rejects assert / when / read_field / templated taps.
    for bad_og in [
        json!([{"tool": "assert", "text": "OK"}]),
        json!([{"tool": "when", "text": "OK", "then_steps": [{"tool": "iphone_tap", "x": 1, "y": 2}]}]),
        json!([{"tool": "read_field", "text": "OK", "into": "cx"}, {"tool": "iphone_tap", "x": "{{cx}}", "y": 2}]),
    ] {
        assert!(
            batch_steps(&args(json!({"one_gesture": true, "steps": bad_og}))).is_err(),
            "one_gesture must reject {bad_og}"
        );
    }
}

#[tokio::test]
async fn batch_v2_runtime_assert_when_read_field_interpolation_and_guards() {
    use protocol::{Data, ElementData, HitElementData, Outcome};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    fn hit(kind: &str, label: &str, name: &str, value: &str, rect: (f64, f64, f64, f64)) -> HitElementData {
        let (x, y, width, height) = rect;
        HitElementData {
            element: ElementData { kind: kind.into(), label: label.into(), x, y, width, height },
            name: name.into(),
            value: value.into(),
            pid: None,
            object_id: None,
            traits: None,
            enabled: None,
        }
    }

    async fn run_batch<F>(arguments: Value, mut handler: F) -> (CallToolResult, Vec<protocol::RequestEnvelope>)
    where
        F: FnMut(&protocol::RequestEnvelope) -> Response + Send + 'static,
    {
        let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
        let sock = dir.path().join("ctl.sock");
        let listener = protocol::ipc::Listener::bind(&sock).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = seen.clone();

        let daemon = tokio::spawn(async move {
            while let Ok((mut peer, _)) = listener.accept().await {
                let mut line = String::new();
                if tokio::io::BufReader::new(&mut peer).read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let env = protocol::RequestEnvelope::from_slice(line.as_bytes()).unwrap();
                let resp = if matches!(env.request, Request::Daemon) {
                    Response::text(
                        json!({
                            "endpoint_id": "usb:1",
                            "device": {"udid": "PHONE-B2", "name": "iPhone"}
                        })
                        .to_string(),
                    )
                } else {
                    let r = handler(&env);
                    seen_bg.lock().unwrap().push(env);
                    r
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = peer.write_all(out.as_bytes()).await;
            }
        });

        let srv = McpServer::new(sock, false, None);
        let req = CallToolRequestParams::new("iphone_batch").with_arguments(args(arguments));
        let CallToolResponse::Complete(res) = srv.call_tool_inner(req).await.unwrap() else {
            panic!("expected Complete")
        };
        daemon.abort();
        let recorded = seen.lock().unwrap().clone();
        (res, recorded)
    }

    // --- Case 1: Full end-to-end flow: when(matched) + reuse TapElement + read_field (text, coords, default) +
    //     {{var}} interpolation (no double-interpolation!) + assert(timeout=0) + assert(timeout>0) + expect_screen_gen +
    //     stop_on_app_change ---
    let (res1, seen1) = run_batch(
        json!({
            "reuse_elements": true,
            "stop_on_app_change": true,
            "expect_screen_gen": 10,
            "steps": [
                {
                    "tool": "when",
                    "text": "关闭广告",
                    "then_steps": [{"tool": "iphone_tap_element", "text": "关闭广告"}],
                    "else_steps": [{"tool": "iphone_tap_element", "text": "跳过"}]
                },
                {"tool": "read_field", "id": "order_no", "into": "oid"},
                {"tool": "read_field", "id": "submit_btn", "field": "center_x", "into": "cx"},
                {"tool": "read_field", "id": "submit_btn", "field": "center_y", "into": "cy"},
                {"tool": "read_field", "text": "MissingBanner", "into": "opt", "required": false, "default": "N/A"},
                {"tool": "iphone_type_text", "text": "单号:{{oid}}"},
                {"tool": "iphone_tap", "x": "{{cx}}", "y": "{{cy}}"},
                {"tool": "assert", "text": "已提交", "state": "present", "timeout": 0},
                {"tool": "assert", "text": "加载中", "state": "absent", "timeout": 1.5}
            ]
        }),
        |env| match &env.request {
            Request::ForegroundApp { .. } => Response::text_with(
                "com.example.shop",
                Outcome { foreground_app: Some("com.example.shop".into()), screen_gen: Some(10), ..Default::default() },
            ),
            Request::QueryElement { text, selector, .. } if text == "关闭广告" && selector.is_empty() => {
                Response::text_data(
                    "Button \"关闭广告\"",
                    Outcome { screen_gen: Some(10), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit("Button", "关闭广告", "", "", (10.0, 20.0, 60.0, 30.0)))),
                        absence_unverified: false,
                    }),
                )
            }
            Request::TapElement { text, .. } if text == "关闭广告" => Response::text_with(
                "已点击 关闭广告",
                Outcome { alert_checked: true, screen_gen: Some(11), ..Default::default() },
            ),
            Request::QueryElement { selector, .. } if selector.id.as_deref() == Some("order_no") => {
                // Deliberately include `{{cx}}` inside the extracted value to verify single-pass interpolation (no double expansion).
                Response::text_data(
                    "StaticText",
                    Outcome { screen_gen: Some(11), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit(
                            "StaticText",
                            "ORD-{{cx}}",
                            "order_no",
                            "",
                            (10.0, 80.0, 200.0, 30.0),
                        ))),
                        absence_unverified: false,
                    }),
                )
            }
            Request::QueryElement { selector, .. } if selector.id.as_deref() == Some("submit_btn") => {
                Response::text_data(
                    "Button",
                    Outcome { screen_gen: Some(11), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit("Button", "Submit", "submit_btn", "", (145.0, 500.0, 100.0, 40.0)))),
                        absence_unverified: false,
                    }),
                )
            }
            Request::QueryElement { text, .. } if text == "MissingBanner" => Response::text_data(
                "No element",
                Outcome { screen_gen: Some(11), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            ),
            Request::TypeText { .. } => Response::text_with(
                "已输入",
                Outcome { alert_checked: true, screen_gen: Some(12), ..Default::default() },
            ),
            Request::Tap { .. } => Response::text_with(
                "已点击",
                Outcome { alert_checked: true, screen_gen: Some(13), ..Default::default() },
            ),
            Request::QueryElement { text, .. } if text == "已提交" => Response::text_data(
                "StaticText \"已提交\"",
                Outcome { screen_gen: Some(13), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("StaticText", "已提交", "", "", (0.0, 0.0, 100.0, 20.0)))),
                    absence_unverified: false,
                }),
            ),
            Request::WaitForDisappearance { text, .. } if text == "加载中" => {
                Response::text_with("已消失", Outcome { screen_gen: Some(13), ..Default::default() })
            }
            other => panic!("unexpected request in Case 1: {other:?}"),
        },
    )
    .await;

    assert_ne!(res1.is_error, Some(true), "Case 1 must succeed: {res1:?}");
    let sc1 = res1.structured_content.unwrap();
    assert_eq!(sc1["delivery"], "sent");
    assert_eq!(sc1["batch"]["total_steps"], 11);
    assert_eq!(sc1["batch"]["completed_steps"], 10);
    assert_eq!(sc1["batch"]["skipped_steps"], 1);
    assert_eq!(sc1["batch"]["steps"][0]["status"], "matched");
    assert_eq!(sc1["batch"]["steps"][0]["delivery"], "not_sent");
    assert_eq!(sc1["batch"]["steps"][5]["status"], "defaulted");
    assert_eq!(sc1["batch"]["vars"], json!({"cx": "195", "cy": "520", "oid": "ORD-{{cx}}", "opt": "N/A"}));

    // Verify wire details: `expect_screen_gen` propagates across EVERY step (kills M18/M23), `expect_app` is forwarded
    // on `when`, `read_field`, `assert(timeout=0)`, and `assert(timeout>0)` (kills M25), `reuse_elements` `max_age_ms`,
    // single-pass interpolation, and numeric coordinate resolution.
    let sgs: Vec<Option<u64>> = seen1.iter().map(|e| e.meta.expect_screen_gen).collect();
    assert_eq!(
        sgs,
        vec![
            Some(10), // 0: baseline ForegroundApp
            Some(10), // 1: when QueryElement
            Some(10), // 2: TapElement (bumps to 11)
            Some(11), // 3: read_field order_no
            Some(11), // 4: read_field submit_btn cx
            Some(11), // 5: read_field submit_btn cy
            Some(11), // 6: read_field MissingBanner (defaulted)
            Some(11), // 7: TypeText (bumps to 12)
            Some(12), // 8: Tap (bumps to 13)
            Some(13), // 9: assert(timeout=0) QueryElement
            Some(13), // 10: assert(timeout=1.5) WaitForDisappearance
        ],
        "expect_screen_gen must propagate continuously across every batch step"
    );
    assert_eq!(seen1[1].meta.expect_app.as_deref(), Some("com.example.shop"));
    assert_eq!(seen1[3].meta.expect_app.as_deref(), Some("com.example.shop"));
    assert_eq!(seen1[9].meta.expect_app.as_deref(), Some("com.example.shop"));
    assert_eq!(seen1[10].meta.expect_app.as_deref(), Some("com.example.shop"));
    assert!(matches!(seen1[2].request, Request::TapElement { max_age_ms: BATCH_REUSE_MS, .. }));
    // Second consecutive QueryElement after order_no reuses warmed cache (`max_age_ms == BATCH_REUSE_MS`).
    assert!(matches!(seen1[3].request, Request::QueryElement { max_age_ms: 0, .. }));
    assert!(matches!(seen1[4].request, Request::QueryElement { max_age_ms: BATCH_REUSE_MS, .. }));
    assert!(matches!(&seen1[7].request, Request::TypeText { text, .. } if text == "单号:ORD-{{cx}}"));
    assert!(
        matches!(seen1[8].request, Request::Tap { x, y, count: 1 } if (x - 195.0).abs() < 1e-6 && (y - 520.0).abs() < 1e-6)
    );
    assert!(matches!(seen1[9].request, Request::QueryElement { max_age_ms: 0, .. }));
    assert!(matches!(seen1[10].request, Request::WaitForDisappearance { timeout_ms: 1500, .. }));

    // --- Case 2: `when` false branch skips `then_steps`, runs `else_steps`, omits empty `vars` ---
    let (res2, seen2) = run_batch(
        json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Promo",
                    "then_steps": [
                        {"tool": "wait", "seconds": 0},
                        {"tool": "wait", "seconds": 0}
                    ],
                    "else_steps": [
                        {"tool": "iphone_tap", "x": 50, "y": 60}
                    ]
                }
            ]
        }),
        |env| match &env.request {
            Request::QueryElement { .. } => Response::text_data(
                "No element",
                Outcome { screen_gen: Some(5), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            ),
            Request::Tap { .. } => Response::text_with(
                "Tapped",
                Outcome { alert_checked: true, screen_gen: Some(6), ..Default::default() },
            ),
            other => panic!("unexpected in Case 2: {other:?}"),
        },
    )
    .await;
    assert_ne!(res2.is_error, Some(true), "Case 2 must succeed: {res2:?}");
    let sc2 = res2.structured_content.unwrap();
    assert_eq!(sc2["batch"]["total_steps"], 4);
    assert_eq!(sc2["batch"]["completed_steps"], 2);
    assert_eq!(sc2["batch"]["skipped_steps"], 2);
    assert_eq!(sc2["batch"]["steps"][0]["status"], "unmatched");
    assert_eq!(sc2["batch"]["steps"][1]["step"], 4);
    assert!(sc2["batch"].get("vars").is_none(), "empty vars must be omitted from JSON");
    assert_eq!(seen2.len(), 2);

    // --- Case 3: `assert` instant failure (timeout=0) and wait timeout failure (timeout>0) ---
    let (res3a, seen3a) = run_batch(
        json!({
            "steps": [
                {"tool": "assert", "text": "Expected", "state": "present", "timeout": 0},
                {"tool": "iphone_tap", "x": 10, "y": 20}
            ]
        }),
        |_| {
            Response::text_data(
                "No element",
                Outcome { screen_gen: Some(7), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            )
        },
    )
    .await;
    assert_eq!(res3a.is_error, Some(true));
    let sc3a = res3a.structured_content.unwrap();
    assert_eq!(sc3a["delivery"], "not_sent");
    assert_eq!(sc3a["batch"]["stopped_reason"], "assertion_failed");
    assert_eq!(sc3a["batch"]["failed_step"], 1);
    assert_eq!(sc3a["batch"]["completed_steps"], 0);
    assert_eq!(sc3a["batch"]["skipped_steps"], 1);
    assert_eq!(sc3a["batch"]["steps"][0]["status"], "assertion_failed");
    assert_eq!(sc3a["batch"]["steps"][0]["delivery"], "not_sent");
    assert_eq!(seen3a.len(), 1, "subsequent tap must not run after assert failure");

    let (res3b, _) = run_batch(
        json!({
            "steps": [
                {"tool": "assert", "text": "NeverAppears", "state": "present", "timeout": 1.0}
            ]
        }),
        |_| Response::error("1 秒内没出现包含 \"NeverAppears\" 的元素"),
    )
    .await;
    assert_eq!(res3b.is_error, Some(true));
    let sc3b = res3b.structured_content.unwrap();
    assert_eq!(sc3b["delivery"], "not_sent");
    assert_eq!(sc3b["batch"]["stopped_reason"], "assertion_failed");
    assert_eq!(sc3b["batch"]["steps"][0]["status"], "assertion_failed");

    // --- Case 4: `read_field` security red lines (SecureTextField refusal, var_too_long, required miss) ---
    for field in ["value", "value_or_label"] {
        let (res_sec, seen_sec) = run_batch(
            json!({
                "steps": [
                    {"tool": "read_field", "kind": "SecureTextField", "into": "pwd", "field": field},
                    {"tool": "iphone_type_text", "text": "{{pwd}}"}
                ]
            }),
            |_| {
                Response::text_data(
                    "SecureTextField",
                    Outcome { screen_gen: Some(2), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit(
                            "SecureTextField",
                            "Password",
                            "pwd_box",
                            "",
                            (10.0, 20.0, 200.0, 44.0),
                        ))),
                        absence_unverified: false,
                    }),
                )
            },
        )
        .await;
        assert_eq!(res_sec.is_error, Some(true), "SecureTextField {field} must fail");
        let sc = res_sec.structured_content.unwrap();
        assert_eq!(sc["delivery"], "not_sent");
        assert_eq!(sc["batch"]["stopped_reason"], "secret_field_redacted");
        assert!(sc["batch"].get("vars").is_none(), "secret must never be bound into vars");
        assert_eq!(seen_sec.len(), 1);
    }

    // SecureTextField geometric/metadata fields (`center_x`, `kind`) are allowed so an agent can locate the field.
    let (res_sec_geo, _) = run_batch(
        json!({
            "steps": [
                {"tool": "read_field", "kind": "SecureTextField", "into": "px", "field": "center_x"},
                {"tool": "read_field", "kind": "SecureTextField", "into": "k", "field": "kind"}
            ]
        }),
        |_| {
            Response::text_data(
                "SecureTextField",
                Outcome { screen_gen: Some(2), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit(
                        "SecureTextField",
                        "Password",
                        "pwd_box",
                        "",
                        (10.0, 20.0, 200.0, 44.0),
                    ))),
                    absence_unverified: false,
                }),
            )
        },
    )
    .await;
    assert_ne!(res_sec_geo.is_error, Some(true));
    assert_eq!(res_sec_geo.structured_content.unwrap()["batch"]["vars"], json!({"k": "SecureTextField", "px": "110"}));

    // > 1024 chars is hard-refused (`var_too_long`), never silently truncated.
    let (res_long, _) = run_batch(json!({"steps": [{"tool": "read_field", "id": "huge", "into": "big"}]}), |_| {
        Response::text_data(
            "StaticText",
            Outcome { screen_gen: Some(3), ..Default::default() },
            Some(Data::Element {
                element: Some(Box::new(hit(
                    "StaticText",
                    &"字".repeat(BATCH_MAX_VAR_CHARS + 1),
                    "huge",
                    "",
                    (0.0, 0.0, 100.0, 20.0),
                ))),
                absence_unverified: false,
            }),
        )
    })
    .await;
    assert_eq!(res_long.is_error, Some(true));
    let sc_long = res_long.structured_content.unwrap();
    assert_eq!(sc_long["delivery"], "not_sent");
    assert_eq!(sc_long["batch"]["stopped_reason"], "var_too_long");
    assert!(sc_long["batch"].get("vars").is_none());

    // Required `read_field` miss stops with `not_found`.
    let (res_miss, _) = run_batch(json!({"steps": [{"tool": "read_field", "text": "NoSuch", "into": "x"}]}), |_| {
        Response::text_data(
            "No element",
            Outcome { screen_gen: Some(3), ..Default::default() },
            Some(Data::Element { element: None, absence_unverified: false }),
        )
    })
    .await;
    assert_eq!(res_miss.is_error, Some(true));
    let sc_miss = res_miss.structured_content.unwrap();
    assert_eq!(sc_miss["batch"]["stopped_reason"], "not_found");
    assert_eq!(sc_miss["batch"]["steps"][0]["status"], "missed");

    // --- Case 5: Runtime `unbound_var`, `invalid_var_value`, and 1B execution-point gate after interpolation ---
    let (res_unbound, seen_unbound) = run_batch(
        json!({
            "steps": [
                {"tool": "when", "text": "VIP", "then_steps": [
                    {"tool": "read_field", "text": "Code", "into": "vip_code"}
                ]},
                {"tool": "iphone_type_text", "text": "{{vip_code}}"}
            ]
        }),
        |_| {
            Response::text_data(
                "No element",
                Outcome { screen_gen: Some(4), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            )
        },
    )
    .await;
    assert_eq!(res_unbound.is_error, Some(true));
    let sc_unb = res_unbound.structured_content.unwrap();
    assert_eq!(sc_unb["delivery"], "not_sent");
    assert_eq!(sc_unb["stage"], "preflight");
    assert_eq!(sc_unb["batch"]["stopped_reason"], "unbound_var");
    assert_eq!(sc_unb["batch"]["failed_step"], 3);
    assert_eq!(sc_unb["batch"]["completed_steps"], 1);
    assert_eq!(sc_unb["batch"]["skipped_steps"], 1);
    assert_eq!(seen_unbound.len(), 1, "TypeText with unbound var must never reach daemon");

    // Non-finite numeric value for coordinate placeholder fails closed (`invalid_var_value`).
    for bad_num in ["NaN", "inf", "abc", ""] {
        let bad_val = bad_num.to_owned();
        let (res_bad, seen_bad) = run_batch(
            json!({
                "steps": [
                    {"tool": "read_field", "text": "Coord", "into": "cx"},
                    {"tool": "iphone_tap", "x": "{{cx}}", "y": 100}
                ]
            }),
            move |_| {
                Response::text_data(
                    "StaticText",
                    Outcome { screen_gen: Some(4), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit("StaticText", &bad_val, "", &bad_val, (0.0, 0.0, 10.0, 10.0)))),
                        absence_unverified: false,
                    }),
                )
            },
        )
        .await;
        assert_eq!(res_bad.is_error, Some(true), "bad numeric var {bad_num:?} must fail");
        let sc_bad = res_bad.structured_content.unwrap();
        assert_eq!(sc_bad["delivery"], "not_sent");
        assert_eq!(sc_bad["stage"], "preflight");
        assert_eq!(sc_bad["batch"]["stopped_reason"], "invalid_var_value");
        assert_eq!(seen_bad.len(), 1, "Tap with invalid numeric var must never reach daemon");
    }

    // `{{url}}` producing `javascript:` passes through full `to_request` and is blocked at daemon execution-point 1B gate.
    let (res_js, seen_js) = run_batch(
        json!({
            "steps": [
                {"tool": "read_field", "id": "link", "into": "u"},
                {"tool": "iphone_open_url", "url": "{{u}}"}
            ]
        }),
        |env| match &env.request {
            Request::QueryElement { .. } => Response::text_data(
                "Link",
                Outcome { screen_gen: Some(5), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit(
                        "StaticText",
                        "javascript:alert(1)",
                        "link",
                        "",
                        (0.0, 0.0, 100.0, 20.0),
                    ))),
                    absence_unverified: false,
                }),
            ),
            Request::OpenUrl { url } => {
                // Re-validated OpenUrl reaches the daemon execution-point 1B gate with the resolved `javascript:` scheme.
                assert_eq!(url, "javascript:alert(1)");
                Response::error("URL scheme blocked by 1B").with_failure(Delivery::NotSent, FailureStage::Preflight)
            }
            other => panic!("unexpected in js test: {other:?}"),
        },
    )
    .await;
    assert_eq!(res_js.is_error, Some(true));
    let sc_js = res_js.structured_content.unwrap();
    assert_eq!(sc_js["delivery"], "not_sent");
    assert_eq!(sc_js["stage"], "preflight");
    assert_eq!(sc_js["batch"]["stopped_reason"], "step_error");
    assert_eq!(seen_js.len(), 2);

    // When `when` itself fails (`stale_screen`), skipped_steps includes its entire then + else subtrees + trailing siblings.
    let (res_when_stale, _) = run_batch(
        json!({
            "expect_screen_gen": 99,
            "steps": [
                {
                    "tool": "when",
                    "text": "Banner",
                    "then_steps": [{"tool": "wait", "seconds": 0}, {"tool": "wait", "seconds": 0}],
                    "else_steps": [{"tool": "wait", "seconds": 0}]
                },
                {"tool": "wait", "seconds": 0}
            ]
        }),
        |_| Response::error("stale").with_stale_screen(100),
    )
    .await;
    assert_eq!(res_when_stale.is_error, Some(true));
    let sc_ws = res_when_stale.structured_content.unwrap();
    assert_eq!(sc_ws["stale_screen"], true);
    assert_eq!(sc_ws["batch"]["total_steps"], 5);
    assert_eq!(sc_ws["batch"]["completed_steps"], 0);
    assert_eq!(sc_ws["batch"]["failed_step"], 1);
    assert_eq!(sc_ws["batch"]["skipped_steps"], 4);
    assert_eq!(sc_ws["batch"]["stopped_reason"], "stale_screen");

    // --- Case 6: Kill mutations on all 11 ReadFieldKind variants, absent assert/when, nested when, templated
    //     default/wait/index/scope, preflight-vs-timeout assert errors, and stop_on_app_change after_lock ---
    let (res_fields, _) = run_batch(
        json!({
            "steps": [
                {"tool": "read_field", "id": "box1", "field": "value_or_label", "into": "f_vol"},
                {"tool": "read_field", "id": "box1", "field": "value", "into": "f_val"},
                {"tool": "read_field", "id": "box1", "field": "label", "into": "f_lbl"},
                {"tool": "read_field", "id": "box1", "field": "id", "into": "f_id"},
                {"tool": "read_field", "id": "box1", "field": "kind", "into": "f_kind"},
                {"tool": "read_field", "id": "box1", "field": "x", "into": "f_x"},
                {"tool": "read_field", "id": "box1", "field": "y", "into": "f_y"},
                {"tool": "read_field", "id": "box1", "field": "width", "into": "f_w"},
                {"tool": "read_field", "id": "box1", "field": "height", "into": "f_h"},
                {"tool": "read_field", "id": "box1", "field": "center_x", "into": "f_cx"},
                {"tool": "read_field", "id": "box1", "field": "center_y", "into": "f_cy"}
            ]
        }),
        |_| {
            Response::text_data(
                "TextField",
                Outcome { screen_gen: Some(8), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("TextField", "Title", "box1", "Val99", (10.0, 20.5, 100.0, 40.0)))),
                    absence_unverified: false,
                }),
            )
        },
    )
    .await;
    assert_ne!(res_fields.is_error, Some(true), "all 11 fields must succeed: {res_fields:?}");
    assert_eq!(
        res_fields.structured_content.unwrap()["batch"]["vars"],
        json!({
            "f_cx": "60",
            "f_cy": "40.5",
            "f_h": "40",
            "f_id": "box1",
            "f_kind": "TextField",
            "f_lbl": "Title",
            "f_val": "Val99",
            "f_vol": "Val99",
            "f_w": "100",
            "f_x": "10",
            "f_y": "20.5"
        })
    );

    // `assert(state="absent", timeout=0)` passes when None, fails with `assertion_failed` when Some.
    let (res_abs_ok, _) =
        run_batch(json!({"steps": [{"tool": "assert", "text": "Spinner", "state": "absent", "timeout": 0}]}), |_| {
            Response::text_data(
                "No element",
                Outcome { screen_gen: Some(1), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            )
        })
        .await;
    assert_ne!(res_abs_ok.is_error, Some(true));

    let (res_abs_fail, _) =
        run_batch(json!({"steps": [{"tool": "assert", "text": "Spinner", "state": "absent", "timeout": 0}]}), |_| {
            Response::text_data(
                "Spinner",
                Outcome { screen_gen: Some(1), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("StaticText", "Spinner", "", "", (0.0, 0.0, 10.0, 10.0)))),
                    absence_unverified: false,
                }),
            )
        })
        .await;
    assert_eq!(res_abs_fail.is_error, Some(true));
    assert_eq!(res_abs_fail.structured_content.unwrap()["batch"]["stopped_reason"], "assertion_failed");

    // `assert(timeout > 0)` receiving a Preflight error (e.g. privacy denial) stops with `step_error`, NOT `assertion_failed`.
    let (res_assert_preflight, _) =
        run_batch(json!({"steps": [{"tool": "assert", "text": "Secret", "state": "present", "timeout": 1.0}]}), |_| {
            Response::error("privacy denied").with_failure(Delivery::NotSent, FailureStage::Preflight)
        })
        .await;
    assert_eq!(res_assert_preflight.is_error, Some(true));
    let sc_ap = res_assert_preflight.structured_content.unwrap();
    assert_eq!(sc_ap["batch"]["stopped_reason"], "step_error");
    assert_eq!(sc_ap["batch"]["steps"][0]["status"], "error");

    // `when(state="absent")` + nested `when` + templated `when` condition + lazy `default` not evaluated on hit.
    let (res_nested, seen_nested) = run_batch(
        json!({
            "steps": [
                {"tool": "when", "text": "Never", "then_steps": [
                    {"tool": "read_field", "text": "Never", "into": "unused_var"}
                ]},
                {"tool": "when", "text": "MissingOverlay", "state": "absent", "then_steps": [
                    {"tool": "read_field", "text": "Target", "into": "tgt"},
                    {"tool": "when", "text": "{{tgt}}", "state": "present", "then_steps": [
                        {"tool": "read_field", "text": "{{tgt}}", "into": "found_val", "required": false, "default": "{{unused_var}}"}
                    ], "else_steps": [
                        {"tool": "wait", "seconds": 0}
                    ]}
                ], "else_steps": [
                    {"tool": "wait", "seconds": 0}
                ]}
            ]
        }),
        |env| match &env.request {
            Request::QueryElement { text, .. } if text == "Never" || text == "MissingOverlay" => Response::text_data(
                "No element",
                Outcome { screen_gen: Some(10), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            ),
            Request::QueryElement { text, .. } if text == "Target" => Response::text_data(
                "Target",
                Outcome { screen_gen: Some(10), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("StaticText", "Clock", "", "", (0.0, 0.0, 50.0, 20.0)))),
                    absence_unverified: false,
                }),
            ),
            Request::QueryElement { text, .. } if text == "Clock" => Response::text_data(
                "Clock",
                Outcome { screen_gen: Some(10), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("Button", "ClockTab", "", "", (0.0, 0.0, 50.0, 20.0)))),
                    absence_unverified: false,
                }),
            ),
            other => panic!("unexpected in nested test: {other:?}"),
        },
    )
    .await;
    assert_ne!(res_nested.is_error, Some(true), "nested when + lazy default on hit must pass: {res_nested:?}");
    let sc_n = res_nested.structured_content.unwrap();
    // Nodes: when(Never)[1]+rf[2], when(MissingOverlay)[3]+rf(Target)[4]+when({{tgt}})[5]+rf({{tgt}})[6]+else-wait[7]+outer-else-wait[8] = 8
    // Completed: 1(unmatched) + 3(matched) + 4 + 5(matched) + 6 = 5; Skipped: 2 + 7 + 8 = 3.
    assert_eq!(sc_n["batch"]["total_steps"], 8);
    assert_eq!(sc_n["batch"]["completed_steps"], 5);
    assert_eq!(sc_n["batch"]["skipped_steps"], 3);
    assert_eq!(sc_n["batch"]["vars"], json!({"found_val": "ClockTab", "tgt": "Clock"}));
    assert_eq!(seen_nested.len(), 5);

    // Templated `default` expanding > 1024 chars is hard-refused (`var_too_long`).
    let (res_def_long, _) = run_batch(
        json!({
            "steps": [
                {"tool": "read_field", "text": "Part", "into": "p"},
                {"tool": "read_field", "text": "Missing", "into": "joined", "required": false, "default": "{{p}}{{p}}"}
            ]
        }),
        |env| match &env.request {
            Request::QueryElement { text, .. } if text == "Part" => Response::text_data(
                "Part",
                Outcome { screen_gen: Some(1), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("StaticText", &"x".repeat(600), "", "", (0.0, 0.0, 10.0, 10.0)))),
                    absence_unverified: false,
                }),
            ),
            _ => Response::text_data(
                "No element",
                Outcome { screen_gen: Some(1), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            ),
        },
    )
    .await;
    assert_eq!(res_def_long.is_error, Some(true));
    assert_eq!(res_def_long.structured_content.unwrap()["batch"]["stopped_reason"], "var_too_long");

    // Uint slot (`index`) rejects negative/float, scope slot (`within`) rejects blank, templated `wait` rejects > 5s.
    for (val, step) in [
        ("-1", json!({"tool": "iphone_tap_element", "text": "OK", "index": "{{v}}"})),
        ("1.5", json!({"tool": "iphone_tap_element", "text": "OK", "index": "{{v}}"})),
        ("   ", json!({"tool": "iphone_tap_element", "text": "OK", "within": "{{v}}"})),
        ("9.0", json!({"tool": "wait", "seconds": "{{v}}"})),
    ] {
        let v_str = val.to_owned();
        let (res_inv, seen_inv) = run_batch(
            json!({
                "steps": [
                    {"tool": "read_field", "text": "Src", "into": "v"},
                    step
                ]
            }),
            move |_| {
                Response::text_data(
                    "Src",
                    Outcome { screen_gen: Some(1), ..Default::default() },
                    Some(Data::Element {
                        element: Some(Box::new(hit("StaticText", &v_str, "", &v_str, (0.0, 0.0, 10.0, 10.0)))),
                        absence_unverified: false,
                    }),
                )
            },
        )
        .await;
        assert_eq!(res_inv.is_error, Some(true), "invalid runtime value {val:?} must fail");
        let sc = res_inv.structured_content.unwrap();
        assert_eq!(sc["batch"]["stopped_reason"], "invalid_var_value");
        assert_eq!(sc["delivery"], "not_sent");
        assert_eq!(seen_inv.len(), 1);
    }

    // `stop_on_app_change: true` after `PressButton("lock")` refuses `when`/`assert`/`read_field` with `after_lock`.
    let (res_after_lock, seen_after_lock) = run_batch(
        json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "iphone_press_button", "button": "lock"},
                {"tool": "when", "text": "Clock", "then_steps": [{"tool": "wait", "seconds": 0}]}
            ]
        }),
        |env| match &env.request {
            Request::PressButton { button } if button == "lock" => {
                Response::text_with("Locked", Outcome { screen_gen: Some(2), ..Default::default() })
            }
            other => panic!("unexpected after lock: {other:?}"),
        },
    )
    .await;
    assert_eq!(res_after_lock.is_error, Some(true));
    let sc_al = res_after_lock.structured_content.unwrap();
    assert_eq!(sc_al["batch"]["stopped_reason"], "after_lock");
    assert_eq!(sc_al["batch"]["failed_step"], 2);
    assert_eq!(sc_al["batch"]["completed_steps"], 1);
    assert_eq!(sc_al["batch"]["skipped_steps"], 1);
    assert_eq!(seen_after_lock.len(), 1, "QueryElement must not be sent after lock under stop_on_app_change");

    // --- Case 7 (Round-1 Must-Fixes #2/#3/#4 + M18/M23/M25): stale_screen on read_field/assert, app_changed on
    //     read_field, absence_unverified fail-closed on assert(absent)/when(absent), and zero redundant Settle on
    //     read-only batches with `then: "elements"` ---

    // 7a. `read_field` and `assert` (both timeout=0 and timeout>0) report `stale_screen` cleanly (kills M18/M23).
    for (label, step_json) in [
        ("read_field", json!({"tool": "read_field", "text": "Title", "into": "t"})),
        ("assert_0", json!({"tool": "assert", "text": "Title", "timeout": 0})),
        ("assert_wait", json!({"tool": "assert", "text": "Title", "timeout": 1.0})),
    ] {
        let (res_st, seen_st) =
            run_batch(json!({"expect_screen_gen": 50, "then": "elements", "steps": [step_json]}), |_| {
                Response::error("Screen changed").with_stale_screen(51)
            })
            .await;
        assert_eq!(res_st.is_error, Some(true), "{label} stale_screen must error");
        let sc = res_st.structured_content.unwrap();
        assert_eq!(sc["stale_screen"], true, "{label}: {sc}");
        assert_eq!(sc["expected_screen_gen"], 50, "{label}: {sc}");
        assert_eq!(sc["screen_gen"], 51, "{label}: {sc}");
        assert_eq!(sc["delivery"], "not_sent", "{label}: {sc}");
        assert_eq!(sc["batch"]["stopped_reason"], "stale_screen", "{label}: {sc}");
        assert_eq!(sc["readback"]["screen"], "not_requested", "{label}: stale_screen must skip then readback");
        assert_eq!(seen_st.len(), 1, "{label}: no settle/list_elements after stale_screen");
        assert_eq!(seen_st[0].meta.expect_screen_gen, Some(50), "{label}: must forward expect_screen_gen");
    }

    // 7b. `read_field` hitting foreground app drift stops with `app_changed` (kills M25).
    let (res_rf_app, seen_rf_app) = run_batch(
        json!({
            "stop_on_app_change": true,
            "steps": [
                {"tool": "read_field", "text": "Price", "into": "p"},
                {"tool": "iphone_tap", "x": 10, "y": 20}
            ]
        }),
        |env| match &env.request {
            Request::ForegroundApp { .. } => Response::text_with(
                "com.example.shop",
                Outcome { foreground_app: Some("com.example.shop".into()), screen_gen: Some(5), ..Default::default() },
            ),
            Request::QueryElement { .. } => Response::error(
                "Foreground app changed to com.apple.mobilesafari (was com.example.shop); action not sent",
            )
            .with_failure(Delivery::NotSent, FailureStage::Preflight),
            other => panic!("unexpected in read_field app_changed test: {other:?}"),
        },
    )
    .await;
    assert_eq!(res_rf_app.is_error, Some(true));
    let sc_rfa = res_rf_app.structured_content.unwrap();
    assert_eq!(sc_rfa["batch"]["stopped_reason"], "app_changed");
    assert_eq!(sc_rfa["delivery"], "not_sent");
    assert_eq!(seen_rf_app[1].meta.expect_app.as_deref(), Some("com.example.shop"));
    assert_eq!(seen_rf_app.len(), 2, "subsequent tap must not run after read_field app_changed");

    // 7c. `absence_unverified: true` fails closed for `assert(absent, timeout=0)`, `when(absent)`, and
    //     `when(present)` with `else_steps`, while leaving `when(present)` without `else_steps` as normal `unmatched`.
    let (res_unv_assert, _) =
        run_batch(json!({"steps": [{"tool": "assert", "text": "Ad", "state": "absent", "timeout": 0}]}), |_| {
            Response::text_data(
                "No element matching Ad (screen tree incomplete or empty; absence unverified)",
                Outcome { screen_gen: Some(3), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: true }),
            )
        })
        .await;
    assert_eq!(res_unv_assert.is_error, Some(true));
    let sc_ua = res_unv_assert.structured_content.unwrap();
    assert_eq!(sc_ua["delivery"], "not_sent");
    assert_eq!(sc_ua["stage"], "readback");
    assert_eq!(sc_ua["batch"]["stopped_reason"], "assertion_failed");
    assert_eq!(sc_ua["batch"]["steps"][0]["status"], "assertion_failed");

    let (res_unv_when_abs, seen_unv_when_abs) = run_batch(
        json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Ad",
                    "state": "absent",
                    "then_steps": [{"tool": "iphone_tap", "x": 10, "y": 20}],
                    "else_steps": [{"tool": "iphone_tap", "x": 30, "y": 40}]
                }
            ]
        }),
        |_| {
            Response::text_data(
                "No element matching Ad (ambiguous container scope; absence unverified)",
                Outcome { screen_gen: Some(3), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: true }),
            )
        },
    )
    .await;
    assert_eq!(res_unv_when_abs.is_error, Some(true));
    let sc_uwa = res_unv_when_abs.structured_content.unwrap();
    assert_eq!(sc_uwa["delivery"], "not_sent");
    assert_eq!(sc_uwa["stage"], "readback");
    assert_eq!(sc_uwa["batch"]["stopped_reason"], "step_error");
    assert_eq!(sc_uwa["batch"]["steps"][0]["status"], "error");
    assert_eq!(sc_uwa["batch"]["completed_steps"], 0);
    assert_eq!(sc_uwa["batch"]["failed_step"], 1);
    assert_eq!(sc_uwa["batch"]["skipped_steps"], 2);
    assert_eq!(seen_unv_when_abs.len(), 1, "neither then_steps nor else_steps may run when absence is unverified");

    let (res_unv_when_pres, seen_unv_when_pres) = run_batch(
        json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Ad",
                    "state": "present",
                    "then_steps": [{"tool": "iphone_tap", "x": 10, "y": 20}],
                    "else_steps": [{"tool": "wait", "seconds": 0}]
                }
            ]
        }),
        |_| {
            Response::text_data(
                "No element matching Ad (screen tree incomplete or empty; absence unverified)",
                Outcome { screen_gen: Some(3), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: true }),
            )
        },
    )
    .await;
    // When `else_steps` is present, an unverified miss can't prove absence either, so the else branch must not run.
    assert_eq!(res_unv_when_pres.is_error, Some(true), "when(present) with else_steps must stop on an unverified miss");
    let sc_uwp = res_unv_when_pres.structured_content.unwrap();
    assert_eq!(sc_uwp["delivery"], "not_sent");
    assert_eq!(sc_uwp["stage"], "readback");
    assert_eq!(sc_uwp["batch"]["stopped_reason"], "step_error");
    assert_eq!(sc_uwp["batch"]["steps"][0]["status"], "error");
    assert_eq!(sc_uwp["batch"]["failed_step"], 1);
    assert_eq!(sc_uwp["batch"]["skipped_steps"], 2);
    assert_eq!(seen_unv_when_pres.len(), 1, "neither branch may run when else_steps depends on unverified absence");

    // Without `else_steps`, `when(present)` on an incomplete tree stays `unmatched` so optional guards keep working.
    let (res_unv_when_pres_no_else, seen_unv_when_pres_no_else) = run_batch(
        json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Ad",
                    "state": "present",
                    "then_steps": [{"tool": "iphone_tap", "x": 10, "y": 20}]
                },
                {"tool": "wait", "seconds": 0}
            ]
        }),
        |_| {
            Response::text_data(
                "No element matching Ad (screen tree incomplete or empty; absence unverified)",
                Outcome { screen_gen: Some(3), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: true }),
            )
        },
    )
    .await;
    assert_ne!(
        res_unv_when_pres_no_else.is_error,
        Some(true),
        "when(present) without else_steps must stay unmatched on incomplete tree"
    );
    let sc_uwp_ne = res_unv_when_pres_no_else.structured_content.unwrap();
    assert_eq!(sc_uwp_ne["batch"]["steps"][0]["status"], "unmatched");
    assert_eq!(sc_uwp_ne["batch"]["completed_steps"], 2);
    assert_eq!(sc_uwp_ne["batch"]["skipped_steps"], 1);
    assert_eq!(seen_unv_when_pres_no_else.len(), 1);

    // 7d. Pure read-only batches with `then: "elements"` must NOT send redundant `Request::Settle` (Must-Fix #4).
    let list_ok = || {
        Response::text_data(
            "Button \"OK\"",
            Outcome { screen_gen: Some(8), ..Default::default() },
            Some(Data::Elements {
                elements: vec![],
                matched_count: Some(0),
                truncated: Some(false),
                incomplete: None,
                incomplete_reason: None,
                sparse_tree: None,
            }),
        )
    };
    let (res_ro_when, seen_ro_when) = run_batch(
        json!({
            "then": "elements",
            "steps": [
                {"tool": "when", "text": "广告", "then_steps": [{"tool": "iphone_tap", "x": 10, "y": 20}]}
            ]
        }),
        move |env| match &env.request {
            Request::QueryElement { .. } => Response::text_data(
                "No element",
                Outcome { screen_gen: Some(8), ..Default::default() },
                Some(Data::Element { element: None, absence_unverified: false }),
            ),
            Request::ListElements { .. } => list_ok(),
            Request::Settle { .. } => panic!("read-only when(unmatched) batch must NOT call Settle"),
            other => panic!("unexpected in read-only when test: {other:?}"),
        },
    )
    .await;
    assert_ne!(res_ro_when.is_error, Some(true), "{res_ro_when:?}");
    let sc_rw = res_ro_when.structured_content.unwrap();
    assert_eq!(sc_rw["delivery"], "not_sent");
    assert_eq!(sc_rw["readback"]["settle"], "not_requested");
    assert_eq!(sc_rw["readback"]["screen"], "ok");
    assert_eq!(seen_ro_when.len(), 2);

    let (res_ro_miss, seen_ro_miss) = run_batch(
        json!({
            "then": "elements",
            "steps": [
                {"tool": "read_field", "text": "Title", "into": "t"},
                {"tool": "iphone_tap_element", "text": "Missing"}
            ]
        }),
        move |env| match &env.request {
            Request::QueryElement { .. } => Response::text_data(
                "Title",
                Outcome { screen_gen: Some(8), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("StaticText", "Hello", "", "", (0.0, 0.0, 80.0, 20.0)))),
                    absence_unverified: false,
                }),
            ),
            Request::TapElement { .. } => Response::text_with(
                "No element matching Missing",
                Outcome { tapped_nothing: true, screen_gen: Some(8), ..Default::default() },
            ),
            Request::ListElements { .. } => list_ok(),
            Request::Settle { .. } => panic!("read_field + tap_missed batch must NOT call Settle"),
            other => panic!("unexpected in read_field + tap_missed test: {other:?}"),
        },
    )
    .await;
    assert_eq!(res_ro_miss.is_error, Some(true));
    let sc_rm = res_ro_miss.structured_content.unwrap();
    assert_eq!(sc_rm["delivery"], "not_sent");
    assert_eq!(sc_rm["batch"]["stopped_reason"], "tap_missed");
    assert_eq!(sc_rm["readback"]["settle"], "not_requested");
    assert_eq!(sc_rm["readback"]["screen"], "ok");
    assert_eq!(seen_ro_miss.len(), 3);

    // 7e. `wait` preserves `pending_screen_gen` for the next action, and a real action / non-zero wait runs `Settle`.
    let (res_wait_sg, seen_wait_sg) = run_batch(
        json!({
            "expect_screen_gen": 20,
            "then": "elements",
            "steps": [
                {"tool": "read_field", "text": "Target", "into": "cx", "field": "center_x"},
                {"tool": "wait", "seconds": 0.01},
                {"tool": "iphone_tap", "x": "{{cx}}", "y": 100}
            ]
        }),
        move |env| match &env.request {
            Request::QueryElement { .. } => Response::text_data(
                "Target",
                Outcome { screen_gen: Some(20), ..Default::default() },
                Some(Data::Element {
                    element: Some(Box::new(hit("Button", "Target", "", "", (50.0, 80.0, 100.0, 40.0)))),
                    absence_unverified: false,
                }),
            ),
            Request::Tap { .. } => Response::text_with(
                "Tapped",
                Outcome { alert_checked: true, screen_gen: Some(21), ..Default::default() },
            ),
            Request::Settle { .. } => Response::text("Settled"),
            Request::ListElements { .. } => list_ok(),
            other => panic!("unexpected in wait+sg test: {other:?}"),
        },
    )
    .await;
    assert_ne!(res_wait_sg.is_error, Some(true), "{res_wait_sg:?}");
    let sc_wsg = res_wait_sg.structured_content.unwrap();
    assert_eq!(sc_wsg["readback"]["settle"], "ok");
    assert_eq!(sc_wsg["readback"]["screen"], "ok");
    assert_eq!(seen_wait_sg[0].meta.expect_screen_gen, Some(20), "read_field must carry expect_screen_gen=20");
    assert_eq!(
        seen_wait_sg[1].meta.expect_screen_gen,
        Some(20),
        "Tap after read_field + wait must still carry expect_screen_gen=20"
    );
    assert!(matches!(seen_wait_sg[2].request, Request::Settle { .. }));
    assert!(matches!(seen_wait_sg[3].request, Request::ListElements { .. }));
}

#[tokio::test]
async fn pr2_pinch_ax_method_and_afc_tools_schemas_batch_and_wire_envelopes() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 1. Standard tools = 22 (including iphone_pinch, iphone_fill_secret & iphone_annotate); DEV_TOOLS = 8 (+iphone_pull, +iphone_push); total = 30.
    let std_tools = tools_with(false);
    let all_tools = tools_with(true);
    assert_eq!(std_tools.len(), 22);
    assert_eq!(all_tools.len(), 30);
    assert!(std_tools.iter().any(|t| t.name == "iphone_pinch"));
    assert!(!std_tools.iter().any(|t| t.name == "iphone_pull" || t.name == "iphone_push"));
    assert!(all_tools.iter().any(|t| t.name == "iphone_pull"));
    assert!(all_tools.iter().any(|t| t.name == "iphone_push"));

    // 2. Device binding, input reporting, and alert-check classifications.
    for name in ["iphone_pinch", "iphone_pull", "iphone_push"] {
        assert!(binding::requires_session_device(name), "{name} must require session device pinning");
    }
    assert!(reports_input("iphone_pinch"));
    assert!(wants_alert_check(&Request::Pinch { x: 200.0, y: 400.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 }));
    assert!(!wants_alert_check(&Request::AfcPull { remote_path: "/Downloads/a.bin".into(), local_rel_path: None }));
    assert!(!wants_alert_check(&Request::AfcPush {
        local_rel_path: "a.bin".into(),
        remote_path: "/Downloads/a.bin".into()
    }));

    // 3. `iphone_pinch` arg parsing, no-op rejection, `iphone_batch` interpolation, and `one_gesture` exclusion.
    assert_eq!(
        to_request(
            "iphone_pinch",
            &args(json!({"x": 215, "y": 466, "scale": 2.0, "rotation_deg": 45, "seconds": 0.5}))
        )
        .unwrap(),
        Request::Pinch { x: 215.0, y: 466.0, scale: 2.0, rotation_deg: 45.0, duration_ms: 500 }
    );
    assert!(to_request("iphone_pinch", &args(json!({"x": 215, "y": 466}))).is_err(), "no-op pinch must fail");
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Map", "field": "center_x", "into": "cx"},
                {"tool": "read_field", "text": "Map", "field": "center_y", "into": "cy"},
                {"tool": "iphone_pinch", "x": "{{cx}}", "y": "{{cy}}", "scale": 2.0}
            ]
        })))
        .is_ok(),
        "templated iphone_pinch must validate cleanly in iphone_batch"
    );
    // Pure-rotation templated `iphone_pinch` (only `rotation_deg` templated, `scale` omitted -> default 1.0)
    // must pass static `batch_steps` preflight (synthetic `rotation_deg = 45.0`), while templating only `x`
    // with default `scale=1.0, rotation_deg=0.0` is still rejected statically as a no-op!
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Angle", "into": "angle", "required": false, "default": "0"},
                {"tool": "iphone_pinch", "x": 200, "y": 400, "rotation_deg": "{{angle}}"}
            ]
        })))
        .is_ok(),
        "pure-rotation templated iphone_pinch must pass static batch preflight"
    );
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Map", "field": "center_x", "into": "cx"},
                {"tool": "iphone_pinch", "x": "{{cx}}", "y": 400}
            ]
        })))
        .is_err(),
        "no-op iphone_pinch (neither scale nor rotation_deg given) must still fail static batch preflight"
    );
    assert!(
        batch_steps(&args(json!({
            "one_gesture": true,
            "steps": [{"tool": "iphone_pinch", "x": 200, "y": 400, "scale": 2.0}]
        })))
        .is_err(),
        "iphone_pinch must be rejected with one_gesture=true"
    );
    assert!(
        batch_steps(&args(json!({
            "steps": [{"tool": "iphone_pull", "remote_path": "/Downloads/a.bin"}]
        })))
        .is_err(),
        "iphone_pull must not be allowed inside iphone_batch"
    );

    // 4. `iphone_tap_element(method)`: parsing, `StaticOnly` in batch, `reuse_elements` preservation, and
    //    fail-closed `"op": "tap_method"` wire envelope over IPC.
    assert!(to_request("iphone_tap_element", &args(json!({"text": "Alarm", "method": "bogus"}))).is_err());
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "X", "into": "m"},
                {"tool": "iphone_tap_element", "text": "Alarm", "method": "{{m}}"}
            ]
        })))
        .is_err(),
        "method must be StaticOnly in iphone_batch"
    );
    let reused = batch_steps(&args(json!({
        "reuse_elements": true,
        "steps": [{"tool": "iphone_tap_element", "text": "Alarm", "method": "ax"}]
    })))
    .unwrap();
    assert_eq!(
        reused[0],
        Step::Request {
            tool: "iphone_tap_element".into(),
            req: Request::TapElement {
                text: "Alarm".into(),
                index: 0,
                max_age_ms: BATCH_REUSE_MS,
                scroll: None,
                selector: protocol::ElementSelector::default(),
                method: protocol::TapMethod::Ax,
            }
        }
    );

    // Verify real IPC wire encoding for `iphone_tap_element(method: "ax", within: "Row", expect_screen_gen: 7)`,
    // `iphone_pinch`, runtime no-op pure-rotation `iphone_batch` (Must-Fix #2), AND end-to-end `iphone_pull` /
    // `iphone_push` through `call_tool_inner` (Must-Fix #1: dev-tools gate + `Data::AfcTransfer` + `screen_gen`).
    let _dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = _dir.path().join("pr2-wire.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    let server = McpServer::new(socket.clone(), false, None).with_dev_tools(true);
    let server_no_dev = McpServer::new(socket, false, None).with_dev_tools(false);
    let daemon = async {
        let mut seen_tap_wire = None;
        for step in 0..10 {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match step {
                0 | 2 | 4 | 6 | 8 => {
                    assert_eq!(req["op"], "daemon", "step {step}: {req}");
                    Response::text(json!({"device": {"udid": "A"}, "endpoint_id": "usb:1"}).to_string())
                }
                1 => {
                    seen_tap_wire = Some(req);
                    Response::text_with(
                        "Tapped Button \"Alarm\" (ax)",
                        protocol::Outcome { alert_checked: true, screen_gen: Some(8), ..Default::default() },
                    )
                }
                3 => {
                    assert_eq!(req["op"], protocol::ON_ENDPOINT);
                    assert_eq!(req["request"]["op"], "pinch");
                    Response::text_with(
                        "Pinched (215,466) scale 2x",
                        protocol::Outcome { alert_checked: true, screen_gen: Some(9), ..Default::default() },
                    )
                }
                5 => {
                    // Runtime pure-rotation batch: `read_field` misses -> binds default "0"; NO `Request::Pinch` sent!
                    assert_eq!(req["op"], protocol::ON_ENDPOINT);
                    assert_eq!(req["request"]["op"], "query_element");
                    Response::text_data(
                        "No element",
                        protocol::Outcome { screen_gen: Some(9), ..Default::default() },
                        Some(protocol::Data::Element { element: None, absence_unverified: false }),
                    )
                }
                7 => {
                    assert_eq!(req["op"], "afc_push");
                    assert_eq!(req["expect_udid"], "A");
                    Response::text_data(
                        "Pushed upload.txt -> /Downloads/a.bin (42 bytes)",
                        protocol::Outcome { screen_gen: Some(11), ..Default::default() },
                        Some(protocol::Data::AfcTransfer(Box::new(protocol::AfcTransferData {
                            direction: protocol::AfcDirection::Push,
                            remote_path: "/Downloads/a.bin".into(),
                            local_rel_path: "upload.txt".into(),
                            host_path: "/tmp/files/upload.txt".into(),
                            bytes: 42,
                            sha256: "deadbeef".into(),
                        }))),
                    )
                }
                _ => {
                    assert_eq!(req["op"], "afc_pull");
                    assert_eq!(req["expect_udid"], "A");
                    Response::text_data(
                        "Pulled /Downloads/a.bin -> pull/a.bin (42 bytes)",
                        protocol::Outcome::default(),
                        Some(protocol::Data::AfcTransfer(Box::new(protocol::AfcTransferData {
                            direction: protocol::AfcDirection::Pull,
                            remote_path: "/Downloads/a.bin".into(),
                            local_rel_path: "pull/a.bin".into(),
                            host_path: "/tmp/files/pull/a.bin".into(),
                            bytes: 42,
                            sha256: "deadbeef".into(),
                        }))),
                    )
                }
            };
            peer.write_all(format!("{}\n", json!(reply)).as_bytes()).await.unwrap();
        }
        seen_tap_wire.unwrap()
    };
    let client = async {
        // Without dev tools enabled, `iphone_pull` and `iphone_push` fail immediately without contacting daemon.
        for (tool, a) in [
            ("iphone_pull", json!({"remote_path": "/Downloads/a.bin"})),
            ("iphone_push", json!({"local_path": "upload.txt", "remote_path": "/Downloads/a.bin"})),
        ] {
            let r =
                server_no_dev.call_tool_inner(CallToolRequestParams::new(tool).with_arguments(args(a))).await.unwrap();
            let CallToolResponse::Complete(res) = r else { panic!() };
            assert_eq!(res.is_error, Some(true), "{tool} must be refused without DEV_TOOLS");
            let txt = res.content[0].as_text().unwrap().text.as_str();
            assert!(txt.contains("IPHONE_CONTROL_DEV_TOOLS=1"), "expected DEV_TOOLS hint for {tool}: {txt}");
        }

        let r1 = server
            .call_tool_inner(CallToolRequestParams::new("iphone_tap_element").with_arguments(args(json!({
                "text": "Alarm",
                "within": "Row",
                "method": "ax",
                "expect_screen_gen": 7
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res1) = r1 else { panic!() };
        assert_ne!(res1.is_error, Some(true), "{res1:?}");

        let r2 = server
            .call_tool_inner(CallToolRequestParams::new("iphone_pinch").with_arguments(args(json!({
                "x": 215,
                "y": 466,
                "scale": 2.0
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res2) = r2 else { panic!() };
        assert_ne!(res2.is_error, Some(true), "{res2:?}");
        assert_eq!(res2.structured_content.as_ref().unwrap()["delivery"], "sent");

        // Pure-rotation templated batch where runtime `angle` resolves to "0" -> fails cleanly at runtime
        // (`invalid_var_value`, `delivery == "not_sent"`) without sending `Request::Pinch`.
        let r3 = server
            .call_tool_inner(CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
                "steps": [
                    {"tool": "read_field", "text": "MissingAngle", "into": "angle", "required": false, "default": "0"},
                    {"tool": "iphone_pinch", "x": 200, "y": 400, "rotation_deg": "{{angle}}"}
                ]
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res3) = r3 else { panic!() };
        assert_eq!(res3.is_error, Some(true), "runtime angle=0 pinch must fail: {res3:?}");
        let sc3 = res3.structured_content.as_ref().unwrap();
        assert_eq!(sc3["delivery"], "not_sent");
        assert_eq!(sc3["batch"]["stopped_reason"], "invalid_var_value");
        assert_eq!(sc3["batch"]["failed_step"], 2);

        // End-to-end `iphone_push` through `call_tool_inner` MUST preserve `Data::AfcTransfer` AND `screen_gen`!
        let r4 = server
            .call_tool_inner(CallToolRequestParams::new("iphone_push").with_arguments(args(json!({
                "local_path": "upload.txt",
                "remote_path": "/Downloads/a.bin"
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res4) = r4 else { panic!() };
        assert_ne!(res4.is_error, Some(true), "iphone_push failed: {res4:?}");
        let sc4 = res4.structured_content.as_ref().expect("iphone_push must preserve structured_content");
        assert_eq!(sc4["type"], "afc_transfer");
        assert_eq!(sc4["direction"], "push");
        assert_eq!(sc4["remote_path"], "/Downloads/a.bin");
        assert_eq!(sc4["local_rel_path"], "upload.txt");
        assert_eq!(sc4["host_path"], "/tmp/files/upload.txt");
        assert_eq!(sc4["bytes"], 42);
        assert_eq!(sc4["sha256"], "deadbeef");
        assert_eq!(sc4["screen_gen"], 11);

        // End-to-end `iphone_pull` through `call_tool_inner` preserves `Data::AfcTransfer`.
        let r5 = server
            .call_tool_inner(CallToolRequestParams::new("iphone_pull").with_arguments(args(json!({
                "remote_path": "/Downloads/a.bin"
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res5) = r5 else { panic!() };
        assert_ne!(res5.is_error, Some(true), "iphone_pull failed: {res5:?}");
        let sc5 = res5.structured_content.as_ref().expect("iphone_pull must preserve structured_content");
        assert_eq!(sc5["type"], "afc_transfer");
        assert_eq!(sc5["direction"], "pull");
        assert_eq!(sc5["remote_path"], "/Downloads/a.bin");
        assert_eq!(sc5["local_rel_path"], "pull/a.bin");
        assert_eq!(sc5["bytes"], 42);
        assert_eq!(sc5["sha256"], "deadbeef");
    };
    let (wire_tap, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
    assert_eq!(wire_tap["op"], protocol::TAP_METHOD_GUARDED, "method=ax must use fail-closed tap_method envelope");
    assert_eq!(wire_tap["screen_gen"], 7);
    assert_eq!(wire_tap["request"]["op"], "tap_element");
    assert_eq!(wire_tap["request"]["method"], "ax");
    assert_eq!(wire_tap["request"]["selector"]["within"], "Row");
}

#[tokio::test]
async fn control_mode_dry_run_single_step_batch_and_iphone_annotate_wire_behavior() {
    use protocol::{AnnotationKind, AnnotationSpec, ControlMode, Delivery, Outcome, RequestEnvelope};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 1. Pure parsing of `iphone_annotate` and batch placeholder validation.
    let ann = to_request(
        "iphone_annotate",
        &args(json!({"kind": "box", "x": 10, "y": 20, "width": 80, "height": 40, "label": "点这里", "ttl_ms": 3000})),
    )
    .unwrap();
    assert_eq!(
        ann,
        Request::Annotate(AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(80.0),
            height: Some(40.0),
            x2: None,
            y2: None,
            label: Some("点这里".into()),
            ttl_ms: Some(3000),
        })
    );
    assert!(to_request("iphone_annotate", &args(json!({"kind": "box", "x": 10, "y": 20}))).is_err());
    assert!(to_request("iphone_annotate", &args(json!({"kind": "clear"}))).is_ok());

    // Batch `iphone_annotate` supports `{{var}}` coordinates and forbids `{{var}}` in `kind`.
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Btn", "field": "center_x", "into": "cx"},
                {"tool": "read_field", "text": "Btn", "field": "center_y", "into": "cy"},
                {"tool": "iphone_annotate", "kind": "point", "x": "{{cx}}", "y": "{{cy}}", "label": "Target"}
            ]
        })))
        .is_ok()
    );
    assert!(
        batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Btn", "into": "k"},
                {"tool": "iphone_annotate", "kind": "{{k}}"}
            ]
        })))
        .is_err()
    );

    // Must-Fix 6: `task::redact` scrubs OTP codes in top-level `iphone_annotate` and nested `iphone_batch` `when`
    // branches before `TaskStep` is sent to the daemon.
    let redacted_ann = task::redact(
        "iphone_annotate",
        &args(json!({"kind": "box", "x": 1, "y": 2, "width": 10, "height": 10, "label": "输入验证码 482910"})),
    );
    assert!(
        !redacted_ann["label"].as_str().unwrap().contains("482910"),
        "top-level annotate label must redact OTP: {redacted_ann:?}"
    );
    let redacted_batch = task::redact(
        "iphone_batch",
        &args(json!({
            "steps": [{
                "tool": "when",
                "text": "Login",
                "then_steps": [
                    {"tool": "iphone_annotate", "kind": "point", "x": 10, "y": 20, "label": "OTP 482910"}
                ]
            }]
        })),
    );
    let nested_lbl = redacted_batch["steps"][0]["then_steps"][0]["label"].as_str().unwrap();
    assert!(!nested_lbl.contains("482910"), "nested batch annotate label must redact OTP: {nested_lbl}");

    // 2. End-to-end MCP server in `DryRun` mode over a mock daemon socket:
    //    - Single-step `iphone_tap` WITHOUT `expect_text` (M06: daemon returns `Outcome { dry_run: true, delivery: None }`
    //      -> `Response::delivery` must yield `Delivery::NotSent`)
    //    - Single-step `iphone_tap` with `expect_text` + `then: "elements"`:
    //      * Wire envelope uses highest-priority `op = "mode_guarded"`, `mode = "dry_run"`
    //      * Skips `Settle`, `AlertCheck`, and `WaitFor(expect_text)` (reports `expectation.skipped == "dry_run"`)
    //      * Reports `dry_run: true` and `delivery: "not_sent"`
    //    - Single-step `iphone_tap_element` in `DryRun` with `tapped_nothing: true` + `expect_text` (Must-Fix 7):
    //      * Must fail (`is_error == Some(true)`), `stage == "preflight"`, `expectation.skipped == "tapped_nothing"`,
    //        `dry_run: true`, `delivery: "not_sent"`.
    //    - `iphone_annotate` with `expect_screen_gen` (Must-Fix 7): accepted by `check_args` and forwarded inside
    //      `mode_guarded` with `screen_gen`.
    //    - `iphone_batch` in `DryRun` mode:
    //      * Each dry-run action reports `status: "dry_run"`, `delivery: "not_sent"`, increments `completed_steps`,
    //        and continues to the next step without triggering `Settle` or `AlertCheck`.
    let dir = ictl_fs::short_temp_dir("mcp2e");
    let sock = dir.join("ctl.sock");
    let listener = protocol::ipc::Listener::bind(&sock).unwrap();

    let daemon = async move {
        let mut received: Vec<Value> = Vec::new();
        for _ in 0..12 {
            let Ok((stream, _)) = listener.accept().await else { break };
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.unwrap();
            let raw: Value = serde_json::from_str(&line).unwrap();
            let env: RequestEnvelope = serde_json::from_str(&line).unwrap();
            let resp = match &env.request {
                Request::Daemon => {
                    let snap = serde_json::json!({
                        "device": {"udid": "UDID-2E", "name": "iPhone 2E"},
                        "endpoint_id": "ep-2e"
                    });
                    Response::text(snap.to_string())
                }
                Request::Tap { x, y, .. } => {
                    received.push(raw);
                    // Deliberately leave `delivery: None` to prove `Response::delivery` classifies `dry_run: true` as
                    // `Delivery::NotSent` (kills M06).
                    Response::text_with(
                        format!("[DRY-RUN] tap ({x:.0}, {y:.0})"),
                        Outcome { dry_run: true, delivery: None, screen_gen: Some(5), ..Default::default() },
                    )
                }
                Request::TapElement { text, .. } => {
                    received.push(raw);
                    Response::text_with(
                        format!("[DRY-RUN] \"{text}\" not found; not tapped"),
                        Outcome {
                            dry_run: true,
                            tapped_nothing: true,
                            delivery: Some(Delivery::NotSent),
                            screen_gen: Some(5),
                            ..Default::default()
                        },
                    )
                }
                Request::Annotate(_) => {
                    received.push(raw);
                    Response::text_with("Annotated", Outcome { screen_gen: Some(5), ..Default::default() })
                }
                Request::TypeText { text, .. } => {
                    received.push(raw);
                    Response::text_with(
                        format!("[DRY-RUN] type \"{text}\""),
                        Outcome {
                            dry_run: true,
                            delivery: Some(Delivery::NotSent),
                            screen_gen: Some(5),
                            ..Default::default()
                        },
                    )
                }
                Request::ListElements { .. } => {
                    received.push(raw);
                    Response::text_data(
                        "elements",
                        Outcome { screen_gen: Some(5), ..Default::default() },
                        Some(protocol::Data::Elements {
                            elements: vec![],
                            matched_count: Some(0),
                            truncated: Some(false),
                            incomplete: Some(false),
                            incomplete_reason: None,
                            sparse_tree: None,
                        }),
                    )
                }
                other => {
                    panic!("unexpected daemon request in dry_run (must skip Settle/AlertCheck/WaitFor): {other:?}")
                }
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            w.write_all(out.as_bytes()).await.unwrap();
        }
        received
    };

    let srv = McpServer::new_with_mode(sock.clone(), false, None, ControlMode::DryRun);
    let client = async move {
        // M06: Single-step dry_run WITHOUT `expect_text`, relying on `Outcome { dry_run: true, delivery: None }`.
        let r0 = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_tap").with_arguments(args(json!({
                "x": 10, "y": 20
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res0) = r0 else { panic!() };
        assert_ne!(res0.is_error, Some(true), "dry_run plain tap must succeed: {res0:?}");
        let sc0 = res0.structured_content.as_ref().unwrap();
        assert_eq!(sc0["dry_run"], true);
        assert_eq!(sc0["delivery"], "not_sent");

        // Single-step dry_run with `expect_text` + `then: "elements"`
        let r1 = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_tap").with_arguments(args(json!({
                "x": 100, "y": 200, "expect_text": "Success", "then": "elements"
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res1) = r1 else { panic!() };
        assert_ne!(res1.is_error, Some(true), "dry_run single step must succeed: {res1:?}");
        let sc1 = res1.structured_content.as_ref().unwrap();
        assert_eq!(sc1["dry_run"], true);
        assert_eq!(sc1["delivery"], "not_sent");
        assert_eq!(sc1["expectation"]["skipped"], "dry_run");
        assert_eq!(sc1["readback"]["settle"], "not_requested");

        // Must-Fix 7a: Single-step dry_run `iphone_tap_element` with `tapped_nothing: true` + `expect_text` MUST fail!
        let r_miss = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_tap_element").with_arguments(args(json!({
                "text": "MissingBtn", "expect_text": "Done"
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res_miss) = r_miss else { panic!() };
        assert_eq!(res_miss.is_error, Some(true), "dry_run missed target + expect_text must fail: {res_miss:?}");
        let sc_miss = res_miss.structured_content.as_ref().unwrap();
        assert_eq!(sc_miss["dry_run"], true);
        assert_eq!(sc_miss["delivery"], "not_sent");
        assert_eq!(sc_miss["stage"], "preflight");
        assert_eq!(sc_miss["expectation"]["skipped"], "tapped_nothing");

        // Must-Fix 7b: `iphone_annotate` accepts optional `expect_screen_gen` and forwards it in the wire envelope.
        let r_ann = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_annotate").with_arguments(args(json!({
                "kind": "point", "x": 100, "y": 200, "label": "Look here", "expect_screen_gen": 5
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res_ann) = r_ann else { panic!() };
        assert_ne!(res_ann.is_error, Some(true), "iphone_annotate with expect_screen_gen must succeed: {res_ann:?}");

        // Batch dry_run with 2 actions + `expect_text`
        let r2 = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
                "steps": [
                    {"tool": "iphone_tap", "x": 50, "y": 60},
                    {"tool": "iphone_type_text", "text": "hello"}
                ],
                "expect_text": "Sent"
            }))))
            .await
            .unwrap();
        let CallToolResponse::Complete(res2) = r2 else { panic!() };
        assert_ne!(res2.is_error, Some(true), "dry_run batch must succeed: {res2:?}");
        let sc2 = res2.structured_content.as_ref().unwrap();
        assert_eq!(sc2["dry_run"], true);
        assert_eq!(sc2["delivery"], "not_sent");
        assert_eq!(sc2["expectation"]["skipped"], "dry_run");
        assert_eq!(sc2["batch"]["completed_steps"], 2);
        assert_eq!(sc2["batch"]["steps"][0]["status"], "dry_run");
        assert_eq!(sc2["batch"]["steps"][1]["status"], "dry_run");
    };

    let (received, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
    // 1 plain Tap + 1 Tap + 1 ListElements + 1 TapElement + 1 Annotate + 2 batch steps = 7 non-Daemon calls.
    assert_eq!(received.len(), 7, "received: {received:?}");
    assert_eq!(received[0]["op"], protocol::MODE_GUARDED);
    assert_eq!(received[0]["mode"], "dry_run");
    assert_eq!(received[0]["request"]["op"], "tap");
    assert_eq!(received[4]["op"], protocol::MODE_GUARDED);
    assert_eq!(received[4]["screen_gen"], 5);
    assert_eq!(received[4]["request"]["op"], "annotate");
    assert_eq!(received[5]["op"], protocol::MODE_GUARDED);
    assert_eq!(received[6]["op"], protocol::MODE_GUARDED);
}

#[tokio::test]
async fn sparse_tree_propagates_through_list_elements_and_action_then_elements() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 1. Output schema exposes optional `sparse_tree` (boolean) without adding it to `required`.
    let els_schema = elements_output_schema();
    assert_eq!(els_schema["properties"]["sparse_tree"]["type"], "boolean");
    assert_eq!(els_schema["required"], json!(["elements"]));

    // 2. Direct `to_result` exposes `sparse_tree: true` only when true, omitting it for `None` and `Some(false)`.
    for val in [None, Some(false)] {
        let r = to_result(Response::text_data(
            "Button \"OK\"",
            protocol::Outcome { screen_gen: Some(4), ..Default::default() },
            Some(protocol::Data::Elements {
                elements: vec![],
                matched_count: Some(0),
                truncated: Some(false),
                incomplete: None,
                incomplete_reason: None,
                sparse_tree: val,
            }),
        ));
        let sc = r.structured_content.expect("structured_content");
        assert!(sc.get("sparse_tree").is_none(), "val={val:?} must omit sparse_tree: {sc}");
        assert_eq!(sc["screen_gen"], 4);
    }

    // 3. Full socket round-trip: `iphone_list_elements`, `iphone_tap(then="elements")`, and
    //    `iphone_batch(then="elements")` all surface `structuredContent.sparse_tree: true` when sparse
    //    and omit `sparse_tree` when non-sparse.
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let sock = dir.path().join("sparse-tree-mcp.sock");
    let listener = ictl_protocol::ipc::Listener::bind(&sock).unwrap();

    let snap = Response::text(json!({"device": {"udid": "U-SPARSE"}, "endpoint_id": "usb:1"}).to_string());
    let sparse_list = Response::text_data(
        "No elements with text found\nNote: this screen exposes very few accessibility elements; use iphone_screenshot (optionally with grid=true)",
        protocol::Outcome { screen_gen: Some(11), ..Default::default() },
        Some(protocol::Data::Elements {
            elements: vec![],
            matched_count: Some(0),
            truncated: Some(false),
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: Some(true),
        }),
    );
    let rich_list = Response::text_data(
        "Button \"Settings\"",
        protocol::Outcome { screen_gen: Some(12), ..Default::default() },
        Some(protocol::Data::Elements {
            elements: vec![protocol::ElementData {
                kind: "Button".into(),
                label: "Settings".into(),
                x: 20.0,
                y: 80.0,
                width: 120.0,
                height: 44.0,
            }],
            matched_count: Some(1),
            truncated: Some(false),
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: None,
        }),
    );

    let daemon = async {
        // Call 1: iphone_list_elements (sparse) -> list_elements
        // Call 2: iphone_list_elements (rich) -> list_elements
        // Call 3: iphone_tap(then="elements") (sparse) -> tap, settle, list_elements (preceded by daemon snapshot if unbound)
        // Call 4: iphone_batch(then="elements") (sparse) -> tap, settle, list_elements
        let mut replies = std::collections::VecDeque::from([
            ("list_elements", sparse_list.clone()),
            ("list_elements", rich_list.clone()),
            ("tap", Response::text_with("Tapped", protocol::Outcome { screen_gen: Some(13), ..Default::default() })),
            ("settle", Response::text("Picture still (0.3 s)")),
            ("list_elements", sparse_list.clone()),
            ("tap", Response::text_with("Tapped", protocol::Outcome { screen_gen: Some(14), ..Default::default() })),
            ("settle", Response::text("Screen settled (0.2 s)")),
            ("list_elements", rich_list),
            ("tap", Response::text_with("Tapped", protocol::Outcome { screen_gen: Some(15), ..Default::default() })),
            ("settle", Response::text("Picture still (0.3 s)")),
            ("list_elements", sparse_list),
        ]);
        while !replies.is_empty() {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let raw: Value = serde_json::from_str(&line).unwrap();
            let op = if raw["op"] == protocol::ON_ENDPOINT {
                raw["request"]["op"].as_str().unwrap()
            } else {
                raw["op"].as_str().unwrap()
            };
            let resp = if op == "daemon" {
                snap.clone()
            } else {
                let (expected_op, resp) = replies.pop_front().unwrap();
                assert_eq!(op, expected_op, "raw={raw}");
                resp
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            peer.write_all(out.as_bytes()).await.unwrap();
        }
    };

    let srv = McpServer::new(sock, false, None);
    let client = async {
        let CallToolResponse::Complete(r1) = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_list_elements").with_arguments(args(json!({}))))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r1.is_error, Some(true));
        let sc1 = r1.structured_content.expect("list_elements sparse structured_content");
        assert_eq!(sc1["type"], "elements");
        assert_eq!(sc1["sparse_tree"], true);
        assert_eq!(sc1["screen_gen"], 11);

        let CallToolResponse::Complete(r2) = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_list_elements").with_arguments(args(json!({}))))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r2.is_error, Some(true));
        let sc2 = r2.structured_content.expect("list_elements rich structured_content");
        assert!(sc2.get("sparse_tree").is_none(), "rich tree must omit sparse_tree: {sc2}");

        let CallToolResponse::Complete(r3) = srv
            .call_tool_inner(
                CallToolRequestParams::new("iphone_tap")
                    .with_arguments(args(json!({"x": 100, "y": 200, "then": "elements"}))),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r3.is_error, Some(true));
        let sc3 = r3.structured_content.expect("tap then=elements structured_content");
        assert_eq!(sc3["sparse_tree"], true);
        assert_eq!(sc3["delivery"], "sent");
        assert_eq!(sc3["readback"]["screen"], "ok");

        let CallToolResponse::Complete(r3_rich) = srv
            .call_tool_inner(
                CallToolRequestParams::new("iphone_tap")
                    .with_arguments(args(json!({"x": 100, "y": 200, "then": "elements"}))),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r3_rich.is_error, Some(true));
        let sc3_rich = r3_rich.structured_content.expect("tap then=elements rich structured_content");
        assert!(sc3_rich.get("sparse_tree").is_none(), "rich then=elements must omit sparse_tree: {sc3_rich}");
        assert_eq!(sc3_rich["delivery"], "sent");

        let CallToolResponse::Complete(r4) = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
                "steps": [{"tool": "iphone_tap", "x": 120, "y": 240}],
                "then": "elements"
            }))))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r4.is_error, Some(true));
        let sc4 = r4.structured_content.expect("batch then=elements structured_content");
        assert_eq!(sc4["sparse_tree"], true);
        assert_eq!(sc4["delivery"], "sent");
        assert_eq!(sc4["batch"]["completed_steps"], 1);
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn fill_secret_mcp_schema_batch_delivery_and_dry_run() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let handle = format!("{}{}DEMO", protocol::SECRET_HANDLE_SCHEME, protocol::env::SECRET_ENV_PREFIX);

    // 1. Tool classification, arg validation, and batch StaticOnly enforcement.
    assert!(BATCH_TOOLS.contains(&"iphone_fill_secret"));
    assert!(reports_input("iphone_fill_secret"));
    assert!(requires_session_device("iphone_fill_secret"));
    assert!(wants_alert_check(&Request::FillSecret { handle: handle.clone(), submit: false }));
    assert_eq!(
        to_request("iphone_fill_secret", &args(json!({"handle": handle}))),
        Ok(Request::FillSecret { handle: handle.clone(), submit: false })
    );
    assert_eq!(
        to_request("iphone_fill_secret", &args(json!({"handle": handle, "submit": true}))),
        Ok(Request::FillSecret { handle: handle.clone(), submit: true })
    );
    assert!(to_request("iphone_fill_secret", &args(json!({"handle": "env://HOME"}))).is_err());
    assert!(to_request("iphone_fill_secret", &args(json!({"handle": "keychain://demo"}))).is_err());
    assert!(check_args("iphone_fill_secret", &args(json!({"handle": handle, "submit": true})), &[], true).is_ok());
    assert!(check_args("iphone_fill_secret", &args(json!({"handle": handle, "text": "no"})), &[], true).is_err());

    // Batch accepts static valid handle, rejects invalid handle at preflight, and refuses `{{var}}` handle injection
    // specifically via `ArgSlot::StaticOnly` (kills M25, even when prefixed with `env://ICTL_SECRET_`).
    assert!(batch_steps(&args(json!({"steps": [{"tool": "iphone_fill_secret", "handle": handle}]}))).is_ok());
    assert!(batch_steps(&args(json!({"steps": [{"tool": "iphone_fill_secret", "handle": "env://HOME"}]}))).is_err());
    let prefixed_tpl =
        format!("{}{}{{h}}", protocol::SECRET_HANDLE_SCHEME, protocol::env::SECRET_ENV_PREFIX).replace("{h}", "{{h}}");
    for tpl in ["{{h}}".to_owned(), prefixed_tpl] {
        let err = batch_steps(&args(json!({
            "steps": [
                {"tool": "read_field", "text": "Hint", "into": "h"},
                {"tool": "iphone_fill_secret", "handle": tpl}
            ]
        })))
        .expect_err("batch must forbid interpolating untrusted read_field variables into iphone_fill_secret handle");
        assert!(
            err.contains("does not support {{var}} interpolation") || err.contains("不支持 {{var}} 模板插值"),
            "expected ArgSlot::StaticOnly interpolation refusal for {tpl:?}, got: {err}"
        );
    }

    // 2. End-to-end socket dispatch: Drive (Sent + field unverified + expect_text), DryRun (NotSent + dry_run), and batch.
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let sock = dir.path().join("fill-secret.sock");
    let listener = protocol::ipc::Listener::bind(&sock).unwrap();
    let expected_handle = handle.clone();
    let daemon = async move {
        let snap = Response::text(json!({"device": {"udid": "UDID-SECRET"}, "endpoint_id": "boot:1"}).to_string());
        let mut replies: std::collections::VecDeque<(&str, Response)> = std::collections::VecDeque::from([
            (
                "fill_secret",
                Response::text_with(
                    format!("Filled secret handle {expected_handle} into password field"),
                    protocol::Outcome {
                        field_verified: Some(false),
                        alert_checked: true,
                        screen_gen: Some(21),
                        ..Default::default()
                    },
                ),
            ),
            (
                "wait_for",
                Response::text_with("Found Welcome", protocol::Outcome { screen_gen: Some(21), ..Default::default() }),
            ),
            (
                "fill_secret",
                Response::text_with(
                    format!("[DRY-RUN] iphone_fill_secret({expected_handle})"),
                    protocol::Outcome {
                        dry_run: true,
                        delivery: Some(Delivery::NotSent),
                        screen_gen: Some(21),
                        ..Default::default()
                    },
                ),
            ),
            (
                "fill_secret",
                Response::text_with(
                    format!("Filled secret handle {expected_handle} into password field and pressed Return"),
                    protocol::Outcome {
                        field_verified: Some(false),
                        alert_checked: true,
                        screen_gen: Some(22),
                        ..Default::default()
                    },
                ),
            ),
        ]);
        while !replies.is_empty() {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let raw: Value = serde_json::from_str(&line).unwrap();
            let mut inner = &raw;
            while let Some(next) = inner.get("request") {
                inner = next;
            }
            let op = inner["op"].as_str().unwrap();
            let resp = if op == "daemon" {
                snap.clone()
            } else {
                let (want_op, resp) = replies.pop_front().unwrap();
                assert_eq!(op, want_op, "raw={raw}");
                resp
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            peer.write_all(out.as_bytes()).await.unwrap();
        }
    };

    let srv = McpServer::new(sock, false, None);
    let client = async {
        // Drive fill_secret with expect_text -> Sent + field="unverified" + expectation passed.
        let CallToolResponse::Complete(r1) = srv
            .call_tool_inner(
                CallToolRequestParams::new("iphone_fill_secret")
                    .with_arguments(args(json!({"handle": handle, "expect_text": "Welcome"}))),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r1.is_error, Some(true), "{r1:?}");
        let sc1 = r1.structured_content.expect("fill_secret structured_content");
        assert_eq!(sc1["delivery"], "sent");
        assert_eq!(sc1["readback"]["field"], "unverified");
        assert_eq!(sc1["expectation"]["passed"], true);
        assert_eq!(sc1["screen_gen"], 21);

        // DryRun fill_secret -> dry_run=true + delivery="not_sent" (no AlertCheck/Settle sent).
        let CallToolResponse::Complete(r2) = srv
            .call_tool_inner(
                CallToolRequestParams::new("iphone_fill_secret").with_arguments(args(json!({"handle": handle}))),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r2.is_error, Some(true), "{r2:?}");
        let sc2 = r2.structured_content.expect("dry_run structured_content");
        assert_eq!(sc2["dry_run"], true);
        assert_eq!(sc2["delivery"], "not_sent");

        // Batch step with iphone_fill_secret(submit=true).
        let CallToolResponse::Complete(r3) = srv
            .call_tool_inner(CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
                "steps": [{"tool": "iphone_fill_secret", "handle": handle, "submit": true}]
            }))))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(r3.is_error, Some(true), "{r3:?}");
        let sc3 = r3.structured_content.expect("batch fill_secret structured_content");
        assert_eq!(sc3["delivery"], "sent");
        assert_eq!(sc3["batch"]["completed_steps"], 1);
    };

    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(daemon, client) }).await.unwrap();
}

#[tokio::test]
async fn fill_secret_in_task_scrubs_hallucinated_plaintext_before_preflight() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let sock = dir.path().join("fill-secret-task-scrub.sock");
    let listener = protocol::ipc::Listener::bind(&sock).unwrap();

    let daemon = tokio::spawn(async move {
        let mut seen_steps: Vec<Value> = Vec::new();
        let mut seen_dones: Vec<Value> = Vec::new();
        let mut next_step = 1u64;
        while seen_dones.len() < 2 {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
            let raw: Value = serde_json::from_str(&line).unwrap();
            let op = raw["op"].as_str().unwrap_or_default();
            let reply = match op {
                "task_step" => {
                    seen_steps.push(raw);
                    let id = next_step;
                    next_step += 1;
                    Response::text(json!({"step": id, "said": []}).to_string())
                }
                "task_step_done" => {
                    seen_dones.push(raw);
                    Response::text("ok")
                }
                other => panic!("hallucinated invalid fill_secret must fail preflight without sending {other}: {raw}"),
            };
            let mut out = serde_json::to_string(&reply).unwrap();
            out.push('\n');
            peer.write_all(out.as_bytes()).await.unwrap();
        }
        (seen_steps, seen_dones)
    });

    let server = McpServer::new(sock, false, None);

    // 1. Single-step hallucinated raw password in `handle` + unknown `"password"` field.
    let single_params = CallToolRequestParams::new("iphone_fill_secret")
        .with_arguments(args(json!({"handle": "MyRawPassword123!", "password": "ExtraRawPassword456!"})));
    let CallToolResponse::Complete(r1) = protocol::as_task(
        Some("tok".into()),
        None,
        server.call_tool_in_task_until(single_params, std::future::pending()),
    )
    .await
    .unwrap() else {
        panic!("expected Complete")
    };
    assert_eq!(r1.is_error, Some(true), "invalid call must fail preflight: {r1:?}");

    // 2. Nested inside `iphone_batch` `when` branch.
    let batch_params = CallToolRequestParams::new("iphone_batch").with_arguments(args(json!({
        "steps": [{
            "tool": "when",
            "text": "Login",
            "then_steps": [{
                "tool": "iphone_fill_secret",
                "handle": "env://BatchRawPassword789!",
                "password": "BatchExtraPassword000!"
            }]
        }]
    })));
    let CallToolResponse::Complete(r2) = protocol::as_task(
        Some("tok".into()),
        None,
        server.call_tool_in_task_until(batch_params, std::future::pending()),
    )
    .await
    .unwrap() else {
        panic!("expected Complete")
    };
    assert_eq!(r2.is_error, Some(true), "invalid batch call must fail preflight: {r2:?}");

    let (steps, dones) = tokio::time::timeout(Duration::from_secs(3), daemon).await.unwrap().unwrap();
    let wire = format!("{}{}", serde_json::to_string(&steps).unwrap(), serde_json::to_string(&dones).unwrap());
    for leak in ["MyRawPassword123!", "ExtraRawPassword456!", "BatchRawPassword789!", "BatchExtraPassword000!"] {
        assert!(!wire.contains(leak), "TaskStep/TaskStepDone leaked {leak}: {wire}");
    }
    assert_eq!(steps[0]["args"]["handle"], protocol::INVALID_SECRET_HANDLE_PLACEHOLDER);
    assert_eq!(steps[0]["args"]["password"], task::HIDDEN);
}
